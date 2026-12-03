//! All SQLite access for OneLastDua. No SQL exists outside this module.
//!
//! Only the data listed in the privacy policy (`docs/privacy.html`) is stored. Every row
//! either belongs to a user who can delete it, or expires on its own.

use std::fmt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::private_file;
use crate::reminder::{Gathering, MAX_GATHERING_AGE, ReminderSettings};
use crate::settings::{Destination, SettingsError, SettingsScope, UserSettings};
use crate::telegram::LINK_CODE_LIFETIME;

/// Schema upgrades, applied in order. Entry `n` upgrades version `n` to `n + 1`.
/// Never edit an entry after release; add a new one instead.
const MIGRATIONS: &[&str] = &["
    CREATE TABLE gatherings (
        user_id    INTEGER NOT NULL,
        guild_id   INTEGER NOT NULL,
        started_at INTEGER NOT NULL,
        PRIMARY KEY (user_id, guild_id)
    ) STRICT;

    CREATE TABLE user_settings (
        user_id           INTEGER NOT NULL,
        scope_guild_id    INTEGER NOT NULL,
        enabled           INTEGER NOT NULL CHECK (enabled IN (0, 1)),
        destination       TEXT    NOT NULL CHECK (destination IN ('dm', 'server_channel', 'telegram')),
        min_duration_secs INTEGER NOT NULL CHECK (min_duration_secs BETWEEN 0 AND 86400),
        send_on_move      INTEGER NOT NULL CHECK (send_on_move IN (0, 1)),
        send_on_afk       INTEGER NOT NULL CHECK (send_on_afk IN (0, 1)),
        PRIMARY KEY (user_id, scope_guild_id)
    ) STRICT;

    CREATE TABLE server_settings (
        guild_id       INTEGER PRIMARY KEY,
        bot_channel_id INTEGER NOT NULL
    ) STRICT;
", "
    CREATE TABLE no_bot_channel_notices (
        user_id  INTEGER NOT NULL,
        guild_id INTEGER NOT NULL,
        PRIMARY KEY (user_id, guild_id)
    ) STRICT;
", "
    CREATE TABLE telegram_links (
        user_id INTEGER PRIMARY KEY,
        chat_id INTEGER NOT NULL
    ) STRICT;

    CREATE TABLE telegram_link_codes (
        user_id    INTEGER PRIMARY KEY,
        code       TEXT    NOT NULL UNIQUE,
        created_at INTEGER NOT NULL
    ) STRICT;
"];

/// Stored as the `scope_guild_id` of all-servers settings.
/// Safe because Discord never assigns the ID 0.
const ALL_SERVERS_SCOPE: u64 = 0;

/// Waits this long for a locked database before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a database operation failed.
#[derive(Debug)]
pub enum DatabaseError {
    /// The database file could not be secured.
    Io(std::io::Error),
    /// SQLite reported an error.
    Sqlite(rusqlite::Error),
    /// The settings to save are not allowed.
    InvalidSettings(SettingsError),
    /// A stored value is not one this version understands.
    UnexpectedValue(&'static str),
    /// The database was created by a newer version of OneLastDua.
    NewerSchema,
}

impl fmt::Display for DatabaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "database file error: {error}"),
            Self::Sqlite(error) => write!(formatter, "database error: {error}"),
            Self::InvalidSettings(error) => write!(formatter, "invalid settings: {error}"),
            Self::UnexpectedValue(column) => {
                write!(formatter, "unexpected value stored in `{column}`")
            }
            Self::NewerSchema => write!(
                formatter,
                "the database was created by a newer version of OneLastDua; please update the app"
            ),
        }
    }
}

impl std::error::Error for DatabaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            Self::InvalidSettings(error) => Some(error),
            Self::UnexpectedValue(_) | Self::NewerSchema => None,
        }
    }
}

impl From<rusqlite::Error> for DatabaseError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// The app's SQLite database.
pub struct Database {
    connection: Connection,
}

