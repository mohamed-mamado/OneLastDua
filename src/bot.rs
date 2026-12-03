//! The Discord connection: receives events and turns them into reminders.
//!
//! Outbound only: one secure WebSocket to Discord's gateway, HTTPS requests
//! to Discord's API, and, if configured, HTTPS requests to Telegram's API.
//! Nothing listens for incoming connections.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::mpsc;
use twilight_gateway::error::{ReceiveMessageError, ReceiveMessageErrorType};
use twilight_gateway::{
    CloseFrame, Event, EventTypeFlags, Intents, Shard, ShardId, StreamExt as _,
};
use twilight_http::Client;
use twilight_http::api_error::ApiError;
use twilight_http::error::ErrorType;
use twilight_model::application::interaction::message_component::MessageComponentInteractionData;
use twilight_model::application::interaction::{Interaction, InteractionData};
use twilight_model::channel::message::component::Component;
use twilight_model::channel::message::{AllowedMentions, MessageFlags};
use twilight_model::channel::permission_overwrite::{PermissionOverwrite, PermissionOverwriteType};
use twilight_model::gateway::payload::incoming::{GuildCreate, GuildDelete};
use twilight_model::guild::Permissions;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use twilight_model::id::Id;
use twilight_model::id::marker::{ApplicationMarker, ChannelMarker, InteractionMarker, UserMarker};
use twilight_model::voice::VoiceState;

use crate::config::Config;
use crate::database::{Database, DatabaseError};
use crate::dua;
use crate::dua_all::{self, Cooldowns};
use crate::log;
use crate::reminder::{self, Gathering, VoicePosition};
use crate::settings::Destination;
use crate::setup::{self, Action, Caller, View};
use crate::telegram::{self, Telegram, TelegramEvent};
use crate::voice_tracker::VoiceTracker;

/// Server info and voice changes. Neither is a privileged intent.
const INTENTS: Intents = Intents::GUILDS.union(Intents::GUILD_VOICE_STATES);

/// The only events the bot reads; everything else is skipped without parsing.
const WANTED_EVENTS: EventTypeFlags = EventTypeFlags::READY
    .union(EventTypeFlags::GUILD_CREATE)
    .union(EventTypeFlags::GUILD_UPDATE)
    .union(EventTypeFlags::GUILD_DELETE)
    .union(EventTypeFlags::VOICE_STATE_UPDATE)
    .union(EventTypeFlags::INTERACTION_CREATE);

/// Room for Telegram events waiting to be handled; senders wait when it is full.
const TELEGRAM_EVENT_QUEUE: usize = 32;

/// How often stale gatherings and expired link codes are removed. The first run happens at startup.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Discord JSON error code: "Cannot send messages to this user".
/// <https://docs.discord.com/developers/topics/opcodes-and-status-codes>
const CANNOT_MESSAGE_USER: u64 = 50007;

/// Discord gateway close codes that mean the bot cannot connect until the
/// operator fixes something. Same source as above.
const CLOSE_AUTHENTICATION_FAILED: u16 = 4004;
const CLOSE_DISALLOWED_INTENTS: u16 = 4014;

/// Why the bot stopped.
#[derive(Debug)]
pub enum BotError {
    /// Discord closed the connection for good.
    Disconnected { close_code: Option<u16> },
    /// The app could not listen for Ctrl+C or the stop signal.
    ShutdownSignal(std::io::Error),
}

impl fmt::Display for BotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected {
                close_code: Some(CLOSE_AUTHENTICATION_FAILED),
            } => formatter.write_str(
                "Discord rejected the bot token. Check `discord_token` in config.toml, \
                 or reset the token in the Discord Developer Portal.",
            ),
            Self::Disconnected {
                close_code: Some(CLOSE_DISALLOWED_INTENTS),
            } => formatter.write_str(
                "Discord refused the bot's permissions (intents). \
                 Check the bot's settings in the Discord Developer Portal.",
            ),
            Self::Disconnected {
                close_code: Some(code),
            } => write!(formatter, "Discord closed the connection (code {code})."),
            Self::Disconnected { close_code: None } => {
                formatter.write_str("The connection to Discord ended.")
            }
            Self::ShutdownSignal(error) => {
                write!(formatter, "Could not listen for the stop signal: {error}")
            }
        }
    }
}

impl std::error::Error for BotError {}

