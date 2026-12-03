//! `/onelastdua`: guided setup and settings.
//!
//! Stateless by design: each button's ID carries the choices made so far, so
//! nothing is kept in memory between clicks and a restart mid-setup is harmless.
//! Button IDs come from the user's Discord client, so they are parsed strictly.
//! Who is clicking, in which server, and whether they are an admin always comes
//! from Discord itself, never from a button ID.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use twilight_model::application::command::{Command, CommandType};
use twilight_model::application::interaction::InteractionContextType;
use twilight_model::channel::ChannelType;
use twilight_model::channel::message::component::{
    ActionRow, Button, ButtonStyle, Component, SelectMenu, SelectMenuOption, SelectMenuType,
};
use twilight_model::id::Id;
use twilight_model::oauth::ApplicationIntegrationType;

use crate::database::{Database, DatabaseError};
use crate::reminder::ReminderSettings;
use crate::settings::{Destination, SettingsScope, UserSettings};
use crate::telegram;

/// The slash command's name.
pub const COMMAND_NAME: &str = "onelastdua";

/// Minimum gathering times offered, in minutes. All are within 24 hours.
const MINIMUM_CHOICES_MINUTES: [u64; 11] = [0, 5, 10, 15, 30, 60, 120, 180, 360, 720, 1440];

const ID_CHANGE: &str = "change";
const ID_TOGGLE: &str = "toggle";
const ID_DELETE: &str = "delete";
const ID_DELETE_CONFIRM: &str = "delete:yes";
const ID_BACK: &str = "back";
const ID_SERVER: &str = "server";
const ID_SERVER_CHANNEL: &str = "server:channel";
const ID_SERVER_REMOVE: &str = "server:remove";
/// Channel types allowed as the bot channel: text channels, and voice channels
/// (reminders go to the voice channel's built-in chat).
pub const BOT_CHANNEL_TYPES: [ChannelType; 2] = [ChannelType::GuildText, ChannelType::GuildVoice];
const SETUP_PREFIX: &str = "setup";
const UNSET: &str = "-";

/// The `/onelastdua` command, usable in servers only.
// `dm_permission` is deprecated in favor of `contexts`, but the struct still requires it.
#[allow(deprecated)]
pub fn command() -> Command {
    Command {
        application_id: None,
        contexts: Some(vec![InteractionContextType::Guild]),
        default_member_permissions: None,
        description: "Set up your dua reminders".to_owned(),
        description_localizations: None,
        dm_permission: None,
        guild_id: None,
        id: None,
        integration_types: Some(vec![ApplicationIntegrationType::GuildInstall]),
        kind: CommandType::ChatInput,
        name: COMMAND_NAME.to_owned(),
        name_localizations: None,
        nsfw: None,
        options: Vec::new(),
        version: Id::new(1),
    }
}

/// Who is using the command and where, as reported by Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caller {
    pub user_id: u64,
    pub guild_id: u64,
    /// Has the Manage Server or Administrator permission.
    pub is_admin: bool,
}

/// What the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Ran `/onelastdua` or pressed Back.
    Open,
    /// Pressed "Change settings".
    StartSetup,
    /// Made a choice in the guided setup.
    Setup(Draft),
    ToggleEnabled,
    AskDelete,
    ConfirmDelete,
    ServerSettings,
    SetBotChannel {
        channel_id: u64,
    },
    RemoveBotChannel,
}

/// Setup choices made so far. Steps are filled in order; `None` means not chosen yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Draft {
    all_servers: Option<bool>,
    destination: Option<Destination>,
    minimum_minutes: Option<u64>,
    send_on_move: Option<bool>,
    send_on_afk: Option<bool>,
}

impl Draft {
    fn encode(&self) -> String {
        let scope = self
            .all_servers
            .map_or(UNSET, |all| if all { "all" } else { "here" });
        let destination = self
            .destination
            .map_or(UNSET, |destination| match destination {
                Destination::DirectMessage => "dm",
                Destination::ServerChannel => "channel",
                Destination::Telegram => "telegram",
            });
        let minimum = self
            .minimum_minutes
            .map_or_else(|| UNSET.to_owned(), |minutes| minutes.to_string());
        format!(
            "{SETUP_PREFIX}:{scope}:{destination}:{minimum}:{}:{}",
            encode_yes_no(self.send_on_move),
            encode_yes_no(self.send_on_afk)
        )
    }

