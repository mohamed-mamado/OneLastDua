//! Loads `config.toml`, which sits next to the app.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::private_file;

/// The config file's name. It lives in the same folder as the app.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// The value shipped in `config.example.toml`, which is never a real token.
const PLACEHOLDER_TOKEN: &str = "replace-me";

/// A secret value that never appears in logs, errors, or `Debug` output.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps a secret value, such as a token typed during the first-time setup.
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// Returns the secret itself. Only pass it straight to the service that needs it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[redacted]")
    }
}

/// Everything read from `config.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The Discord bot token.
    pub discord_token: Secret,
    /// The Telegram bot token, from @BotFather. Telegram delivery is off without it.
    #[serde(default)]
    pub telegram_token: Option<Secret>,
}

/// Why the config could not be loaded. Messages are written for the person running the app.
#[derive(Debug)]
pub enum ConfigError {
    /// There is no config file.
    Missing(PathBuf),
    /// The file exists but could not be read.
    Unreadable(PathBuf, std::io::Error),
    /// The file is not valid. Holds a safe description that never quotes the file's contents.
    Invalid { path: PathBuf, reason: String },
    /// The token is empty or still the example placeholder.
    TokenNotSet(PathBuf),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(path) => write!(
                formatter,
                "No config file found at {}.\n\
                 Start OneLastDua by double-clicking it (or run it in a terminal) to set it up,\n\
                 or copy config.example.toml to config.toml in the same folder and add your bot token.",
                path.display()
            ),
            Self::Unreadable(path, error) => {
                write!(formatter, "Could not read {}: {error}", path.display())
            }
            Self::Invalid { path, reason } => {
                write!(formatter, "{} is not valid: {reason}", path.display())
            }
            Self::TokenNotSet(path) => write!(
                formatter,
                "Your Discord bot token is not set yet.\n\
                 Open {} and put your token in `discord_token`.",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Reads and checks the config file at `path`.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => ConfigError::Missing(path.to_path_buf()),
            _ => ConfigError::Unreadable(path.to_path_buf(), error),
        })?;
        // A config copied by hand keeps its default permissions; tighten them, since it holds tokens.
        private_file::protect(path)
            .map_err(|error| ConfigError::Unreadable(path.to_path_buf(), error))?;
        Self::parse(&text, path)
    }

    /// Reads and checks config text; `path` is only used in error messages.
    pub(crate) fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        let mut config: Self = toml::from_str(text).map_err(|error| ConfigError::Invalid {
            path: path.to_path_buf(),
            reason: describe_toml_error(&error, text),
        })?;

        if !is_set(&config.discord_token) {
            return Err(ConfigError::TokenNotSet(path.to_path_buf()));
        }
        // Telegram is optional: an empty or placeholder token simply leaves it off.
        config.telegram_token = config.telegram_token.filter(is_set);
        Ok(config)
    }
}

/// Writes `text` to `path`, readable only by the user running the app on
/// Linux and macOS, because the file can hold tokens.
pub fn write_private_file(path: &Path, text: &str) -> std::io::Result<()> {
    // An existing file is made private before the secret goes in; a new one right after creation.
    let existed = path.exists();
    if existed {
        private_file::protect(path)?;
    }
    let mut file = private_file::open_options()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    if !existed {
        private_file::protect(path)?;
    }
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    file.sync_all()
}

/// True if the token is filled in, not empty and not the example placeholder.
fn is_set(token: &Secret) -> bool {
    let token = token.expose().trim();
    !token.is_empty() && token != PLACEHOLDER_TOKEN
}

/// Describes a TOML error by line number only. The full error would quote the
/// offending line, which could be the line holding the token.
fn describe_toml_error(error: &toml::de::Error, text: &str) -> String {
    // "unknown field `...`" would repeat the key, which can be a token pasted in the wrong place.
    let message = if error.message().starts_with("unknown field") {
        "unknown setting (expected discord_token or telegram_token)"
    } else {
        error.message()
    };
    match error.span() {
        Some(span) => {
            let line = text[..span.start.min(text.len())].lines().count().max(1);
            format!("{message} (line {line})")
        }
        None => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE_TOKEN: &str = "fake-token-for-tests";

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, Path::new("config.toml"))
    }

    #[test]
    fn a_valid_config_is_loaded() {
        let config = parse(&format!("discord_token = \"{FAKE_TOKEN}\"")).unwrap();

        assert_eq!(config.discord_token.expose(), FAKE_TOKEN);
    }

    #[test]
    fn the_placeholder_token_is_rejected() {
        let result = parse("discord_token = \"replace-me\"");

        assert!(matches!(result, Err(ConfigError::TokenNotSet(_))));
    }

    #[test]
    fn an_empty_token_is_rejected() {
        let result = parse("discord_token = \"  \"");

        assert!(matches!(result, Err(ConfigError::TokenNotSet(_))));
    }

    #[test]
    fn telegram_is_optional() {
        let without = parse(&format!("discord_token = \"{FAKE_TOKEN}\"")).unwrap();
        let placeholder = parse(&format!(
            "discord_token = \"{FAKE_TOKEN}\"\ntelegram_token = \"replace-me\""
        ))
        .unwrap();
        let with = parse(&format!(
            "discord_token = \"{FAKE_TOKEN}\"\ntelegram_token = \"{FAKE_TOKEN}\""
        ))
        .unwrap();

        assert!(without.telegram_token.is_none());
        assert!(placeholder.telegram_token.is_none());
        assert_eq!(
            with.telegram_token.as_ref().map(Secret::expose),
            Some(FAKE_TOKEN)
        );
        assert!(!format!("{with:?}").contains(FAKE_TOKEN));
    }

    #[test]
    fn unknown_settings_are_rejected() {
        let result = parse(&format!("discord_token = \"{FAKE_TOKEN}\"\nunknown = 1"));

        assert!(matches!(result, Err(ConfigError::Invalid { .. })));
    }

    #[test]
    fn errors_never_quote_the_token() {
        let broken = format!("discord_token = \"{FAKE_TOKEN}\" broken");

        let message = parse(&broken).unwrap_err().to_string();

        assert!(!message.contains(FAKE_TOKEN), "{message}");
        assert!(message.contains("line 1"), "{message}");
    }

    #[test]
    fn a_token_pasted_as_a_key_is_not_repeated() {
        let message = parse(&format!("discord_token = \"x\"\n{FAKE_TOKEN} = \"\""))
            .unwrap_err()
            .to_string();

        assert!(!message.contains(FAKE_TOKEN), "{message}");
        assert!(message.contains("unknown setting"), "{message}");
    }

    #[test]
    fn debug_output_never_shows_the_token() {
        let config = parse(&format!("discord_token = \"{FAKE_TOKEN}\"")).unwrap();

        assert!(!format!("{config:?}").contains(FAKE_TOKEN));
    }

    #[test]
    fn a_missing_file_gets_a_helpful_message() {
        let path = std::env::temp_dir().join("onelastdua-test-no-such-config.toml");

        let message = Config::load(&path).unwrap_err().to_string();

        assert!(message.contains("config.example.toml"), "{message}");
    }
}