/// Connects to Discord and handles events until Ctrl+C or a fatal error.
pub async fn run(config: &Config, database: Database) -> Result<(), BotError> {
    let token = config.discord_token.expose().to_owned();
    let (telegram_events, mut telegram_inbox) = mpsc::channel(TELEGRAM_EVENT_QUEUE);
    let telegram = start_telegram(config, &telegram_events);
    let mut bot = Bot {
        http: Arc::new(Client::new(token.clone())),
        database,
        voice: VoiceTracker::default(),
        dua_all_cooldowns: Cooldowns::default(),
        telegram,
        telegram_bot: None,
        telegram_events,
    };
    let mut shard = Shard::new(ShardId::ONE, token, INTENTS);
    let mut cleanup = tokio::time::interval(CLEANUP_INTERVAL);
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let mut closing = false;
    let mut last_close_code = None;

    loop {
        tokio::select! {
            signal = &mut shutdown, if !closing => {
                signal.map_err(BotError::ShutdownSignal)?;
                log::info("Shutting down.");
                shard.close(CloseFrame::NORMAL);
                closing = true;
            }
            _ = cleanup.tick() => bot.clean_up(),
            // The bot keeps a sender, so this channel never closes and `None` never arrives.
            Some(event) = telegram_inbox.recv() => bot.on_telegram_event(event),
            item = shard.next_event(WANTED_EVENTS) => match item {
                None if closing => return Ok(()),
                None => return Err(BotError::Disconnected { close_code: last_close_code }),
                // After `close`, the shard would reconnect if polled again; stop at the close
                // message, as the `Shard::close` docs show.
                Some(Ok(Event::GatewayClose(_))) if closing => return Ok(()),
                Some(Ok(Event::GatewayClose(frame))) => {
                    last_close_code = frame.map(|frame| frame.code);
                }
                Some(Ok(event)) => bot.handle_event(event),
                Some(Err(error)) => log::warn(describe_receive_error(&error)),
            },
        }
    }
}

/// Completes on Ctrl+C, or on Linux and macOS also on SIGTERM, which
/// `onelastdua stop`, systemd, and launchd use to ask the app to exit.
#[cfg(unix)]
async fn shutdown_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

/// Completes on Ctrl+C. On Windows, `onelastdua stop` ends the process directly.
#[cfg(not(unix))]
async fn shutdown_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

/// Starts polling Telegram in the background if a Telegram token is configured.
fn start_telegram(config: &Config, events: &mpsc::Sender<TelegramEvent>) -> Option<Telegram> {
    let token = config.telegram_token.clone()?;
    match Telegram::new(token) {
        Ok(telegram) => {
            log::info("Connecting to Telegram...");
            tokio::spawn(telegram::poll(telegram.clone(), events.clone()));
            Some(telegram)
        }
        Err(error) => {
            log::error(&format!(
                "Telegram reminders are off: {error}. Discord keeps working."
            ));
            None
        }
    }
}

struct Bot {
    http: Arc<Client>,
    database: Database,
    voice: VoiceTracker,
    dua_all_cooldowns: Cooldowns,
    /// `None` when no Telegram token is configured.
    telegram: Option<Telegram>,
    /// The Telegram bot's username, known once Telegram is connected.
    telegram_bot: Option<String>,
    /// Lets background deliveries report Telegram chats that can no longer be reached.
    telegram_events: mpsc::Sender<TelegramEvent>,
}

impl Bot {
    /// Handles one event. Errors are logged and never stop the bot.
    fn handle_event(&mut self, event: Event) {
        let result = match event {
            Event::Ready(ready) => {
                log::info("Connected to Discord.");
                self.register_commands(ready.application.id);
                Ok(())
            }
            Event::InteractionCreate(interaction) => self.on_interaction(&interaction.0),
            Event::GuildCreate(guild) => self.on_server_available(&guild),
            Event::GuildUpdate(update) => {
                self.voice
                    .set_afk_channel(update.id.get(), update.afk_channel_id.map(Id::get));
                Ok(())
            }
            Event::GuildDelete(deleted) => self.on_server_gone(&deleted),
            Event::VoiceStateUpdate(update) => self.on_voice_change(&update.0),
            _ => Ok(()),
        };

        if let Err(error) = result {
            log::warn(&format!("Could not handle a Discord event: {error}"));
        }
    }

    /// Called when the bot connects or joins a server: Discord sends who is in voice right now.
    fn on_server_available(&mut self, guild: &GuildCreate) -> Result<(), DatabaseError> {
        let GuildCreate::Available(guild) = guild else {
            return Ok(());
        };
        let guild_id = guild.id.get();
        let members_in_voice = guild.voice_states.iter().filter_map(|state| {
            state
                .channel_id
                .map(|channel_id| (state.user_id.get(), channel_id.get()))
        });

        self.voice.load_server(
            guild_id,
            guild.afk_channel_id.map(Id::get),
            members_in_voice,
        );
        reconcile_server(&self.database, &self.voice, guild_id, SystemTime::now())
    }

    fn on_server_gone(&mut self, deleted: &GuildDelete) -> Result<(), DatabaseError> {
        let guild_id = deleted.id.get();
        self.voice.remove_server(guild_id);

        // `unavailable` is set during a Discord outage; it is `None` only when the bot was removed.
        if deleted.unavailable.is_none() {
            self.database.forget_server(guild_id)?;
        }
        Ok(())
    }