    fn decode(custom_id: &str) -> Option<Self> {
        let mut parts = custom_id.split(':');
        if parts.next()? != SETUP_PREFIX {
            return None;
        }
        let draft = Self {
            all_servers: decode_field(parts.next()?, |text| match text {
                "all" => Some(true),
                "here" => Some(false),
                _ => None,
            })?,
            destination: decode_field(parts.next()?, |text| match text {
                "dm" => Some(Destination::DirectMessage),
                "channel" => Some(Destination::ServerChannel),
                "telegram" => Some(Destination::Telegram),
                _ => None,
            })?,
            minimum_minutes: decode_field(parts.next()?, parse_minimum)?,
            send_on_move: decode_field(parts.next()?, decode_yes_no)?,
            send_on_afk: decode_field(parts.next()?, decode_yes_no)?,
        };
        let complete = parts.next().is_none() && draft.steps_filled_in_order();
        complete.then_some(draft)
    }

    /// True if no step is filled while an earlier one is still empty.
    fn steps_filled_in_order(&self) -> bool {
        let filled = [
            self.all_servers.is_some(),
            self.destination.is_some(),
            self.minimum_minutes.is_some(),
            self.send_on_move.is_some(),
            self.send_on_afk.is_some(),
        ];
        filled.windows(2).all(|pair| pair[0] || !pair[1])
    }
}

fn encode_yes_no(value: Option<bool>) -> &'static str {
    value.map_or(UNSET, |yes| if yes { "y" } else { "n" })
}

fn decode_yes_no(text: &str) -> Option<bool> {
    match text {
        "y" => Some(true),
        "n" => Some(false),
        _ => None,
    }
}

/// `Some(None)` for an unset field, `Some(Some(value))` for a valid one, `None` if invalid.
fn decode_field<T>(text: &str, parse: impl Fn(&str) -> Option<T>) -> Option<Option<T>> {
    if text == UNSET {
        Some(None)
    } else {
        parse(text).map(Some)
    }
}

fn parse_minimum(text: &str) -> Option<u64> {
    text.parse()
        .ok()
        .filter(|minutes| MINIMUM_CHOICES_MINUTES.contains(minutes))
}

/// Turns a button or menu interaction into an action. Returns `None` for
/// anything unexpected, such as an outdated or tampered button.
pub fn parse_component(custom_id: &str, values: &[String]) -> Option<Action> {
    match custom_id {
        ID_CHANGE => Some(Action::StartSetup),
        ID_TOGGLE => Some(Action::ToggleEnabled),
        ID_DELETE => Some(Action::AskDelete),
        ID_DELETE_CONFIRM => Some(Action::ConfirmDelete),
        ID_BACK => Some(Action::Open),
        ID_SERVER => Some(Action::ServerSettings),
        ID_SERVER_REMOVE => Some(Action::RemoveBotChannel),
        ID_SERVER_CHANNEL => {
            let channel_id = values.first()?.parse().ok()?;
            Some(Action::SetBotChannel { channel_id })
        }
        _ => {
            let mut draft = Draft::decode(custom_id)?;
            // The minimum-time menu sends its choice as a value, not in the ID.
            if let Some(value) = values.first() {
                if draft.all_servers.is_none()
                    || draft.destination.is_none()
                    || draft.minimum_minutes.is_some()
                {
                    return None;
                }
                draft.minimum_minutes = Some(parse_minimum(value)?);
            }
            Some(Action::Setup(draft))
        }
    }
}

/// What to show the user in reply.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub content: String,
    pub components: Vec<Component>,
    /// Send a test DM after replying, to check that DMs reach the user.
    pub send_test_dm: bool,
    /// Post a test message in this channel after replying, to check the bot can post there.
    pub test_bot_channel: Option<u64>,
}

impl View {
    fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            components: Vec::new(),
            send_test_dm: false,
            test_bot_channel: None,
        }
    }

    fn with_components(content: impl Into<String>, components: Vec<Component>) -> Self {
        Self {
            content: content.into(),
            components,
            send_test_dm: false,
            test_bot_channel: None,
        }
    }
}

