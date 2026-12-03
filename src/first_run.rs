//! Questions asked when a person starts the app in a terminal: the first-time
//! setup (bot token checked with Discord, optional Telegram, saved to
//! `config.toml`), and at every start, whether to run in the background.
//!
//! Tokens are only sent to the service they belong to, and are never printed.

use std::fmt;
use std::io::{BufRead, Write};
use std::path::Path;

use twilight_http::Client;
use twilight_http::error::ErrorType;

use crate::config::{Secret, write_private_file};
use crate::telegram::Telegram;

/// Longest token accepted; real tokens are far shorter.
const MAX_TOKEN_LENGTH: usize = 200;
const MIN_TOKEN_LENGTH: usize = 20;

/// Discord answers 401 for a token it does not accept.
const HTTP_UNAUTHORIZED: u16 = 401;

/// Where the person chose to run the bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunChoice {
    /// Run in the background now and start automatically at login.
    Background,
    /// Run in this window.
    InThisWindow,
}

/// Why the setup did not finish.
#[derive(Debug)]
pub enum SetupError {
    /// The terminal was closed or input ended before the setup finished.
    InputEnded,
    /// Reading the answer or saving `config.toml` failed.
    Io(std::io::Error),
}

impl fmt::Display for SetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputEnded => formatter.write_str("Setup was not finished."),
            Self::Io(error) => write!(formatter, "Setup could not save its answers: {error}"),
        }
    }
}

impl std::error::Error for SetupError {}

impl From<std::io::Error> for SetupError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Runs the first-time setup in the terminal and saves the config to `config_path`.
pub async fn run(config_path: &Path) -> Result<(), SetupError> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut output = std::io::stdout();

    say(&mut output, "\nOneLastDua — first-time setup\n")?;
    let discord_token = ask_discord_token(&mut input, &mut output).await?;
    let telegram_token = ask_telegram_token(&mut input, &mut output).await?;
    write_private_file(
        config_path,
        &config_text(&discord_token, telegram_token.as_ref()),
    )?;
    say(&mut output, "✅ Saved.\n")?;
    Ok(())
}

/// Asks whether to run in the background (the default) or in this window.
pub fn ask_where_to_run() -> Result<RunChoice, SetupError> {
    let background = ask_yes_no(
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
        "\nHow should OneLastDua run?\n  \
         Y = in the background, and start automatically when you log in (recommended)\n  \
         n = only in this window, until you close it\n\
         Your choice (Y/n): ",
        true,
    )?;
    Ok(if background {
        RunChoice::Background
    } else {
        RunChoice::InThisWindow
    })
}