    fn on_voice_change(&mut self, state: &VoiceState) -> Result<(), DatabaseError> {
        // Voice changes outside servers (private calls) are out of scope.
        let Some(guild_id) = state.guild_id.map(Id::get) else {
            return Ok(());
        };
        let user_id = state.user_id.get();
        let (from, to) = self
            .voice
            .move_member(guild_id, user_id, state.channel_id.map(Id::get));

        let Some(settings) = self
            .database
            .user_settings(user_id, guild_id)?
            .filter(|settings| settings.enabled)
        else {
            return Ok(());
        };

        let gathering = self.database.gathering(user_id, guild_id)?;
        let outcome = reminder::decide(from, to, gathering, &settings.reminder, SystemTime::now());

        // Mute and deafen changes leave the gathering as it was; skip the write.
        if outcome.gathering != gathering {
            self.database
                .save_gathering(user_id, guild_id, outcome.gathering)?;
        }
        if outcome.send_dua {
            self.deliver(settings.destination, guild_id, user_id)?;
        }
        Ok(())
    }

    /// Sends the reminder in the background, so slow deliveries never delay other events.
    fn deliver(
        &self,
        destination: Destination,
        guild_id: u64,
        user_id: u64,
    ) -> Result<(), DatabaseError> {
        let http = Arc::clone(&self.http);
        match destination {
            Destination::DirectMessage => {
                tokio::spawn(async move {
                    let message = dua::reminder_message();
                    if let Err(error) = send_direct_message(&http, user_id, &message).await {
                        log::warn(&format!("Could not send a reminder DM: {error}"));
                    }
                });
            }
            Destination::ServerChannel => match self.database.bot_channel(guild_id)? {
                Some(channel_id) => {
                    tokio::spawn(async move {
                        let message = dua::channel_reminder_message(user_id);
                        if let Err(error) =
                            post_in_channel(&http, channel_id, &message, &[user_id]).await
                        {
                            log::warn(&format!(
                                "Could not post a reminder in the bot channel: {error}"
                            ));
                        }
                    });
                }
                None => {
                    if self
                        .database
                        .record_no_bot_channel_notice(user_id, guild_id)?
                    {
                        tokio::spawn(async move {
                            notify_no_bot_channel(&http, guild_id, user_id).await;
                        });
                    }
                }
            },
            Destination::Telegram => self.deliver_by_telegram(user_id)?,
        }
        Ok(())
    }

    /// Sends the reminder to the user's linked Telegram chat. Without a link or a
    /// working Telegram connection, it is skipped; `/onelastdua` tells the user why.
    fn deliver_by_telegram(&self, user_id: u64) -> Result<(), DatabaseError> {
        let Some(telegram) = self.telegram.clone() else {
            log::warn("Skipped a Telegram reminder: Telegram is not configured.");
            return Ok(());
        };
        let Some(chat_id) = self.database.telegram_chat(user_id)? else {
            log::info("Skipped a Telegram reminder: the user has not linked Telegram.");
            return Ok(());
        };
        let events = self.telegram_events.clone();
        tokio::spawn(async move {
            let message = dua::telegram_message();
            let Err(error) = telegram
                .send_message_respecting_rate_limit(chat_id, &message)
                .await
            else {
                return;
            };
            log::warn(&format!("Could not send a Telegram reminder: {error}"));
            if error.is_chat_unreachable() {
                let _ = events
                    .send(TelegramEvent::ChatUnreachable { user_id, chat_id })
                    .await;
            }
        });
        Ok(())
    }

    /// Handles what the Telegram tasks report. Errors are logged and never stop the bot.
    fn on_telegram_event(&mut self, event: TelegramEvent) {
        let result = match event {
            TelegramEvent::Ready { username } => {
                self.telegram_bot = Some(username);
                Ok(())
            }
            TelegramEvent::Start { chat_id, code } => self.on_telegram_start(chat_id, code),
            // Blocked or deleted chat: drop the link so `/onelastdua` asks the user to link again.
            TelegramEvent::ChatUnreachable { user_id, chat_id } => {
                self.database.unlink_telegram(user_id, chat_id)
            }
        };
        if let Err(error) = result {
            log::warn(&format!("Could not handle a Telegram event: {error}"));
        }
    }

    /// Someone pressed Start in Telegram: link their chat if the code is valid, and tell them.
    fn on_telegram_start(
        &mut self,
        chat_id: i64,
        code: Option<String>,
    ) -> Result<(), DatabaseError> {
        let Some(telegram) = self.telegram.clone() else {
            return Ok(());
        };
        let reply = match code {
            Some(code) => {
                match self
                    .database
                    .redeem_telegram_link_code(&code, chat_id, SystemTime::now())?
                {
                    Some(_) => TELEGRAM_LINKED,
                    None => TELEGRAM_LINK_EXPIRED,
                }
            }
            None => TELEGRAM_HOW_TO_LINK,
        };
        tokio::spawn(async move {
            if let Err(error) = telegram
                .send_message_respecting_rate_limit(chat_id, reply)
                .await
            {
                log::warn(&format!("Could not answer in Telegram: {error}"));
            }
        });
        Ok(())
    }