/// Runs an action and returns what to show. `None` means the button was not understood.
/// `telegram_bot` is the Telegram bot's username once Telegram is connected, or
/// `None` if Telegram is not configured or not reachable yet.
pub fn handle(
    action: Option<Action>,
    caller: &Caller,
    telegram_bot: Option<&str>,
    database: &mut Database,
) -> Result<View, DatabaseError> {
    let Some(action) = action else {
        return Ok(View::text(
            "This menu is out of date. Run `/onelastdua` again.",
        ));
    };

    match action {
        Action::Open => settings_view(caller, telegram_bot, database, None),
        Action::StartSetup => Ok(scope_question(false)),
        Action::Setup(draft) => continue_setup(draft, caller, telegram_bot, database),
        Action::ToggleEnabled => toggle_enabled(caller, telegram_bot, database),
        Action::AskDelete => Ok(delete_question()),
        Action::ConfirmDelete => {
            database.forget_user(caller.user_id)?;
            Ok(View::text(
                "🗑️ All your OneLastDua data has been deleted, in every server.",
            ))
        }
        Action::ServerSettings => server_view(caller, database, None),
        Action::SetBotChannel { channel_id } => {
            if !caller.is_admin {
                return Ok(admin_only());
            }
            database.set_bot_channel(caller.guild_id, Some(channel_id))?;
            let mut view = server_view(caller, database, Some("✅ Bot channel saved."))?;
            view.test_bot_channel = Some(channel_id);
            Ok(view)
        }
        Action::RemoveBotChannel => {
            if !caller.is_admin {
                return Ok(admin_only());
            }
            database.set_bot_channel(caller.guild_id, None)?;
            server_view(caller, database, Some("✅ Bot channel removed."))
        }
    }
}

fn settings_view(
    caller: &Caller,
    telegram_bot: Option<&str>,
    database: &Database,
    notice: Option<&str>,
) -> Result<View, DatabaseError> {
    let Some((scope, settings)) = database.applicable_settings(caller.user_id, caller.guild_id)?
    else {
        return Ok(scope_question(true));
    };

    let mut content = String::new();
    if let Some(notice) = notice {
        let _ = writeln!(content, "{notice}\n");
    }
    content.push_str(&describe_settings(scope, &settings));

    let mut rows = Vec::new();
    match settings.destination {
        Destination::ServerChannel if database.bot_channel(caller.guild_id)?.is_none() => {
            content.push_str(
                "\n\n⚠️ An admin hasn't set a bot channel in this server yet. \
                 Your reminders here will start automatically once they do.",
            );
        }
        Destination::Telegram => {
            if let Some(link_row) =
                telegram_link_prompt(caller, telegram_bot, database, &mut content)?
            {
                rows.push(link_row);
            }
        }
        Destination::DirectMessage | Destination::ServerChannel => {}
    }

    let toggle_label = if settings.enabled {
        "Turn off"
    } else {
        "Turn on"
    };
    let mut buttons = vec![
        button(ID_CHANGE, "Change settings", ButtonStyle::Primary),
        button(ID_TOGGLE, toggle_label, ButtonStyle::Secondary),
        button(ID_DELETE, "Delete my data", ButtonStyle::Danger),
    ];
    if caller.is_admin {
        buttons.push(button(ID_SERVER, "Server settings", ButtonStyle::Secondary));
    }
    rows.push(row(buttons));
    Ok(View::with_components(content, rows))
}

/// Explains the Telegram link status. If the user still needs to link, adds the
/// steps to `content` and returns a row with a fresh "Open in Telegram" link.
fn telegram_link_prompt(
    caller: &Caller,
    telegram_bot: Option<&str>,
    database: &Database,
    content: &mut String,
) -> Result<Option<Component>, DatabaseError> {
    let Some(username) = telegram_bot else {
        content.push_str(
            "\n\n⚠️ Telegram isn't available on this bot right now, so your reminders are paused. \
             Choose another destination with **Change settings**.",
        );
        return Ok(None);
    };
    if database.telegram_chat(caller.user_id)?.is_some() {
        content.push_str("\n📲 Telegram is linked.");
        return Ok(None);
    }
    let Ok(code) = telegram::new_link_code() else {
        content.push_str("\n\n⚠️ I couldn't create a Telegram link. Please try again.");
        return Ok(None);
    };
    database.save_telegram_link_code(caller.user_id, &code, SystemTime::now())?;
    let _ = write!(
        content,
        "\n\n📲 **Link your Telegram:** press **Open in Telegram**, then **Start**. \
         The button works for {} minutes.",
        telegram::LINK_CODE_LIFETIME.as_secs() / 60
    );
    Ok(Some(row(vec![link_button(
        "Open in Telegram",
        &telegram::link_url(username, &code),
    )])))
}