async fn ask_discord_token(
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Secret, SetupError> {
    say(
        output,
        "You need a Discord bot token. The guide shows how to create one:\n\
         Discord Developer Portal → your app → Bot → Reset Token.\n\
         Tip: the token shows on screen while you paste it, so don't share your screen now.\n",
    )?;
    loop {
        let Some(token) = ask_token(
            input,
            output,
            "Paste your Discord bot token and press Enter: ",
        )?
        else {
            continue;
        };
        say(output, "Checking the token with Discord...")?;
        match discord_bot_name(&token).await {
            Ok(name) => {
                say(output, &format!(" ✅ Works. Your bot is \"{name}\".\n"))?;
                return Ok(token);
            }
            Err(TokenCheck::Rejected) => say(
                output,
                " ❌ Discord rejected this token. Copy it again, or press Reset Token for a new one.\n",
            )?,
            Err(TokenCheck::Unreachable) => say(
                output,
                " ❌ Could not reach Discord. Check your internet connection, then try again.\n",
            )?,
        }
    }
}

async fn ask_telegram_token(
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<Secret>, SetupError> {
    let wanted = ask_yes_no(
        input,
        output,
        "\nAlso offer reminders on Telegram? Most people only need Discord. (y/N): ",
        false,
    )?;
    if !wanted {
        say(
            output,
            "OK, no Telegram. Discord won't show it as an option.\n",
        )?;
        return Ok(None);
    }
    say(
        output,
        "In Telegram, message @BotFather, send /newbot, and follow the steps.\n\
         It gives you a token. Leave it empty to skip Telegram.\n",
    )?;
    loop {
        let Some(token) = ask_token(
            input,
            output,
            "Paste your Telegram bot token and press Enter: ",
        )?
        else {
            say(output, "OK, no Telegram.\n")?;
            return Ok(None);
        };
        say(output, "Checking the token with Telegram...")?;
        match telegram_bot_name(&token).await {
            Ok(name) => {
                say(output, &format!(" ✅ Works. Your bot is @{name}.\n"))?;
                return Ok(Some(token));
            }
            Err(TokenCheck::Rejected) => say(
                output,
                " ❌ Telegram rejected this token. Copy it again from @BotFather.\n",
            )?,
            Err(TokenCheck::Unreachable) => {
                say(
                    output,
                    " ⚠️ Could not reach Telegram to check it. It is saved, and the bot keeps trying.\n",
                )?;
                return Ok(Some(token));
            }
        }
    }
}

/// Asks for a token. Returns `None` for an empty answer, and asks again after
/// an answer that cannot be a token.
fn ask_token(
    input: &mut impl BufRead,
    output: &mut impl Write,
    question: &str,
) -> Result<Option<Secret>, SetupError> {
    loop {
        let answer = ask(input, output, question)?;
        if answer.is_empty() {
            return Ok(None);
        }
        match clean_token(&answer) {
            Some(token) => return Ok(Some(Secret::new(token))),
            None => say(
                output,
                "That doesn't look like a token. Copy the whole token, with nothing else.\n",
            )?,
        }
    }
}

fn ask_yes_no(
    input: &mut impl BufRead,
    output: &mut impl Write,
    question: &str,
    default: bool,
) -> Result<bool, SetupError> {
    loop {
        if let Some(answer) = parse_yes_no(&ask(input, output, question)?, default) {
            return Ok(answer);
        }
        say(output, "Please answer y or n.\n")?;
    }
}

/// Prints `question` and returns the trimmed answer line.
fn ask(
    input: &mut impl BufRead,
    output: &mut impl Write,
    question: &str,
) -> Result<String, SetupError> {
    say(output, question)?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Err(SetupError::InputEnded);
    }
    Ok(line.trim().to_owned())
}

fn say(output: &mut impl Write, text: &str) -> Result<(), SetupError> {
    output.write_all(text.as_bytes())?;
    output.flush()?;
    Ok(())
}

/// An empty answer takes the default.
fn parse_yes_no(answer: &str, default: bool) -> Option<bool> {
    match answer.to_ascii_lowercase().as_str() {
        "" => Some(default),
        "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => None,
    }
}

/// Accepts a pasted token, ignoring surrounding quotes. Discord and Telegram
/// tokens only use letters, digits, `.`, `_`, `-`, and `:`; anything else is
/// refused, which also keeps `config.toml` valid.
fn clean_token(answer: &str) -> Option<String> {
    let token = answer.trim().trim_matches(['"', '\'']);
    let allowed = |character: char| {
        character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | ':')
    };
    let length_ok = (MIN_TOKEN_LENGTH..=MAX_TOKEN_LENGTH).contains(&token.len());
    (length_ok && token.chars().all(allowed)).then(|| token.to_owned())
}

/// The saved `config.toml`. Tokens were checked by [`clean_token`], so they
/// need no escaping.
fn config_text(discord_token: &Secret, telegram_token: Option<&Secret>) -> String {
    let telegram = match telegram_token {
        Some(token) => format!("telegram_token = \"{}\"\n", token.expose()),
        None => "# Telegram is off. To turn it on, put a token from @BotFather here.\n\
                 telegram_token = \"replace-me\"\n"
            .to_owned(),
    };
    format!(
        "# OneLastDua configuration, written by the first-time setup.\n\
         # Never share this file or upload it anywhere: it contains your bot's secret token.\n\
         discord_token = \"{}\"\n\
         {telegram}",
        discord_token.expose()
    )
}