    /// Registers the slash commands. Replacing the full list on every start keeps
    /// Discord in sync with this version of the app.
    fn register_commands(&self, application_id: Id<ApplicationMarker>) {
        let http = Arc::clone(&self.http);
        tokio::spawn(async move {
            let commands = [setup::command(), dua_all::command()];
            if let Err(error) = http
                .interaction(application_id)
                .set_global_commands(&commands)
                .await
            {
                log::warn(&format!(
                    "Could not register slash commands: {}",
                    describe_http_error(&error)
                ));
            }
        });
    }

    /// Handles `/onelastdua` and clicks on its buttons and menus.
    fn on_interaction(&mut self, interaction: &Interaction) -> Result<(), DatabaseError> {
        let (Some(guild_id), Some(user_id)) = (interaction.guild_id, interaction.author_id())
        else {
            return Ok(());
        };
        // A server can add just the commands without the bot. The bot would never see its voice
        // channels or its removal, so settings saved there would never be used or cleaned up.
        if !self.voice.knows_server(guild_id.get()) {
            let reply = Reply::to(
                interaction,
                InteractionResponseType::ChannelMessageWithSource,
            );
            let http = Arc::clone(&self.http);
            tokio::spawn(async move {
                reply.respond(&http, BOT_NOT_IN_SERVER).await;
            });
            return Ok(());
        }
        let (action, response_kind) = match &interaction.data {
            Some(InteractionData::ApplicationCommand(command))
                if command.name == dua_all::COMMAND_NAME =>
            {
                self.on_dua_all(interaction, guild_id.get(), user_id.get());
                return Ok(());
            }
            Some(InteractionData::ApplicationCommand(command))
                if command.name == setup::COMMAND_NAME =>
            {
                (
                    Some(Action::Open),
                    InteractionResponseType::ChannelMessageWithSource,
                )
            }
            Some(InteractionData::MessageComponent(component)) => {
                let action = setup::parse_component(&component.custom_id, &component.values)
                    .filter(|action| is_genuine_bot_channel_choice(action, component));
                (action, InteractionResponseType::UpdateMessage)
            }
            _ => return Ok(()),
        };

        let caller = Caller {
            user_id: user_id.get(),
            guild_id: guild_id.get(),
            is_admin: interaction
                .member
                .as_ref()
                .and_then(|member| member.permissions)
                .is_some_and(|permissions| {
                    permissions.intersects(Permissions::ADMINISTRATOR | Permissions::MANAGE_GUILD)
                }),
        };
        let view = setup::handle(
            action,
            &caller,
            self.telegram_bot.as_deref(),
            &mut self.database,
        )
        .and_then(|view| {
            start_gatherings_for_member(
                &self.database,
                &self.voice,
                caller.user_id,
                SystemTime::now(),
            )?;
            Ok(view)
        })
        .unwrap_or_else(|error| {
            log::warn(&format!("Could not complete a setup step: {error}"));
            View {
                content: "Something went wrong. Please try again.".to_owned(),
                components: Vec::new(),
                send_test_dm: false,
                test_bot_channel: None,
            }
        });

        let reply = Reply::to(interaction, response_kind);
        let http = Arc::clone(&self.http);
        tokio::spawn(async move {
            reply.send(&http, view, user_id.get(), guild_id.get()).await;
        });
        Ok(())
    }

    /// Posts the dua in the caller's voice channel chat, mentioning everyone in the call.
    fn on_dua_all(&mut self, interaction: &Interaction, guild_id: u64, user_id: u64) {
        let reply = Reply::to(
            interaction,
            InteractionResponseType::ChannelMessageWithSource,
        );
        let http = Arc::clone(&self.http);

        let VoicePosition::Normal { channel_id } = self.voice.position(guild_id, user_id) else {
            tokio::spawn(async move {
                reply
                    .respond(
                        &http,
                        "Join a voice channel first, then use `/dua-all` there.",
                    )
                    .await;
            });
            return;
        };
        let used_in = interaction.channel.as_ref().map(|channel| channel.id.get());
        if used_in != Some(channel_id) {
            tokio::spawn(async move {
                reply
                    .respond(
                        &http,
                        &format!("Use `/dua-all` in your voice channel's chat: <#{channel_id}>."),
                    )
                    .await;
            });
            return;
        }
        if !self.dua_all_cooldowns.try_claim(channel_id, Instant::now()) {
            tokio::spawn(async move {
                reply
                    .respond(
                        &http,
                        "This call was reminded less than a minute ago. Please wait a moment.",
                    )
                    .await;
            });
            return;
        }

        let members: Vec<u64> = self
            .voice
            .members_in_voice(guild_id)
            .into_iter()
            .filter(|(_, position)| *position == VoicePosition::Normal { channel_id })
            .map(|(member_id, _)| member_id)
            .collect();
        let (message, mentioned) = dua_all::compose_message(user_id, &members);

        // The reminder is the public answer to the command itself. Answers to a
        // command need no channel permissions, so this works in any voice chat
        // where the member can use the command.
        tokio::spawn(async move {
            reply.respond_publicly(&http, &message, &mentioned).await;
        });
    }