fn describe_settings(scope: SettingsScope, settings: &UserSettings) -> String {
    let applies_to = match scope {
        SettingsScope::AllServers => "all your servers",
        SettingsScope::Server { .. } => "this server only",
    };
    let status = if settings.enabled {
        "✅ On"
    } else {
        "⏸️ Off"
    };
    let destination = match settings.destination {
        Destination::DirectMessage => "Direct message",
        Destination::ServerChannel => "Server bot channel",
        Destination::Telegram => "Telegram",
    };
    let reminder = &settings.reminder;

    format!(
        "**Your OneLastDua settings** (apply to {applies_to})\n\
         Status: {status}\n\
         Send to: {destination}\n\
         Minimum time in a call: {}\n\
         Moved to another channel: {}\n\
         Moved to the AFK channel: {}",
        describe_minimum(reminder.min_duration.as_secs() / 60),
        describe_send(reminder.send_on_move),
        describe_send(reminder.send_on_afk),
    )
}

fn describe_minimum(minutes: u64) -> String {
    match minutes {
        0 => "Always (no minimum)".to_owned(),
        60 => "1 hour".to_owned(),
        minutes if minutes % 60 == 0 => format!("{} hours", minutes / 60),
        minutes => format!("{minutes} minutes"),
    }
}

fn describe_send(send: bool) -> &'static str {
    if send { "Send" } else { "Don't send" }
}

fn scope_question(first_time: bool) -> View {
    let intro = if first_time {
        "**Welcome to OneLastDua** 🤲\n\
         I'll remind you to read the dua of Kaffarat al-Majlis when you leave a voice channel.\n\n"
    } else {
        ""
    };
    let all = Draft {
        all_servers: Some(true),
        ..Draft::default()
    };
    let here = Draft {
        all_servers: Some(false),
        ..Draft::default()
    };
    View::with_components(
        format!("{intro}**Step 1 of 5:** Apply these settings to:"),
        vec![row(vec![
            button(&all.encode(), "All my servers", ButtonStyle::Primary),
            button(&here.encode(), "Only this server", ButtonStyle::Secondary),
        ])],
    )
}

fn continue_setup(
    draft: Draft,
    caller: &Caller,
    telegram_bot: Option<&str>,
    database: &mut Database,
) -> Result<View, DatabaseError> {
    let (Some(all_servers), Some(destination)) = (draft.all_servers, draft.destination) else {
        return Ok(if draft.all_servers.is_some() {
            destination_question(draft, telegram_bot.is_some())
        } else {
            scope_question(false)
        });
    };
    let Some(minimum_minutes) = draft.minimum_minutes else {
        return Ok(minimum_question(draft));
    };
    let Some(send_on_move) = draft.send_on_move else {
        return Ok(yes_no_question(
            "**Step 4 of 5:** When you move to another voice channel, send the dua?",
            draft,
            |draft, yes| draft.send_on_move = Some(yes),
        ));
    };
    let Some(send_on_afk) = draft.send_on_afk else {
        return Ok(yes_no_question(
            "**Step 5 of 5:** When you're moved to the AFK channel, send the dua?",
            draft,
            |draft, yes| draft.send_on_afk = Some(yes),
        ));
    };

    let scope = if all_servers {
        SettingsScope::AllServers
    } else {
        SettingsScope::Server {
            guild_id: caller.guild_id,
        }
    };
    let settings = UserSettings {
        enabled: true,
        destination,
        reminder: ReminderSettings {
            min_duration: Duration::from_secs(minimum_minutes * 60),
            send_on_move,
            send_on_afk,
        },
    };
    database.save_user_settings(caller.user_id, scope, &settings)?;

    let mut view = settings_view(
        caller,
        telegram_bot,
        database,
        Some("✅ Saved! Your reminders are on."),
    )?;
    view.send_test_dm = destination == Destination::DirectMessage;
    Ok(view)
}