impl Database {
    /// Opens the database file, creating it if needed, and upgrades its schema.
    pub fn open(path: &Path) -> Result<Self, DatabaseError> {
        let connection = Connection::open(path)?;
        // SQLite gives its `-wal` and `-shm` files the same permissions as the database.
        private_file::protect(path).map_err(DatabaseError::Io)?;
        // Write-ahead logging keeps the file consistent if the app or computer crashes.
        connection.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        Self::prepare(connection)
    }

    #[cfg(test)]
    pub(crate) fn open_in_memory() -> Result<Self, DatabaseError> {
        Self::prepare(Connection::open_in_memory()?)
    }

    fn prepare(mut connection: Connection) -> Result<Self, DatabaseError> {
        connection.busy_timeout(BUSY_TIMEOUT)?;
        // Overwrite deleted rows, so "delete my data" leaves nothing behind in the file.
        connection.pragma_update(None, "secure_delete", true)?;
        apply_migrations(&mut connection)?;
        Ok(Self { connection })
    }

    /// Returns the user's open gathering in a server, if any.
    pub fn gathering(
        &self,
        user_id: u64,
        guild_id: u64,
    ) -> Result<Option<Gathering>, DatabaseError> {
        let started_at: Option<i64> = self
            .connection
            .query_row(
                "SELECT started_at FROM gatherings WHERE user_id = ?1 AND guild_id = ?2",
                params![user_id, guild_id],
                |row| row.get(0),
            )
            .optional()?;

        Ok(started_at.map(|seconds| Gathering {
            started_at: from_unix_seconds(seconds),
        }))
    }

    /// Stores the user's gathering in a server. `None` removes it.
    pub fn save_gathering(
        &self,
        user_id: u64,
        guild_id: u64,
        gathering: Option<Gathering>,
    ) -> Result<(), DatabaseError> {
        match gathering {
            Some(gathering) => self.connection.execute(
                "INSERT INTO gatherings (user_id, guild_id, started_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (user_id, guild_id) DO UPDATE SET started_at = excluded.started_at",
                params![user_id, guild_id, to_unix_seconds(gathering.started_at)],
            )?,
            None => self.connection.execute(
                "DELETE FROM gatherings WHERE user_id = ?1 AND guild_id = ?2",
                params![user_id, guild_id],
            )?,
        };
        Ok(())
    }

