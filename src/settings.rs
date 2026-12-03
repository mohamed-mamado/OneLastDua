//! A user's reminder settings and their allowed values.

use std::fmt;
use std::time::Duration;

use crate::reminder::ReminderSettings;

/// The longest minimum gathering time a user can choose.
pub const MAX_MIN_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// Where a user's dua is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// A direct message from the bot.
    DirectMessage,
    /// A mention in the server's bot channel, chosen by an admin.
    ServerChannel,
    /// A message from the Telegram bot.
    Telegram,
}

/// Which servers a set of settings applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsScope {
    /// Every server, unless a server has its own settings.
    AllServers,
    /// One server only. Wins over `AllServers` in that server.
    Server { guild_id: u64 },
}

/// Everything a user chose in `/onelastdua`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserSettings {
    /// Whether the user receives reminders at all.
    pub enabled: bool,
    /// Where reminders go.
    pub destination: Destination,
    /// The rules that decide when a reminder is sent.
    pub reminder: ReminderSettings,
}

/// Why a set of settings is not allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsError {
    /// The minimum gathering time is longer than [`MAX_MIN_DURATION`].
    MinimumTooLong,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MinimumTooLong => write!(formatter, "the minimum time can be at most 24 hours"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl UserSettings {
    /// Checks that every value is within its allowed range.
    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.reminder.min_duration > MAX_MIN_DURATION {
            return Err(SettingsError::MinimumTooLong);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_with_minimum(min_duration: Duration) -> UserSettings {
        UserSettings {
            enabled: true,
            destination: Destination::DirectMessage,
            reminder: ReminderSettings {
                min_duration,
                send_on_move: false,
                send_on_afk: true,
            },
        }
    }

    #[test]
    fn a_minimum_of_exactly_24_hours_is_allowed() {
        assert_eq!(settings_with_minimum(MAX_MIN_DURATION).validate(), Ok(()));
    }

    #[test]
    fn a_minimum_over_24_hours_is_rejected() {
        let too_long = MAX_MIN_DURATION + Duration::from_secs(1);

        assert_eq!(
            settings_with_minimum(too_long).validate(),
            Err(SettingsError::MinimumTooLong)
        );
    }
}