fn destination_question(draft: Draft, telegram_available: bool) -> View {
    let choice = |destination| {
        Draft {
            destination: Some(destination),
            ..draft
        }
        .encode()
    };
    let mut buttons = vec![
        button(
            &choice(Destination::DirectMessage),
            "Direct message",
            ButtonStyle::Primary,
        ),
        button(
            &choice(Destination::ServerChannel),
            "Server channel",
            ButtonStyle::Secondary,
        ),
    ];
    // Hidden when this bot has no working Telegram connection, for example a
    // self-hosted bot whose owner did not set up Telegram.
    if telegram_available {
        buttons.push(button(
            &choice(Destination::Telegram),
            "Telegram",
            ButtonStyle::Secondary,
        ));
    }

    View::with_components(
        "**Step 2 of 5:** Where should I send your dua?",
        vec![row(buttons)],
    )
}

fn minimum_question(draft: Draft) -> View {
    let options = MINIMUM_CHOICES_MINUTES
        .iter()
        .map(|&minutes| SelectMenuOption {
            default: false,
            description: None,
            emoji: None,
            label: describe_minimum(minutes),
            value: minutes.to_string(),
        })
        .collect();

    let menu = Component::SelectMenu(SelectMenu {
        channel_types: None,
        custom_id: draft.encode(),
        default_values: None,
        disabled: false,
        id: None,
        kind: SelectMenuType::Text,
        max_values: Some(1),
        min_values: Some(1),
        options: Some(options),
        placeholder: Some("Choose a minimum time".to_owned()),
        required: None,
    });

    View::with_components(
        "**Step 3 of 5:** How long must you be in a call before you get the dua?",
        vec![row(vec![menu])],
    )
}

fn yes_no_question(question: &str, draft: Draft, set: impl Fn(&mut Draft, bool)) -> View {
    let choice = |yes| {
        let mut next = draft;
        set(&mut next, yes);
        next.encode()
    };
    View::with_components(
        question,
        vec![row(vec![
            button(&choice(true), "Yes", ButtonStyle::Primary),
            button(&choice(false), "No", ButtonStyle::Secondary),
        ])],
    )
}

fn toggle_enabled(
    caller: &Caller,
    telegram_bot: Option<&str>,
    database: &mut Database,
) -> Result<View, DatabaseError> {
    let Some((scope, mut settings)) =
        database.applicable_settings(caller.user_id, caller.guild_id)?
    else {
        return Ok(scope_question(true));
    };

    settings.enabled = !settings.enabled;
    database.save_user_settings(caller.user_id, scope, &settings)?;
    // Stop tracking right away: nothing about a user is kept while reminders are off.
    if !settings.enabled {
        database.forget_gatherings_of_user(caller.user_id)?;
    }

    let notice = if settings.enabled {
        "✅ Reminders turned on."
    } else {
        "⏸️ Reminders turned off."
    };
    settings_view(caller, telegram_bot, database, Some(notice))
}

fn delete_question() -> View {
    View::with_components(
        "Delete **all** your OneLastDua data, in every server? This can't be undone.",
        vec![row(vec![
            button(
                ID_DELETE_CONFIRM,
                "Yes, delete everything",
                ButtonStyle::Danger,
            ),
            button(ID_BACK, "Cancel", ButtonStyle::Secondary),
        ])],
    )
}

fn server_view(
    caller: &Caller,
    database: &Database,
    notice: Option<&str>,
) -> Result<View, DatabaseError> {
    if !caller.is_admin {
        return Ok(admin_only());
    }
    let bot_channel = database.bot_channel(caller.guild_id)?;

    let mut content = String::new();
    if let Some(notice) = notice {
        let _ = writeln!(content, "{notice}\n");
    }
    content.push_str("**Server settings**\n");
    match bot_channel {
        Some(channel_id) => {
            let _ = write!(content, "Bot channel: <#{channel_id}>");
        }
        None => content.push_str(
            "Bot channel: not set. Members who choose \"Server channel\" get no reminders here until you set one.",
        ),
    }

    let channel_menu = Component::SelectMenu(SelectMenu {
        channel_types: Some(BOT_CHANNEL_TYPES.to_vec()),
        custom_id: ID_SERVER_CHANNEL.to_owned(),
        default_values: None,
        disabled: false,
        id: None,
        kind: SelectMenuType::Channel,
        max_values: Some(1),
        min_values: Some(1),
        options: None,
        placeholder: Some("Choose the bot channel".to_owned()),
        required: None,
    });
    let mut remove = button(ID_SERVER_REMOVE, "Remove bot channel", ButtonStyle::Danger);
    if let Component::Button(button) = &mut remove {
        button.disabled = bot_channel.is_none();
    }

    Ok(View::with_components(
        content,
        vec![
            row(vec![channel_menu]),
            row(vec![
                remove,
                button(ID_BACK, "Back", ButtonStyle::Secondary),
            ]),
        ],
    ))
}