/// The result of checking a token with its service.
enum TokenCheck {
    Rejected,
    Unreachable,
}

async fn discord_bot_name(token: &Secret) -> Result<String, TokenCheck> {
    let client = Client::new(token.expose().to_owned());
    // The first rejection arrives as an HTTP 401 response; twilight only uses
    // `Unauthorized` for later requests with the same client.
    let response = client
        .current_user()
        .await
        .map_err(|error| match error.kind() {
            ErrorType::Unauthorized => TokenCheck::Rejected,
            ErrorType::Response { status, .. } if status.get() == HTTP_UNAUTHORIZED => {
                TokenCheck::Rejected
            }
            _ => TokenCheck::Unreachable,
        })?;
    let user = response
        .model()
        .await
        .map_err(|_| TokenCheck::Unreachable)?;
    Ok(user.name)
}

async fn telegram_bot_name(token: &Secret) -> Result<String, TokenCheck> {
    let telegram = Telegram::new(token.clone()).map_err(|_| TokenCheck::Unreachable)?;
    telegram.username().await.map_err(|error| {
        if error.is_bad_token() {
            TokenCheck::Rejected
        } else {
            TokenCheck::Unreachable
        }
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::config::Config;

    const FAKE_DISCORD: &str = "MTAw.fake-discord.token_for-tests";
    const FAKE_TELEGRAM: &str = "123456:fake-telegram_token-for-tests";

    #[test]
    fn pasted_tokens_are_cleaned() {
        assert_eq!(
            clean_token(&format!("  \"{FAKE_DISCORD}\" ")).as_deref(),
            Some(FAKE_DISCORD)
        );
        assert_eq!(clean_token(FAKE_TELEGRAM).as_deref(), Some(FAKE_TELEGRAM));
    }

    #[test]
    fn answers_that_cannot_be_tokens_are_refused() {
        assert!(clean_token("short").is_none());
        assert!(clean_token("a token with spaces in it, too long").is_none());
        assert!(clean_token(&format!("{FAKE_DISCORD}\"\nextra = 1")).is_none());
        assert!(clean_token(&"a".repeat(MAX_TOKEN_LENGTH + 1)).is_none());
    }

    #[test]
    fn yes_no_answers_are_read() {
        assert_eq!(parse_yes_no("", true), Some(true));
        assert_eq!(parse_yes_no("", false), Some(false));
        assert_eq!(parse_yes_no("Y", false), Some(true));
        assert_eq!(parse_yes_no("no", true), Some(false));
        assert_eq!(parse_yes_no("maybe", true), None);
    }

    #[test]
    fn the_saved_config_can_be_loaded() {
        let discord = Secret::new(FAKE_DISCORD.to_owned());
        let telegram = Secret::new(FAKE_TELEGRAM.to_owned());

        let without =
            Config::parse(&config_text(&discord, None), Path::new("config.toml")).unwrap();
        let with = Config::parse(
            &config_text(&discord, Some(&telegram)),
            Path::new("config.toml"),
        )
        .unwrap();

        assert_eq!(without.discord_token.expose(), FAKE_DISCORD);
        assert!(without.telegram_token.is_none());
        assert_eq!(
            with.telegram_token.as_ref().map(Secret::expose),
            Some(FAKE_TELEGRAM)
        );
    }

    #[test]
    fn an_empty_answer_skips_an_optional_token() {
        let mut input = Cursor::new("\n");
        let mut output = Vec::new();

        let token = ask_token(&mut input, &mut output, "Token: ").unwrap();

        assert!(token.is_none());
    }

    #[test]
    fn closed_input_ends_the_setup() {
        let mut input = Cursor::new("");
        let mut output = Vec::new();

        let result = ask_yes_no(&mut input, &mut output, "Continue? ", true);

        assert!(matches!(result, Err(SetupError::InputEnded)));
    }
}