    /// Removes rows that expired: stale gatherings and unused Telegram link codes.
    fn clean_up(&self) {
        let now = SystemTime::now();
        match self.database.remove_stale_gatherings(now) {
            Ok(0) => {}
            Ok(removed) => log::info(&format!("Removed {removed} stale gathering(s).")),
            Err(error) => log::warn(&format!("Could not remove stale gatherings: {error}")),
        }
        if let Err(error) = self.database.remove_expired_link_codes(now) {
            log::warn(&format!("Could not remove expired link codes: {error}"));
        }
    }
}

/// Brings stored gatherings in line with who is really in voice, after a
/// (re)connect. Users who left while the bot was offline lose their gathering
/// without a reminder. Opted-in users already in a call start one now.
fn reconcile_server(
    database: &Database,
    voice: &VoiceTracker,
    guild_id: u64,
    now: SystemTime,
) -> Result<(), DatabaseError> {
    for (user_id, _) in database.gatherings_in_server(guild_id)? {
        if !matches!(
            voice.position(guild_id, user_id),
            VoicePosition::Normal { .. }
        ) {
            database.save_gathering(user_id, guild_id, None)?;
        }
    }

    for (user_id, position) in voice.members_in_voice(guild_id) {
        if matches!(position, VoicePosition::Normal { .. }) {
            start_gathering_if_opted_in(database, user_id, guild_id, now)?;
        }
    }
    Ok(())
}

/// Starts gatherings for a member who is already in a call when they save
/// settings or turn reminders on. Without this, the bot would only start
/// counting at their next join.
fn start_gatherings_for_member(
    database: &Database,
    voice: &VoiceTracker,
    user_id: u64,
    now: SystemTime,
) -> Result<(), DatabaseError> {
    for guild_id in voice.servers_where_in_normal_channel(user_id) {
        start_gathering_if_opted_in(database, user_id, guild_id, now)?;
    }
    Ok(())
}

/// Starts a gathering at `now` unless one is already open or the user has not opted in.
fn start_gathering_if_opted_in(
    database: &Database,
    user_id: u64,
    guild_id: u64,
    now: SystemTime,
) -> Result<(), DatabaseError> {
    if database.gathering(user_id, guild_id)?.is_some() {
        return Ok(());
    }
    let opted_in = database
        .user_settings(user_id, guild_id)?
        .is_some_and(|settings| settings.enabled);
    if opted_in {
        database.save_gathering(user_id, guild_id, Some(Gathering { started_at: now }))?;
    }
    Ok(())
}

/// Why a DM could not be delivered.
#[derive(Debug)]
enum DeliveryError {
    Discord(twilight_http::Error),
    UnreadableResponse,
    /// A stored Discord ID was 0, which Discord never uses.
    InvalidId,
}

impl fmt::Display for DeliveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Discord(error) => formatter.write_str(&describe_http_error(error)),
            Self::InvalidId => formatter.write_str("a stored Discord ID is invalid"),
            Self::UnreadableResponse => {
                formatter.write_str("Discord sent a response the bot could not read")
            }
        }
    }
}

impl From<twilight_http::Error> for DeliveryError {
    fn from(error: twilight_http::Error) -> Self {
        Self::Discord(error)
    }
}

async fn send_direct_message(
    http: &Client,
    user_id: u64,
    message: &str,
) -> Result<(), DeliveryError> {
    let channel = http
        .create_private_channel(user_id_from(user_id)?)
        .await?
        .model()
        .await
        .map_err(|_| DeliveryError::UnreadableResponse)?;
    http.create_message(channel.id).content(message).await?;
    Ok(())
}

/// Posts in a server channel, allowing mentions of `mention_user_ids` only.
async fn post_in_channel(
    http: &Client,
    channel_id: u64,
    message: &str,
    mention_user_ids: &[u64],
) -> Result<(), DeliveryError> {
    let channel_id: Id<ChannelMarker> =
        Id::new_checked(channel_id).ok_or(DeliveryError::InvalidId)?;
    let allowed_mentions = AllowedMentions {
        users: mention_user_ids
            .iter()
            .filter_map(|&user_id| Id::new_checked(user_id))
            .collect(),
        ..AllowedMentions::default()
    };
    http.create_message(channel_id)
        .content(message)
        .allowed_mentions(Some(&allowed_mentions))
        .await?;
    Ok(())
}