fn admin_only() -> View {
    View::text("Only server admins (Manage Server permission) can change server settings.")
}

fn button(custom_id: &str, label: &str, style: ButtonStyle) -> Component {
    Component::Button(Button {
        custom_id: Some(custom_id.to_owned()),
        disabled: false,
        emoji: None,
        id: None,
        label: Some(label.to_owned()),
        sku_id: None,
        style,
        url: None,
    })
}

/// A button that opens a web link instead of sending an interaction.
fn link_button(label: &str, url: &str) -> Component {
    Component::Button(Button {
        custom_id: None,
        disabled: false,
        emoji: None,
        id: None,
        label: Some(label.to_owned()),
        sku_id: None,
        style: ButtonStyle::Link,
        url: Some(url.to_owned()),
    })
}

fn row(components: Vec<Component>) -> Component {
    Component::ActionRow(ActionRow {
        components,
        id: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: u64 = 10;
    const SERVER: u64 = 1;
    const OTHER_SERVER: u64 = 2;
    const CHANNEL: u64 = 100;

    fn member() -> Caller {
        Caller {
            user_id: USER,
            guild_id: SERVER,
            is_admin: false,
        }
    }

    fn admin() -> Caller {
        Caller {
            is_admin: true,
            ..member()
        }
    }

    /// Every custom ID in a view, in order.
    fn custom_ids(view: &View) -> Vec<String> {
        let mut ids = Vec::new();
        for component in &view.components {
            if let Component::ActionRow(row) = component {
                for inner in &row.components {
                    match inner {
                        Component::Button(button) => ids.extend(button.custom_id.clone()),
                        Component::SelectMenu(menu) => ids.push(menu.custom_id.clone()),
                        _ => {}
                    }
                }
            }
        }
        ids
    }

    /// Presses the button with `label` in `view`.
    fn press(view: &View, label: &str) -> Option<Action> {
        for component in &view.components {
            if let Component::ActionRow(row) = component {
                for inner in &row.components {
                    if let Component::Button(button) = inner
                        && button.label.as_deref() == Some(label)
                    {
                        return parse_component(button.custom_id.as_deref()?, &[]);
                    }
                }
            }
        }
        None
    }

    /// Picks `value` in the first select menu of `view`.
    fn pick(view: &View, value: &str) -> Option<Action> {
        let menu_id = custom_ids(view).into_iter().next()?;
        parse_component(&menu_id, &[value.to_owned()])
    }

    const TELEGRAM_BOT: &str = "TestBot";

    fn step(action: Option<Action>, caller: &Caller, database: &mut Database) -> View {
        handle(action, caller, None, database).unwrap()
    }

    fn step_with_telegram(
        action: Option<Action>,
        caller: &Caller,
        database: &mut Database,
    ) -> View {
        handle(action, caller, Some(TELEGRAM_BOT), database).unwrap()
    }

    /// The URL of the first link button in a view.
    fn link_url(view: &View) -> Option<String> {
        view.components
            .iter()
            .find_map(|component| match component {
                Component::ActionRow(row) => row.components.iter().find_map(|inner| match inner {
                    Component::Button(button) if button.style == ButtonStyle::Link => {
                        button.url.clone()
                    }
                    _ => None,
                }),
                _ => None,
            })
    }

    #[test]
    fn every_button_id_fits_discords_limit() {
        let longest = Draft {
            all_servers: Some(false),
            destination: Some(Destination::DirectMessage),
            minimum_minutes: Some(1440),
            send_on_move: Some(true),
            send_on_afk: Some(true),
        };
        assert!(longest.encode().len() <= 100);
    }

    #[test]
    fn drafts_survive_encoding() {
        let draft = Draft {
            all_servers: Some(true),
            destination: Some(Destination::ServerChannel),
            minimum_minutes: Some(30),
            send_on_move: Some(false),
            send_on_afk: None,
        };
        assert_eq!(Draft::decode(&draft.encode()), Some(draft));
    }

    #[test]
    fn tampered_or_unknown_ids_are_rejected() {
        for id in [
            "",
            "unknown",
            "setup",
            "setup:all:dm:30:y",
            "setup:all:dm:30:y:y:extra",
            "setup:all:email:-:-:-",
            "setup:all:dm:7:-:-",
            "setup:-:dm:-:-:-",
            "setup:all:-:30:-:-",
        ] {
            assert_eq!(parse_component(id, &[]), None, "{id}");
        }
    }

    #[test]
    fn the_minimum_menu_only_accepts_offered_values() {
        let id = Draft {
            all_servers: Some(true),
            destination: Some(Destination::DirectMessage),
            ..Draft::default()
        }
        .encode();

        assert!(parse_component(&id, &["30".to_owned()]).is_some());
        assert_eq!(parse_component(&id, &["7".to_owned()]), None);
        assert_eq!(parse_component(&id, &["999999".to_owned()]), None);
    }

    #[test]
    fn first_time_users_see_the_welcome_and_step_one() {
        let mut database = Database::open_in_memory().unwrap();

        let view = step(Some(Action::Open), &member(), &mut database);

        assert!(view.content.contains("Welcome"));
        assert!(view.content.contains("Step 1 of 5"));
    }

    #[test]
    fn the_full_setup_saves_the_chosen_settings() {
        let mut database = Database::open_in_memory().unwrap();
        let caller = member();

        let view = step(Some(Action::Open), &caller, &mut database);
        let view = step(press(&view, "Only this server"), &caller, &mut database);
        let view = step(press(&view, "Direct message"), &caller, &mut database);
        let view = step(pick(&view, "30"), &caller, &mut database);
        let view = step(press(&view, "No"), &caller, &mut database);
        let view = step(press(&view, "Yes"), &caller, &mut database);

        assert!(view.content.contains("Saved"));
        assert!(view.send_test_dm);
        assert_eq!(
            database.applicable_settings(USER, SERVER).unwrap(),
            Some((
                SettingsScope::Server { guild_id: SERVER },
                UserSettings {
                    enabled: true,
                    destination: Destination::DirectMessage,
                    reminder: ReminderSettings {
                        min_duration: Duration::from_secs(30 * 60),
                        send_on_move: false,
                        send_on_afk: true,
                    },
                },
            ))
        );
        assert_eq!(database.user_settings(USER, OTHER_SERVER).unwrap(), None);
    }

    #[test]
    fn choosing_server_channel_without_one_explains_it() {
        let mut database = Database::open_in_memory().unwrap();
        let caller = member();

        let view = step(Some(Action::StartSetup), &caller, &mut database);
        let view = step(press(&view, "All my servers"), &caller, &mut database);
        let view = step(press(&view, "Server channel"), &caller, &mut database);
        let view = step(pick(&view, "0"), &caller, &mut database);
        let view = step(press(&view, "No"), &caller, &mut database);
        let view = step(press(&view, "No"), &caller, &mut database);

        assert!(view.content.contains("hasn't set a bot channel"));
        assert!(!view.send_test_dm);
    }

    #[test]
    fn telegram_is_only_offered_when_available() {
        let draft = Draft {
            all_servers: Some(true),
            ..Draft::default()
        };

        let without = destination_question(draft, false);
        let with = destination_question(draft, true);

        assert!(press(&without, "Telegram").is_none());
        assert!(press(&without, "Direct message").is_some());
        assert!(press(&with, "Telegram").is_some());
    }

    #[test]
    fn choosing_telegram_shows_a_link_until_linked() {
        let mut database = Database::open_in_memory().unwrap();
        let caller = member();

        let view = step_with_telegram(Some(Action::StartSetup), &caller, &mut database);
        let view = step_with_telegram(press(&view, "All my servers"), &caller, &mut database);
        let view = step_with_telegram(press(&view, "Telegram"), &caller, &mut database);
        let view = step_with_telegram(pick(&view, "0"), &caller, &mut database);
        let view = step_with_telegram(press(&view, "No"), &caller, &mut database);
        let view = step_with_telegram(press(&view, "Yes"), &caller, &mut database);

        let url = link_url(&view).unwrap();
        let code = url
            .strip_prefix("https://t.me/TestBot?start=")
            .unwrap()
            .to_owned();
        assert!(view.content.contains("Open in Telegram"));
        assert!(!view.send_test_dm);

        database
            .redeem_telegram_link_code(&code, 77, SystemTime::now())
            .unwrap();
        let view = step_with_telegram(Some(Action::Open), &caller, &mut database);

        assert_eq!(link_url(&view), None);
        assert!(view.content.contains("Telegram is linked"));
    }

    #[test]
    fn telegram_settings_warn_when_telegram_is_unavailable() {
        let mut database = Database::open_in_memory().unwrap();
        let caller = member();
        let view = step_with_telegram(Some(Action::StartSetup), &caller, &mut database);
        let view = step_with_telegram(press(&view, "All my servers"), &caller, &mut database);
        let view = step_with_telegram(press(&view, "Telegram"), &caller, &mut database);
        let view = step_with_telegram(pick(&view, "0"), &caller, &mut database);
        let view = step_with_telegram(press(&view, "No"), &caller, &mut database);
        step_with_telegram(press(&view, "Yes"), &caller, &mut database);

        let view = step(Some(Action::Open), &caller, &mut database);

        assert!(view.content.contains("Telegram isn't available"));
        assert_eq!(link_url(&view), None);
    }

    #[test]
    fn turning_off_keeps_settings_and_stops_tracking() {
        let mut database = Database::open_in_memory().unwrap();
        let caller = member();
        let settings = UserSettings {
            enabled: true,
            destination: Destination::DirectMessage,
            reminder: ReminderSettings {
                min_duration: Duration::ZERO,
                send_on_move: false,
                send_on_afk: true,
            },
        };
        database
            .save_user_settings(USER, SettingsScope::AllServers, &settings)
            .unwrap();
        database
            .save_gathering(
                USER,
                SERVER,
                Some(crate::reminder::Gathering {
                    started_at: std::time::SystemTime::UNIX_EPOCH,
                }),
            )
            .unwrap();

        let view = step(Some(Action::ToggleEnabled), &caller, &mut database);

        assert!(view.content.contains("turned off"));
        assert_eq!(
            database.user_settings(USER, SERVER).unwrap(),
            Some(UserSettings {
                enabled: false,
                ..settings
            })
        );
        assert_eq!(database.gathering(USER, SERVER).unwrap(), None);
    }

    #[test]
    fn deleting_requires_confirmation_and_removes_everything() {
        let mut database = Database::open_in_memory().unwrap();
        let caller = member();
        let view = step(Some(Action::StartSetup), &caller, &mut database);
        let view = step(press(&view, "All my servers"), &caller, &mut database);
        let view = step(press(&view, "Direct message"), &caller, &mut database);
        let view = step(pick(&view, "0"), &caller, &mut database);
        let view = step(press(&view, "Yes"), &caller, &mut database);
        step(press(&view, "Yes"), &caller, &mut database);

        let confirm = step(Some(Action::AskDelete), &caller, &mut database);
        assert!(database.user_settings(USER, SERVER).unwrap().is_some());

        step(
            press(&confirm, "Yes, delete everything"),
            &caller,
            &mut database,
        );
        assert_eq!(database.user_settings(USER, SERVER).unwrap(), None);
    }

    #[test]
    fn only_admins_see_and_use_server_settings() {
        let mut database = Database::open_in_memory().unwrap();

        let as_member = step(
            Some(Action::SetBotChannel {
                channel_id: CHANNEL,
            }),
            &member(),
            &mut database,
        );
        assert!(as_member.content.contains("Only server admins"));
        assert_eq!(database.bot_channel(SERVER).unwrap(), None);

        step(
            Some(Action::SetBotChannel {
                channel_id: CHANNEL,
            }),
            &admin(),
            &mut database,
        );
        assert_eq!(database.bot_channel(SERVER).unwrap(), Some(CHANNEL));
    }

    #[test]
    fn setting_a_bot_channel_asks_for_a_test_post_there() {
        let mut database = Database::open_in_memory().unwrap();

        let view = step(
            Some(Action::SetBotChannel {
                channel_id: CHANNEL,
            }),
            &admin(),
            &mut database,
        );

        assert_eq!(view.test_bot_channel, Some(CHANNEL));
    }

    #[test]
    fn an_outdated_button_gets_a_friendly_message() {
        let mut database = Database::open_in_memory().unwrap();

        let view = step(None, &member(), &mut database);

        assert!(view.content.contains("out of date"));
    }
}
