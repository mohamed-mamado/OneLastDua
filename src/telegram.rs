//! Telegram delivery and account linking.
//!
//! Outbound only: HTTPS requests to `api.telegram.org`. New messages are fetched
//! with long polling (`getUpdates`), never a webhook, so nothing listens for
//! incoming connections.
//! API reference: <https://core.telegram.org/bots/api>

use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::Request;
use http::header::CONTENT_TYPE;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper_rustls::{ConfigBuilderExt as _, HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::json;
use tokio::sync::mpsc;

use crate::config::Secret;
use crate::log;

/// How long a link code from `/onelastdua` can be used.
pub const LINK_CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);

const API_BASE: &str = "https://api.telegram.org";

/// How long Telegram may hold a `getUpdates` request open while waiting for a message.
/// Long polling keeps the app idle: one request waits instead of many short ones.
const POLL_TIMEOUT_SECS: u64 = 50;

/// Gives up on a request that takes longer than this.
const POLL_REQUEST_TIMEOUT: Duration = Duration::from_secs(POLL_TIMEOUT_SECS + 15);
const SEND_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Bounds memory use: no Telegram answer we need is anywhere near this size.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// At most this many messages per `getUpdates` answer.
const MAX_UPDATES_PER_POLL: u8 = 20;

/// Waits after a failed poll, doubling up to the maximum, so an outage never becomes a busy loop.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);

/// A rate-limited send is retried once if Telegram asks to wait no longer than this.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);

/// Link codes are this many random bytes, written as lowercase hex.
const LINK_CODE_BYTES: usize = 16;

/// What the Telegram background tasks report to the main loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramEvent {
    /// Connected; `username` is the bot's Telegram username, used in link URLs.
    Ready { username: String },
    /// Someone pressed Start in a private chat. `code` is a well-formed link code, if any.
    Start { chat_id: i64, code: Option<String> },
    /// A reminder could not reach this linked chat: the user blocked the bot or deleted the chat.
    ChatUnreachable { user_id: u64, chat_id: i64 },
}

/// Why a Telegram request failed. Never includes the token, which is part of every request URL.
#[derive(Debug)]
pub enum TelegramError {
    /// The secure connection could not be configured.
    Tls(rustls::Error),
    /// The request could not be built or encoded.
    InvalidRequest,
    /// Telegram could not be reached.
    Connection,
    /// Telegram did not answer in time.
    Timeout,
    /// The answer was too large or not the expected JSON.
    UnreadableResponse,
    /// Telegram refused the request.
    Api { code: u16, retry_after: Option<u64> },
    /// The system could not provide random bytes for a link code.
    Randomness,
}

impl TelegramError {
    /// The bot token is wrong: Telegram answers 401 for unknown tokens and 404 for malformed ones.
    pub fn is_bad_token(&self) -> bool {
        matches!(
            self,
            Self::Api {
                code: 401 | 404,
                ..
            }
        )
    }

    /// The user blocked the bot or deleted the chat, so messages can no longer reach them.
    pub fn is_chat_unreachable(&self) -> bool {
        matches!(self, Self::Api { code: 403, .. })
    }
}

impl fmt::Display for TelegramError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tls(error) => write!(formatter, "could not set up a secure connection: {error}"),
            Self::InvalidRequest => formatter.write_str("could not build the request"),
            Self::Connection => formatter.write_str("could not reach Telegram"),
            Self::Timeout => formatter.write_str("Telegram did not answer in time"),
            Self::UnreadableResponse => formatter.write_str("Telegram's answer was unreadable"),
            Self::Api {
                code: 409,
                retry_after: _,
            } => formatter.write_str(
                "Telegram refused the request (error 409): another program is using this \
                 Telegram bot, or it has a webhook set",
            ),
            Self::Api {
                code,
                retry_after: _,
            } => write!(formatter, "Telegram refused the request (error {code})"),
            Self::Randomness => formatter.write_str("could not create a random link code"),
        }
    }
}

impl std::error::Error for TelegramError {}

/// A Telegram Bot API client.
#[derive(Clone)]
pub struct Telegram {
    http: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    token: Secret,
}

impl fmt::Debug for Telegram {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Telegram { .. }")
    }
}