/// Tells a user, once per server, why their server-channel reminder was not posted.
async fn notify_no_bot_channel(http: &Client, guild_id: u64, user_id: u64) {
    let server_name = match Id::new_checked(guild_id) {
        Some(guild_id) => match http.guild(guild_id).await {
            Ok(response) => response.model().await.ok().map(|guild| guild.name),
            Err(_) => None,
        },
        None => None,
    };
    let server = server_name.map_or_else(
        || "one of your servers".to_owned(),
        |name| format!("**{name}**"),
    );
    let message = format!(
        "Your dua reminder in {server} wasn't posted: that server has no bot channel yet. \
         It will start automatically once an admin sets one with `/onelastdua` → Server settings. \
         You won't get this message again for that server."
    );
    if let Err(error) = send_direct_message(http, user_id, &message).await {
        log::warn(&format!(
            "Could not send the no-bot-channel notice: {error}"
        ));
    }
}

fn user_id_from(user_id: u64) -> Result<Id<UserMarker>, DeliveryError> {
    Id::new_checked(user_id).ok_or(DeliveryError::InvalidId)
}

/// Checks whether a channel is hidden from regular members. Returns `false`
/// when unsure (for example, if the bot cannot read the channel), so it never
/// warns without reason.
async fn is_hidden_from_everyone(http: &Client, channel_id: u64, guild_id: u64) -> bool {
    let Some(channel_id) = Id::new_checked(channel_id) else {
        return false;
    };
    let Ok(response) = http.channel(channel_id).await else {
        return false;
    };
    let Ok(channel) = response.model().await else {
        return false;
    };
    channel
        .permission_overwrites
        .is_some_and(|overwrites| denies_view_to_everyone(&overwrites, guild_id))
}

/// The @everyone role has the same ID as the server. A rule denying it
/// View Channel hides the channel from members without another allowing role.
fn denies_view_to_everyone(overwrites: &[PermissionOverwrite], guild_id: u64) -> bool {
    overwrites.iter().any(|overwrite| {
        overwrite.kind == PermissionOverwriteType::Role
            && overwrite.id.get() == guild_id
            && overwrite.deny.contains(Permissions::VIEW_CHANNEL)
    })
}

/// Accepts a bot-channel choice only if Discord itself confirms it is a text or
/// voice channel in the server, instead of trusting the value sent by the client.
fn is_genuine_bot_channel_choice(
    action: &Action,
    component: &MessageComponentInteractionData,
) -> bool {
    let Action::SetBotChannel { channel_id } = *action else {
        return true;
    };
    component
        .resolved
        .as_ref()
        .and_then(|resolved| resolved.channels.get(&Id::new_checked(channel_id)?))
        .is_some_and(|channel| setup::BOT_CHANNEL_TYPES.contains(&channel.kind))
}

/// Where and how to answer one interaction.
struct Reply {
    application_id: Id<ApplicationMarker>,
    interaction_id: Id<InteractionMarker>,
    token: String,
    kind: InteractionResponseType,
}

impl Reply {
    fn to(interaction: &Interaction, kind: InteractionResponseType) -> Self {
        Self {
            application_id: interaction.application_id,
            interaction_id: interaction.id,
            token: interaction.token.clone(),
            kind,
        }
    }

    /// Shows `view` to the user only (ephemeral), then sends the test DM if asked.
    async fn send(self, http: &Client, view: View, user_id: u64, guild_id: u64) {
        if !self
            .respond_with_components(http, &view.content, view.components)
            .await
        {
            return;
        }
        if view.send_test_dm {
            let outcome = match send_direct_message(http, user_id, TEST_DM).await {
                Ok(()) => "📬 I sent you a test DM, so you're all set.",
                Err(error) => {
                    log::warn(&format!("Could not send the test DM: {error}"));
                    DMS_CLOSED_HELP
                }
            };
            self.update(http, &format!("{}\n\n{outcome}", view.content))
                .await;
        }
        if let Some(channel_id) = view.test_bot_channel {
            let mut outcome = match post_in_channel(http, channel_id, BOT_CHANNEL_TEST, &[]).await {
                Ok(()) => "📬 I posted a test message there, so it works.".to_owned(),
                Err(error) => {
                    log::warn(&format!("Could not post in the new bot channel: {error}"));
                    format!(
                        "⚠️ I can't post in <#{channel_id}> yet. Give my role **View Channel** and \
                         **Send Messages** in that channel (Edit Channel → Permissions)."
                    )
                }
            };
            if is_hidden_from_everyone(http, channel_id, guild_id).await {
                outcome.push_str(HIDDEN_CHANNEL_WARNING);
            }
            self.update(http, &format!("{}\n\n{outcome}", view.content))
                .await;
        }
    }

    /// Answers with a text only the user can see. Returns `false` if that failed.
    async fn respond(&self, http: &Client, content: &str) -> bool {
        self.respond_with_components(http, content, Vec::new())
            .await
    }