    /// Returns every open gathering in a server, as `(user_id, gathering)`.
    pub fn gatherings_in_server(
        &self,
        guild_id: u64,
    ) -> Result<Vec<(u64, Gathering)>, DatabaseError> {
        let mut statement = self
            .connection
            .prepare("SELECT user_id, started_at FROM gatherings WHERE guild_id = ?1")?;
        let rows = statement.query_map(params![guild_id], |row| {
            let user_id: u64 = row.get(0)?;
            let started_at: i64 = row.get(1)?;
            Ok((
                user_id,
                Gathering {
                    started_at: from_unix_seconds(started_at),
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Deletes gatherings older than [`MAX_GATHERING_AGE`]; returns how many.
    /// They can only remain if a "left voice" event was missed.
    pub fn remove_stale_gatherings(&self, now: SystemTime) -> Result<usize, DatabaseError> {
        let cutoff = now.checked_sub(MAX_GATHERING_AGE).unwrap_or(UNIX_EPOCH);
        let removed = self.connection.execute(
            "DELETE FROM gatherings WHERE started_at < ?1",
            params![to_unix_seconds(cutoff)],
        )?;
        Ok(removed)
    }

    /// Returns the settings that apply to the user in a server:
    /// that server's own settings if any, otherwise their all-servers settings.
    pub fn user_settings(
        &self,
        user_id: u64,
        guild_id: u64,
    ) -> Result<Option<UserSettings>, DatabaseError> {
        Ok(self
            .applicable_settings(user_id, guild_id)?
            .map(|(_, settings)| settings))
    }

    /// Like [`Database::user_settings`], but also says which scope the settings come from.
    pub fn applicable_settings(
        &self,
        user_id: u64,
        guild_id: u64,
    ) -> Result<Option<(SettingsScope, UserSettings)>, DatabaseError> {
        self.connection
            .query_row(
                "SELECT enabled, destination, min_duration_secs, send_on_move, send_on_afk, scope_guild_id
                 FROM user_settings
                 WHERE user_id = ?1 AND scope_guild_id IN (?2, ?3)
                 ORDER BY scope_guild_id = ?3
                 LIMIT 1",
                params![user_id, guild_id, ALL_SERVERS_SCOPE],
                read_user_settings,
            )
            .optional()?
            .transpose()
    }

    /// Saves the user's settings for the given scope, replacing any previous ones.
    pub fn save_user_settings(
        &self,
        user_id: u64,
        scope: SettingsScope,
        settings: &UserSettings,
    ) -> Result<(), DatabaseError> {
        settings
            .validate()
            .map_err(DatabaseError::InvalidSettings)?;

        self.connection.execute(
            "INSERT INTO user_settings
                 (user_id, scope_guild_id, enabled, destination, min_duration_secs, send_on_move, send_on_afk)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (user_id, scope_guild_id) DO UPDATE SET
                 enabled = excluded.enabled,
                 destination = excluded.destination,
                 min_duration_secs = excluded.min_duration_secs,
                 send_on_move = excluded.send_on_move,
                 send_on_afk = excluded.send_on_afk",
            params![
                user_id,
                scope_key(scope),
                settings.enabled,
                destination_to_text(settings.destination),
                settings.reminder.min_duration.as_secs(),
                settings.reminder.send_on_move,
                settings.reminder.send_on_afk,
            ],
        )?;
        Ok(())
    }

    /// Returns the server's bot channel, if an admin has set one.
    pub fn bot_channel(&self, guild_id: u64) -> Result<Option<u64>, DatabaseError> {
        let channel_id = self
            .connection
            .query_row(
                "SELECT bot_channel_id FROM server_settings WHERE guild_id = ?1",
                params![guild_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(channel_id)
    }

    /// Sets the server's bot channel. `None` removes it.
    pub fn set_bot_channel(
        &self,
        guild_id: u64,
        channel_id: Option<u64>,
    ) -> Result<(), DatabaseError> {
        match channel_id {
            Some(channel_id) => {
                self.connection.execute(
                    "INSERT INTO server_settings (guild_id, bot_channel_id) VALUES (?1, ?2)
                     ON CONFLICT (guild_id) DO UPDATE SET bot_channel_id = excluded.bot_channel_id",
                    params![guild_id, channel_id],
                )?;
                // The notices are no longer true once a channel exists.
                self.connection.execute(
                    "DELETE FROM no_bot_channel_notices WHERE guild_id = ?1",
                    params![guild_id],
                )?
            }
            None => self.connection.execute(
                "DELETE FROM server_settings WHERE guild_id = ?1",
                params![guild_id],
            )?,
        };
        Ok(())
    }

    /// Records that a user was told this server has no bot channel.
    /// Returns `true` the first time only, so the notice is sent once per server.
    pub fn record_no_bot_channel_notice(
        &self,
        user_id: u64,
        guild_id: u64,
    ) -> Result<bool, DatabaseError> {
        let inserted = self.connection.execute(
            "INSERT OR IGNORE INTO no_bot_channel_notices (user_id, guild_id) VALUES (?1, ?2)",
            params![user_id, guild_id],
        )?;
        Ok(inserted == 1)
    }

    /// Stores a new Telegram link code for the user, replacing any older one.
    pub fn save_telegram_link_code(
        &self,
        user_id: u64,
        code: &str,
        now: SystemTime,
    ) -> Result<(), DatabaseError> {
        self.connection.execute(
            "INSERT INTO telegram_link_codes (user_id, code, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (user_id) DO UPDATE SET code = excluded.code, created_at = excluded.created_at",
            params![user_id, code, to_unix_seconds(now)],
        )?;
        Ok(())
    }

    /// Links the Telegram chat to the user who owns `code`, if the code exists
    /// and has not expired. The code is used up. Returns the linked user.
    pub fn redeem_telegram_link_code(
        &mut self,
        code: &str,
        chat_id: i64,
        now: SystemTime,
    ) -> Result<Option<u64>, DatabaseError> {
        let transaction = self.connection.transaction()?;
        let user_id: Option<u64> = transaction
            .query_row(
                "SELECT user_id FROM telegram_link_codes WHERE code = ?1 AND created_at >= ?2",
                params![code, to_unix_seconds(link_code_cutoff(now))],
                |row| row.get(0),
            )
            .optional()?;
        let Some(user_id) = user_id else {
            return Ok(None);
        };
        transaction.execute(
            "DELETE FROM telegram_link_codes WHERE user_id = ?1",
            params![user_id],
        )?;
        transaction.execute(
            "INSERT INTO telegram_links (user_id, chat_id) VALUES (?1, ?2)
             ON CONFLICT (user_id) DO UPDATE SET chat_id = excluded.chat_id",
            params![user_id, chat_id],
        )?;
        transaction.commit()?;
        Ok(Some(user_id))
    }

    /// Returns the Telegram chat linked to the user, if any.
    pub fn telegram_chat(&self, user_id: u64) -> Result<Option<i64>, DatabaseError> {
        let chat_id = self
            .connection
            .query_row(
                "SELECT chat_id FROM telegram_links WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(chat_id)
    }

    /// Removes the user's Telegram link, used when Telegram says the chat is gone
    /// or the bot was blocked. Only removes it if it still points to `chat_id`.
    pub fn unlink_telegram(&self, user_id: u64, chat_id: i64) -> Result<(), DatabaseError> {
        self.connection.execute(
            "DELETE FROM telegram_links WHERE user_id = ?1 AND chat_id = ?2",
            params![user_id, chat_id],
        )?;
        Ok(())
    }

    /// Deletes Telegram link codes older than [`LINK_CODE_LIFETIME`]; returns how many.
    pub fn remove_expired_link_codes(&self, now: SystemTime) -> Result<usize, DatabaseError> {
        let removed = self.connection.execute(
            "DELETE FROM telegram_link_codes WHERE created_at < ?1",
            params![to_unix_seconds(link_code_cutoff(now))],
        )?;
        Ok(removed)
    }

    /// Deletes all of a user's open gatherings, used when they turn reminders off.
    pub fn forget_gatherings_of_user(&self, user_id: u64) -> Result<(), DatabaseError> {
        self.connection.execute(
            "DELETE FROM gatherings WHERE user_id = ?1",
            params![user_id],
        )?;
        Ok(())
    }

    /// Deletes everything stored about a user ("delete my data").
    pub fn forget_user(&mut self, user_id: u64) -> Result<(), DatabaseError> {
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "DELETE FROM gatherings WHERE user_id = ?1",
            params![user_id],
        )?;
        transaction.execute(
            "DELETE FROM user_settings WHERE user_id = ?1",
            params![user_id],
        )?;
        transaction.execute(
            "DELETE FROM no_bot_channel_notices WHERE user_id = ?1",
            params![user_id],
        )?;
        transaction.execute(
            "DELETE FROM telegram_links WHERE user_id = ?1",
            params![user_id],
        )?;
        transaction.execute(
            "DELETE FROM telegram_link_codes WHERE user_id = ?1",
            params![user_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Deletes everything stored about a server, used when the bot is removed from it.
    pub fn forget_server(&mut self, guild_id: u64) -> Result<(), DatabaseError> {
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "DELETE FROM gatherings WHERE guild_id = ?1",
            params![guild_id],
        )?;
        transaction.execute(
            "DELETE FROM user_settings WHERE scope_guild_id = ?1",
            params![guild_id],
        )?;
        transaction.execute(
            "DELETE FROM server_settings WHERE guild_id = ?1",
            params![guild_id],
        )?;
        transaction.execute(
            "DELETE FROM no_bot_channel_notices WHERE guild_id = ?1",
            params![guild_id],
        )?;
        transaction.commit()?;
        Ok(())
    }
}

fn apply_migrations(connection: &mut Connection) -> Result<(), DatabaseError> {
    let stored_version: i64 =
        connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let current_version = usize::try_from(stored_version)
        .map_err(|_| DatabaseError::UnexpectedValue("user_version"))?;

    if current_version > MIGRATIONS.len() {
        return Err(DatabaseError::NewerSchema);
    }

    for (index, migration) in MIGRATIONS.iter().enumerate().skip(current_version) {
        let next_version =
            i64::try_from(index + 1).map_err(|_| DatabaseError::UnexpectedValue("user_version"))?;
        let transaction = connection.transaction()?;
        transaction.execute_batch(migration)?;
        transaction.pragma_update(None, "user_version", next_version)?;
        transaction.commit()?;
    }
    Ok(())
}

fn read_user_settings(
    row: &Row<'_>,
) -> rusqlite::Result<Result<(SettingsScope, UserSettings), DatabaseError>> {
    let destination: String = row.get(1)?;
    let Some(destination) = destination_from_text(&destination) else {
        return Ok(Err(DatabaseError::UnexpectedValue("destination")));
    };

    let scope = match row.get(5)? {
        ALL_SERVERS_SCOPE => SettingsScope::AllServers,
        guild_id => SettingsScope::Server { guild_id },
    };

    Ok(Ok((
        scope,
        UserSettings {
            enabled: row.get(0)?,
            destination,
            reminder: ReminderSettings {
                min_duration: Duration::from_secs(row.get(2)?),
                send_on_move: row.get(3)?,
                send_on_afk: row.get(4)?,
            },
        },
    )))
}

fn scope_key(scope: SettingsScope) -> u64 {
    match scope {
        SettingsScope::AllServers => ALL_SERVERS_SCOPE,
        SettingsScope::Server { guild_id } => guild_id,
    }
}

fn destination_to_text(destination: Destination) -> &'static str {
    match destination {
        Destination::DirectMessage => "dm",
        Destination::ServerChannel => "server_channel",
        Destination::Telegram => "telegram",
    }
}

fn destination_from_text(text: &str) -> Option<Destination> {
    match text {
        "dm" => Some(Destination::DirectMessage),
        "server_channel" => Some(Destination::ServerChannel),
        "telegram" => Some(Destination::Telegram),
        _ => None,
    }
}

/// Link codes created before this moment have expired.
fn link_code_cutoff(now: SystemTime) -> SystemTime {
    now.checked_sub(LINK_CODE_LIFETIME).unwrap_or(UNIX_EPOCH)
}

fn to_unix_seconds(time: SystemTime) -> i64 {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    i64::try_from(seconds).unwrap_or(i64::MAX)
}

fn from_unix_seconds(seconds: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: u64 = 111;
    const OTHER_USER: u64 = 222;
    const SERVER: u64 = 1_000;
    const OTHER_SERVER: u64 = 2_000;
    const CHANNEL: u64 = 5_000;

    fn database() -> Database {
        Database::open_in_memory().unwrap()
    }

    fn time(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn settings(destination: Destination, min_minutes: u64) -> UserSettings {
        UserSettings {
            enabled: true,
            destination,
            reminder: ReminderSettings {
                min_duration: Duration::from_secs(min_minutes * 60),
                send_on_move: false,
                send_on_afk: true,
            },
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_database_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!("onelastdua-test-{}.db", std::process::id()));
        let database = Database::open(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        drop(database);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }

        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn migrations_can_run_again_safely() {
        let mut database = database();

        apply_migrations(&mut database.connection).unwrap();

        let version: i64 = database
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, i64::try_from(MIGRATIONS.len()).unwrap());
    }

    #[test]
    fn a_database_from_a_newer_version_is_refused() {
        let mut database = database();
        database
            .connection
            .pragma_update(None, "user_version", 999)
            .unwrap();

        let result = apply_migrations(&mut database.connection);

        assert!(matches!(result, Err(DatabaseError::NewerSchema)));
    }

    #[test]
    fn a_gathering_is_saved_and_removed() {
        let database = database();
        let gathering = Gathering {
            started_at: time(1_000),
        };

        database
            .save_gathering(USER, SERVER, Some(gathering))
            .unwrap();
        assert_eq!(database.gathering(USER, SERVER).unwrap(), Some(gathering));

        database.save_gathering(USER, SERVER, None).unwrap();
        assert_eq!(database.gathering(USER, SERVER).unwrap(), None);
    }

    #[test]
    fn gatherings_are_separate_per_server() {
        let database = database();
        database
            .save_gathering(
                USER,
                SERVER,
                Some(Gathering {
                    started_at: time(1_000),
                }),
            )
            .unwrap();

        assert_eq!(database.gathering(USER, OTHER_SERVER).unwrap(), None);
    }

    #[test]
    fn gatherings_in_a_server_are_listed() {
        let database = database();
        let gathering = Gathering {
            started_at: time(1_000),
        };
        database
            .save_gathering(USER, SERVER, Some(gathering))
            .unwrap();
        database
            .save_gathering(OTHER_USER, OTHER_SERVER, Some(gathering))
            .unwrap();

        assert_eq!(
            database.gatherings_in_server(SERVER).unwrap(),
            vec![(USER, gathering)]
        );
    }

    #[test]
    fn only_gatherings_older_than_48_hours_are_removed() {
        let database = database();
        let now = time(1_000_000);
        let too_old = now - MAX_GATHERING_AGE - Duration::from_secs(1);
        let exactly_max_age = now - MAX_GATHERING_AGE;

        database
            .save_gathering(
                USER,
                SERVER,
                Some(Gathering {
                    started_at: too_old,
                }),
            )
            .unwrap();
        database
            .save_gathering(
                OTHER_USER,
                SERVER,
                Some(Gathering {
                    started_at: exactly_max_age,
                }),
            )
            .unwrap();

        assert_eq!(database.remove_stale_gatherings(now).unwrap(), 1);
        assert_eq!(database.gathering(USER, SERVER).unwrap(), None);
        assert!(database.gathering(OTHER_USER, SERVER).unwrap().is_some());
    }

    #[test]
    fn all_servers_settings_apply_in_every_server() {
        let database = database();
        let all_servers = settings(Destination::DirectMessage, 10);

        database
            .save_user_settings(USER, SettingsScope::AllServers, &all_servers)
            .unwrap();

        assert_eq!(
            database.user_settings(USER, SERVER).unwrap(),
            Some(all_servers)
        );
        assert_eq!(
            database.user_settings(USER, OTHER_SERVER).unwrap(),
            Some(all_servers)
        );
    }

    #[test]
    fn server_settings_win_over_all_servers_settings() {
        let database = database();
        let all_servers = settings(Destination::DirectMessage, 10);
        let this_server = settings(Destination::ServerChannel, 30);

        database
            .save_user_settings(USER, SettingsScope::AllServers, &all_servers)
            .unwrap();
        database
            .save_user_settings(
                USER,
                SettingsScope::Server { guild_id: SERVER },
                &this_server,
            )
            .unwrap();

        assert_eq!(
            database.user_settings(USER, SERVER).unwrap(),
            Some(this_server)
        );
        assert_eq!(
            database.user_settings(USER, OTHER_SERVER).unwrap(),
            Some(all_servers)
        );
    }

    #[test]
    fn the_scope_of_applicable_settings_is_reported() {
        let database = database();
        let any_settings = settings(Destination::DirectMessage, 0);
        let this_server = SettingsScope::Server { guild_id: SERVER };
        database
            .save_user_settings(USER, SettingsScope::AllServers, &any_settings)
            .unwrap();
        database
            .save_user_settings(USER, this_server, &any_settings)
            .unwrap();

        assert_eq!(
            database.applicable_settings(USER, SERVER).unwrap(),
            Some((this_server, any_settings))
        );
        assert_eq!(
            database.applicable_settings(USER, OTHER_SERVER).unwrap(),
            Some((SettingsScope::AllServers, any_settings))
        );
    }

    #[test]
    fn saving_settings_again_replaces_them() {
        let database = database();
        let updated = settings(Destination::Telegram, 60);

        database
            .save_user_settings(
                USER,
                SettingsScope::AllServers,
                &settings(Destination::DirectMessage, 10),
            )
            .unwrap();
        database
            .save_user_settings(USER, SettingsScope::AllServers, &updated)
            .unwrap();

        assert_eq!(database.user_settings(USER, SERVER).unwrap(), Some(updated));
    }

    #[test]
    fn a_user_without_settings_has_none() {
        assert_eq!(database().user_settings(USER, SERVER).unwrap(), None);
    }

    #[test]
    fn invalid_settings_are_not_saved() {
        let database = database();
        let too_long = settings(Destination::DirectMessage, 24 * 60 + 1);

        let result = database.save_user_settings(USER, SettingsScope::AllServers, &too_long);

        assert!(matches!(
            result,
            Err(DatabaseError::InvalidSettings(
                SettingsError::MinimumTooLong
            ))
        ));
        assert_eq!(database.user_settings(USER, SERVER).unwrap(), None);
    }

    #[test]
    fn the_bot_channel_is_set_and_removed() {
        let database = database();

        database.set_bot_channel(SERVER, Some(CHANNEL)).unwrap();
        assert_eq!(database.bot_channel(SERVER).unwrap(), Some(CHANNEL));

        database.set_bot_channel(SERVER, None).unwrap();
        assert_eq!(database.bot_channel(SERVER).unwrap(), None);
    }

    #[test]
    fn the_no_bot_channel_notice_is_recorded_once_until_a_channel_is_set() {
        let database = database();

        assert!(database.record_no_bot_channel_notice(USER, SERVER).unwrap());
        assert!(!database.record_no_bot_channel_notice(USER, SERVER).unwrap());
        assert!(
            database
                .record_no_bot_channel_notice(USER, OTHER_SERVER)
                .unwrap()
        );

        database.set_bot_channel(SERVER, Some(CHANNEL)).unwrap();

        assert!(database.record_no_bot_channel_notice(USER, SERVER).unwrap());
    }

    const CODE: &str = "0123456789abcdef0123456789abcdef";
    const CHAT: i64 = 555;

    #[test]
    fn a_link_code_links_telegram_once() {
        let mut database = database();
        database
            .save_telegram_link_code(USER, CODE, time(1_000))
            .unwrap();

        let linked = database
            .redeem_telegram_link_code(CODE, CHAT, time(1_060))
            .unwrap();

        assert_eq!(linked, Some(USER));
        assert_eq!(database.telegram_chat(USER).unwrap(), Some(CHAT));
        assert_eq!(
            database
                .redeem_telegram_link_code(CODE, CHAT, time(1_061))
                .unwrap(),
            None
        );
    }

    #[test]
    fn an_expired_or_unknown_link_code_links_nothing() {
        let mut database = database();
        database
            .save_telegram_link_code(USER, CODE, time(1_000))
            .unwrap();
        let expired = time(1_000 + LINK_CODE_LIFETIME.as_secs() + 1);

        assert_eq!(
            database
                .redeem_telegram_link_code("ffffffffffffffffffffffffffffffff", CHAT, time(1_001))
                .unwrap(),
            None
        );
        assert_eq!(
            database
                .redeem_telegram_link_code(CODE, CHAT, expired)
                .unwrap(),
            None
        );
        assert_eq!(database.telegram_chat(USER).unwrap(), None);
        assert_eq!(database.remove_expired_link_codes(expired).unwrap(), 1);
    }

    #[test]
    fn a_new_link_code_replaces_the_old_one() {
        let mut database = database();
        let new_code = "fedcba9876543210fedcba9876543210";
        database
            .save_telegram_link_code(USER, CODE, time(1_000))
            .unwrap();
        database
            .save_telegram_link_code(USER, new_code, time(1_010))
            .unwrap();

        assert_eq!(
            database
                .redeem_telegram_link_code(CODE, CHAT, time(1_020))
                .unwrap(),
            None
        );
        assert_eq!(
            database
                .redeem_telegram_link_code(new_code, CHAT, time(1_020))
                .unwrap(),
            Some(USER)
        );
    }

    #[test]
    fn unlinking_only_removes_the_same_chat() {
        let mut database = database();
        database
            .save_telegram_link_code(USER, CODE, time(1_000))
            .unwrap();
        database
            .redeem_telegram_link_code(CODE, CHAT, time(1_000))
            .unwrap();

        database.unlink_telegram(USER, CHAT + 1).unwrap();
        assert_eq!(database.telegram_chat(USER).unwrap(), Some(CHAT));

        database.unlink_telegram(USER, CHAT).unwrap();
        assert_eq!(database.telegram_chat(USER).unwrap(), None);
    }

    #[test]
    fn forgetting_a_user_deletes_only_their_data() {
        let mut database = database();
        let any_settings = settings(Destination::DirectMessage, 0);
        let gathering = Some(Gathering {
            started_at: time(1_000),
        });

        for user in [USER, OTHER_USER] {
            database
                .save_user_settings(user, SettingsScope::AllServers, &any_settings)
                .unwrap();
            database
                .save_user_settings(
                    user,
                    SettingsScope::Server { guild_id: SERVER },
                    &any_settings,
                )
                .unwrap();
            database.save_gathering(user, SERVER, gathering).unwrap();
        }
        database
            .save_telegram_link_code(USER, CODE, time(1_000))
            .unwrap();
        database
            .redeem_telegram_link_code(CODE, CHAT, time(1_000))
            .unwrap();
        database
            .save_telegram_link_code(USER, CODE, time(1_000))
            .unwrap();

        database.forget_user(USER).unwrap();

        assert_eq!(database.telegram_chat(USER).unwrap(), None);
        assert_eq!(
            database
                .remove_expired_link_codes(time(10_000_000))
                .unwrap(),
            0
        );

        assert_eq!(database.user_settings(USER, SERVER).unwrap(), None);
        assert_eq!(database.user_settings(USER, OTHER_SERVER).unwrap(), None);
        assert_eq!(database.gathering(USER, SERVER).unwrap(), None);
        assert!(
            database
                .user_settings(OTHER_USER, SERVER)
                .unwrap()
                .is_some()
        );
        assert!(database.gathering(OTHER_USER, SERVER).unwrap().is_some());
    }

    #[test]
    fn forgetting_a_server_deletes_only_its_data() {
        let mut database = database();
        let all_servers = settings(Destination::DirectMessage, 0);
        let gathering = Some(Gathering {
            started_at: time(1_000),
        });

        database
            .save_user_settings(USER, SettingsScope::AllServers, &all_servers)
            .unwrap();
        database
            .save_user_settings(
                USER,
                SettingsScope::Server { guild_id: SERVER },
                &settings(Destination::ServerChannel, 30),
            )
            .unwrap();
        database.set_bot_channel(SERVER, Some(CHANNEL)).unwrap();
        database
            .set_bot_channel(OTHER_SERVER, Some(CHANNEL))
            .unwrap();
        database.save_gathering(USER, SERVER, gathering).unwrap();
        database
            .save_gathering(USER, OTHER_SERVER, gathering)
            .unwrap();

        database.forget_server(SERVER).unwrap();

        assert_eq!(database.bot_channel(SERVER).unwrap(), None);
        assert_eq!(database.gathering(USER, SERVER).unwrap(), None);
        assert_eq!(
            database.user_settings(USER, SERVER).unwrap(),
            Some(all_servers)
        );
        assert_eq!(database.bot_channel(OTHER_SERVER).unwrap(), Some(CHANNEL));
        assert!(database.gathering(USER, OTHER_SERVER).unwrap().is_some());
    }
}