impl Telegram {
    /// Creates a client that only speaks HTTPS, verified by the operating system's certificate store.
    pub fn new(token: Secret) -> Result<Self, TelegramError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(TelegramError::Tls)?
            .try_with_platform_verifier()
            .map_err(TelegramError::Tls)?
            .with_no_client_auth();
        let mut tcp = HttpConnector::new();
        // Lets the TLS layer handle `https://` URLs; `https_only` still refuses plain HTTP.
        tcp.enforce_http(false);
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_only()
            .enable_http1()
            .wrap_connector(tcp);
        let http = Client::builder(TokioExecutor::new()).build(connector);
        Ok(Self { http, token })
    }

    /// Sends a message formatted with Telegram's HTML subset.
    pub async fn send_message(&self, chat_id: i64, html: &str) -> Result<(), TelegramError> {
        let body = json!({
            "chat_id": chat_id,
            "text": html,
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
        });
        let _: IgnoredAny = self
            .call("sendMessage", &body, SEND_REQUEST_TIMEOUT)
            .await?;
        Ok(())
    }

    /// Like [`Self::send_message`], but waits and retries once if Telegram asks to slow down.
    pub async fn send_message_respecting_rate_limit(
        &self,
        chat_id: i64,
        html: &str,
    ) -> Result<(), TelegramError> {
        match self.send_message(chat_id, html).await {
            Err(TelegramError::Api {
                code: 429,
                retry_after: Some(seconds),
            }) if Duration::from_secs(seconds) <= MAX_RATE_LIMIT_WAIT => {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                self.send_message(chat_id, html).await
            }
            result => result,
        }
    }

    /// The bot's Telegram username. Also checks that the token works.
    pub async fn username(&self) -> Result<String, TelegramError> {
        let me: BotUser = self.call("getMe", &json!({}), SEND_REQUEST_TIMEOUT).await?;
        me.username
            .filter(|name| is_valid_username(name))
            .ok_or(TelegramError::UnreadableResponse)
    }

    async fn updates(&self, offset: i64) -> Result<Vec<Update>, TelegramError> {
        let body = json!({
            "offset": offset,
            "limit": MAX_UPDATES_PER_POLL,
            "timeout": POLL_TIMEOUT_SECS,
            "allowed_updates": ["message"],
        });
        self.call("getUpdates", &body, POLL_REQUEST_TIMEOUT).await
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        body: &serde_json::Value,
        timeout: Duration,
    ) -> Result<T, TelegramError> {
        let body = serde_json::to_vec(body).map_err(|_| TelegramError::InvalidRequest)?;
        let request = Request::post(format!("{API_BASE}/bot{}/{method}", self.token.expose()))
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| TelegramError::InvalidRequest)?;

        let exchange = async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|_| TelegramError::Connection)?;
            let status = response.status().as_u16();
            let bytes = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|_| TelegramError::UnreadableResponse)?
                .to_bytes();
            Ok::<_, TelegramError>((status, bytes))
        };
        let (status, bytes) = tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| TelegramError::Timeout)??;

        let answer: ApiAnswer<T> =
            serde_json::from_slice(&bytes).map_err(|_| TelegramError::UnreadableResponse)?;
        match answer {
            ApiAnswer {
                ok: true,
                result: Some(result),
                ..
            } => Ok(result),
            ApiAnswer {
                error_code,
                parameters,
                ..
            } => Err(TelegramError::Api {
                code: error_code.unwrap_or(status),
                retry_after: parameters.and_then(|parameters| parameters.retry_after),
            }),
        }
    }
}

/// Fetches new Telegram messages until the main loop stops listening, and reports
/// what matters. Stops for good if the token is wrong; other errors are retried with a growing pause.
pub async fn poll(telegram: Telegram, events: mpsc::Sender<TelegramEvent>) {
    let mut retry_delay = FIRST_RETRY_DELAY;

    let username = loop {
        match telegram.username().await {
            Ok(username) => break username,
            Err(error) if error.is_bad_token() => {
                log::error(
                    "Telegram rejected the bot token. Check `telegram_token` in config.toml. \
                     Telegram reminders are off until the app restarts.",
                );
                return;
            }
            Err(error) => {
                log::warn(&format!("Could not connect to Telegram: {error}"));
                retry_delay = wait_before_retry(&error, retry_delay).await;
            }
        }
    };
    if events
        .send(TelegramEvent::Ready { username })
        .await
        .is_err()
    {
        return;
    }
    log::info("Connected to Telegram.");

    retry_delay = FIRST_RETRY_DELAY;
    let mut offset = 0;
    loop {
        match telegram.updates(offset).await {
            Ok(updates) => {
                retry_delay = FIRST_RETRY_DELAY;
                for update in updates {
                    // Asking for later updates only confirms these, so Telegram stops resending them.
                    offset = offset.max(update.update_id.saturating_add(1));
                    let Some(event) = event_from(update) else {
                        continue;
                    };
                    if events.send(event).await.is_err() {
                        return;
                    }
                }
            }
            Err(error) if error.is_bad_token() => {
                log::error("Telegram rejected the bot token. Telegram reminders are off.");
                return;
            }
            Err(error) => {
                log::warn(&format!("Could not fetch Telegram messages: {error}"));
                retry_delay = wait_before_retry(&error, retry_delay).await;
            }
        }
    }
}

/// Waits before retrying, honoring Telegram's own `retry_after`. Returns the next delay.
async fn wait_before_retry(error: &TelegramError, delay: Duration) -> Duration {
    let wait = match error {
        TelegramError::Api {
            retry_after: Some(seconds),
            ..
        } => Duration::from_secs(*seconds).min(MAX_RETRY_DELAY),
        _ => delay,
    };
    tokio::time::sleep(wait).await;
    (delay * 2).min(MAX_RETRY_DELAY)
}