    async fn respond_with_components(
        &self,
        http: &Client,
        content: &str,
        components: Vec<Component>,
    ) -> bool {
        self.send_response(
            http,
            InteractionResponseData {
                content: Some(content.to_owned()),
                components: Some(components),
                flags: Some(MessageFlags::EPHEMERAL),
                allowed_mentions: Some(AllowedMentions::default()),
                ..InteractionResponseData::default()
            },
        )
        .await
    }

    /// Answers with a message everyone in the channel sees, pinging only `mention_user_ids`.
    async fn respond_publicly(&self, http: &Client, content: &str, mention_user_ids: &[u64]) {
        let allowed_mentions = AllowedMentions {
            users: mention_user_ids
                .iter()
                .filter_map(|&user_id| Id::new_checked(user_id))
                .collect(),
            ..AllowedMentions::default()
        };
        self.send_response(
            http,
            InteractionResponseData {
                content: Some(content.to_owned()),
                allowed_mentions: Some(allowed_mentions),
                ..InteractionResponseData::default()
            },
        )
        .await;
    }

    async fn send_response(&self, http: &Client, data: InteractionResponseData) -> bool {
        let response = InteractionResponse {
            kind: self.kind,
            data: Some(data),
        };
        let result = http
            .interaction(self.application_id)
            .create_response(self.interaction_id, &self.token, &response)
            .await;
        if let Err(error) = &result {
            log::warn(&format!(
                "Could not answer an interaction: {}",
                describe_http_error(error)
            ));
        }
        result.is_ok()
    }

    /// Replaces the text of the answer already sent.
    async fn update(&self, http: &Client, content: &str) {
        if let Err(error) = http
            .interaction(self.application_id)
            .update_response(&self.token)
            .content(Some(content))
            .await
        {
            log::warn(&format!(
                "Could not update an interaction answer: {}",
                describe_http_error(&error)
            ));
        }
    }
}

const TELEGRAM_LINKED: &str = "✅ Linked! Your dua reminders will arrive here.";

const BOT_NOT_IN_SERVER: &str = "OneLastDua isn't fully added to this server. If the bot just started, \
    try again in a moment. Otherwise, ask an admin to add it again with the Add to Discord link, \
    so the bot itself joins the server.";

const TELEGRAM_LINK_EXPIRED: &str = "This link has expired or was already used. \
    In Discord, run /onelastdua and press Open in Telegram again.";

const TELEGRAM_HOW_TO_LINK: &str = "To get dua reminders here, run /onelastdua in Discord, \
    choose Telegram, and press Open in Telegram.";

const TEST_DM: &str = "✅ OneLastDua will send your duas here.";

const HIDDEN_CHANNEL_WARNING: &str = "\n\n⚠️ This channel is hidden from @everyone. \
    Members who can't see it won't receive their reminders here.";

const BOT_CHANNEL_TEST: &str = "✅ OneLastDua will post dua reminders in this channel.";

const DMS_CLOSED_HELP: &str = "⚠️ I couldn't DM you, so your DMs from this server are probably closed. \
    Allow direct messages from members of this server in your Discord privacy settings for this server, \
    or choose another destination with **Change settings**.";

/// Describes an HTTP error without response bodies, which could contain user data.
fn describe_http_error(error: &twilight_http::Error) -> String {
    match error.kind() {
        ErrorType::Response {
            error: ApiError::General(api_error),
            ..
        } if api_error.code == CANNOT_MESSAGE_USER => "the user's DMs are closed".to_owned(),
        ErrorType::Response {
            error: ApiError::General(api_error),
            status,
            ..
        } => format!(
            "Discord refused the request (error {}, HTTP {status})",
            api_error.code
        ),
        ErrorType::Response { status, .. } => {
            format!("Discord refused the request (HTTP {status})")
        }
        ErrorType::Unauthorized => "Discord rejected the bot token".to_owned(),
        _ => "could not reach Discord".to_owned(),
    }
}

/// Describes a gateway error without the raw event, which could contain user data.
fn describe_receive_error(error: &ReceiveMessageError) -> &'static str {
    match error.kind() {
        ReceiveMessageErrorType::Deserializing { .. } => {
            "Received a Discord event this version cannot read; it was skipped."
        }
        _ => "Connection problem with Discord; reconnecting automatically.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: u64 = 1;
    const OTHER_SERVER: u64 = 2;
    const IN_CALL: u64 = 10;
    const LEFT_WHILE_OFFLINE: u64 = 11;
    const IN_AFK: u64 = 12;
    const NOT_OPTED_IN: u64 = 13;
    const CHANNEL: u64 = 100;
    const AFK_CHANNEL: u64 = 199;

    fn time(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn opted_in_settings() -> crate::settings::UserSettings {
        crate::settings::UserSettings {
            enabled: true,
            destination: Destination::DirectMessage,
            reminder: reminder::ReminderSettings {
                min_duration: Duration::ZERO,
                send_on_move: false,
                send_on_afk: true,
            },
        }
    }

    fn overwrite(id: u64, deny: Permissions) -> PermissionOverwrite {
        PermissionOverwrite {
            allow: Permissions::empty(),
            deny,
            id: Id::new(id),
            kind: PermissionOverwriteType::Role,
        }
    }

    #[test]
    fn a_channel_denying_view_to_everyone_is_hidden() {
        assert!(denies_view_to_everyone(
            &[overwrite(SERVER, Permissions::VIEW_CHANNEL)],
            SERVER
        ));
    }

    #[test]
    fn other_rules_do_not_hide_a_channel() {
        let other_role = 999;
        assert!(!denies_view_to_everyone(&[], SERVER));
        assert!(!denies_view_to_everyone(
            &[overwrite(SERVER, Permissions::SEND_MESSAGES)],
            SERVER
        ));
        assert!(!denies_view_to_everyone(
            &[overwrite(other_role, Permissions::VIEW_CHANNEL)],
            SERVER
        ));
    }

    #[test]
    fn reconnecting_brings_gatherings_in_line_with_who_is_in_voice() {
        let database = Database::open_in_memory().unwrap();
        let original = Gathering {
            started_at: time(1_000),
        };
        let now = time(5_000);
        for user in [IN_CALL, LEFT_WHILE_OFFLINE, IN_AFK] {
            database
                .save_gathering(user, SERVER, Some(original))
                .unwrap();
        }
        database
            .save_user_settings(
                NOT_OPTED_IN,
                crate::settings::SettingsScope::AllServers,
                &crate::settings::UserSettings {
                    enabled: false,
                    ..opted_in_settings()
                },
            )
            .unwrap();
        let mut voice = VoiceTracker::default();
        voice.load_server(
            SERVER,
            Some(AFK_CHANNEL),
            [
                (IN_CALL, CHANNEL),
                (IN_AFK, AFK_CHANNEL),
                (NOT_OPTED_IN, CHANNEL),
            ],
        );

        reconcile_server(&database, &voice, SERVER, now).unwrap();

        assert_eq!(database.gathering(IN_CALL, SERVER).unwrap(), Some(original));
        assert_eq!(
            database.gathering(LEFT_WHILE_OFFLINE, SERVER).unwrap(),
            None
        );
        assert_eq!(database.gathering(IN_AFK, SERVER).unwrap(), None);
        assert_eq!(database.gathering(NOT_OPTED_IN, SERVER).unwrap(), None);
    }

    #[test]
    fn turning_on_while_in_a_call_starts_the_gathering_immediately() {
        let database = Database::open_in_memory().unwrap();
        let now = time(5_000);
        let mut voice = VoiceTracker::default();
        voice.load_server(SERVER, Some(AFK_CHANNEL), [(IN_CALL, CHANNEL)]);
        voice.load_server(OTHER_SERVER, Some(AFK_CHANNEL), [(IN_CALL, AFK_CHANNEL)]);

        start_gatherings_for_member(&database, &voice, IN_CALL, now).unwrap();
        assert_eq!(database.gathering(IN_CALL, SERVER).unwrap(), None);

        database
            .save_user_settings(
                IN_CALL,
                crate::settings::SettingsScope::AllServers,
                &opted_in_settings(),
            )
            .unwrap();
        start_gatherings_for_member(&database, &voice, IN_CALL, now).unwrap();

        assert_eq!(
            database.gathering(IN_CALL, SERVER).unwrap(),
            Some(Gathering { started_at: now })
        );
        assert_eq!(database.gathering(IN_CALL, OTHER_SERVER).unwrap(), None);
    }

    #[test]
    fn an_existing_gathering_keeps_its_original_start() {
        let database = Database::open_in_memory().unwrap();
        let original = Gathering {
            started_at: time(1_000),
        };
        database
            .save_user_settings(
                IN_CALL,
                crate::settings::SettingsScope::AllServers,
                &opted_in_settings(),
            )
            .unwrap();
        database
            .save_gathering(IN_CALL, SERVER, Some(original))
            .unwrap();
        let mut voice = VoiceTracker::default();
        voice.load_server(SERVER, None, [(IN_CALL, CHANNEL)]);

        start_gatherings_for_member(&database, &voice, IN_CALL, time(5_000)).unwrap();

        assert_eq!(database.gathering(IN_CALL, SERVER).unwrap(), Some(original));
    }

    #[test]
    fn opted_in_members_already_in_a_call_start_a_gathering_now() {
        let database = Database::open_in_memory().unwrap();
        let now = time(5_000);
        database
            .save_user_settings(
                IN_CALL,
                crate::settings::SettingsScope::AllServers,
                &opted_in_settings(),
            )
            .unwrap();
        let mut voice = VoiceTracker::default();
        voice.load_server(SERVER, None, [(IN_CALL, CHANNEL)]);

        reconcile_server(&database, &voice, SERVER, now).unwrap();

        assert_eq!(
            database.gathering(IN_CALL, SERVER).unwrap(),
            Some(Gathering { started_at: now })
        );
    }
}