/// Keeps only `/start` messages in private chats. Everything else is ignored and never stored.
fn event_from(update: Update) -> Option<TelegramEvent> {
    let message = update.message?;
    if message.chat.kind != "private" {
        return None;
    }
    let code = start_command_code(message.text.as_deref()?)?;
    Some(TelegramEvent::Start {
        chat_id: message.chat.id,
        code: code.map(str::to_owned),
    })
}

/// For a `/start` message, returns its link code if it is well formed.
/// Returns `None` if the message is not `/start` at all.
/// Deep links arrive as `/start <code>`: <https://core.telegram.org/bots/features#deep-linking>
fn start_command_code(text: &str) -> Option<Option<&str>> {
    let mut words = text.split_whitespace();
    if words.next()? != "/start" {
        return None;
    }
    let code = words.next().filter(|code| is_link_code(code));
    Some(code)
}

fn is_link_code(text: &str) -> bool {
    text.len() == LINK_CODE_BYTES * 2
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Telegram usernames use only letters, digits, and underscores.
fn is_valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Creates a new random, single-use link code, safe to put in a URL.
pub fn new_link_code() -> Result<String, TelegramError> {
    let mut bytes = [0_u8; LINK_CODE_BYTES];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| TelegramError::Randomness)?;
    let mut code = String::with_capacity(LINK_CODE_BYTES * 2);
    for byte in bytes {
        let _ = write!(code, "{byte:02x}");
    }
    Ok(code)
}

/// The link that opens the bot in Telegram with the code ready to send.
pub fn link_url(username: &str, code: &str) -> String {
    format!("https://t.me/{username}?start={code}")
}

/// The general answer to every Telegram API call.
#[derive(Deserialize)]
struct ApiAnswer<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<u16>,
    parameters: Option<ResponseParameters>,
}

#[derive(Deserialize)]
struct ResponseParameters {
    retry_after: Option<u64>,
}

#[derive(Deserialize)]
struct BotUser {
    username: Option<String>,
}

/// Only the fields we use are read; names and other personal details are skipped.
#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<IncomingMessage>,
}

#[derive(Deserialize)]
struct IncomingMessage {
    chat: Chat,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "0123456789abcdef0123456789abcdef";

    fn update(chat_type: &str, text: &str) -> Update {
        serde_json::from_value(json!({
            "update_id": 7,
            "message": {
                "message_id": 1,
                "from": { "id": 42, "is_bot": false, "first_name": "Test" },
                "chat": { "id": 42, "type": chat_type, "first_name": "Test" },
                "date": 0,
                "text": text,
            },
        }))
        .unwrap()
    }

    #[test]
    fn start_with_a_code_is_recognized() {
        assert_eq!(
            start_command_code(&format!("/start {CODE}")),
            Some(Some(CODE))
        );
    }

    #[test]
    fn start_without_a_valid_code_has_no_code() {
        assert_eq!(start_command_code("/start"), Some(None));
        assert_eq!(start_command_code("/start ABC"), Some(None));
        assert_eq!(start_command_code("/start 0123'; DROP TABLE x"), Some(None));
    }

    #[test]
    fn other_messages_are_not_start() {
        assert_eq!(start_command_code("hello"), None);
        assert_eq!(start_command_code("/startx"), None);
        assert_eq!(start_command_code(""), None);
    }

    #[test]
    fn only_private_chats_produce_events() {
        assert_eq!(
            event_from(update("private", &format!("/start {CODE}"))),
            Some(TelegramEvent::Start {
                chat_id: 42,
                code: Some(CODE.to_owned()),
            })
        );
        assert_eq!(event_from(update("group", &format!("/start {CODE}"))), None);
        assert_eq!(event_from(update("private", "hello")), None);
    }

    #[test]
    fn link_codes_are_random_and_well_formed() {
        let first = new_link_code().unwrap();
        let second = new_link_code().unwrap();

        assert!(is_link_code(&first), "{first}");
        assert_ne!(first, second);
    }

    #[test]
    fn the_link_opens_the_bot_with_the_code() {
        assert_eq!(
            link_url("TestBot", CODE),
            format!("https://t.me/TestBot?start={CODE}")
        );
    }

    #[test]
    fn usernames_are_checked_before_use_in_links() {
        assert!(is_valid_username("OneLastDua_bot"));
        assert!(!is_valid_username("bad/name"));
        assert!(!is_valid_username(""));
    }

    #[test]
    fn telegram_error_codes_are_classified() {
        let api_error = |code| TelegramError::Api {
            code,
            retry_after: None,
        };
        assert!(api_error(401).is_bad_token());
        assert!(api_error(404).is_bad_token());
        assert!(api_error(403).is_chat_unreachable());
        assert!(!api_error(429).is_chat_unreachable());
    }
}
