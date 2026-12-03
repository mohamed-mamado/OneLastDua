//! `/dua-all`: remind everyone in your voice call to read the dua together.
//!
//! Posts once in the voice channel's own chat, mentioning everyone in the call.
//! Never sends DMs or Telegram messages.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use twilight_model::application::command::{Command, CommandType};
use twilight_model::application::interaction::InteractionContextType;
use twilight_model::id::Id;
use twilight_model::oauth::ApplicationIntegrationType;

use crate::dua;

/// The slash command's name.
pub const COMMAND_NAME: &str = "dua-all";

/// How long a voice channel waits between reminders, so nobody can spam the call.
pub const COOLDOWN: Duration = Duration::from_secs(60);

/// At most this many people are mentioned, keeping the message within Discord's
/// 2,000-character limit. Anyone beyond it is counted instead.
const MAX_MENTIONS: usize = 50;

/// The `/dua-all` command, usable in servers only.
// `dm_permission` is deprecated in favor of `contexts`, but the struct still requires it.
#[allow(deprecated)]
pub fn command() -> Command {
    Command {
        application_id: None,
        contexts: Some(vec![InteractionContextType::Guild]),
        default_member_permissions: None,
        description: "Remind everyone in your voice call to read the dua together".to_owned(),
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

/// Remembers, in memory only, when each voice channel was last reminded.
#[derive(Debug, Default)]
pub struct Cooldowns {
    last_reminder_by_channel: HashMap<u64, Instant>,
}

impl Cooldowns {
    /// Claims the channel for a reminder now. Returns `false` if it was
    /// reminded less than [`COOLDOWN`] ago.
    pub fn try_claim(&mut self, channel_id: u64, now: Instant) -> bool {
        // Drop expired entries so this map never grows beyond recently used channels.
        self.last_reminder_by_channel
            .retain(|_, last| now.duration_since(*last) < COOLDOWN);

        if self.last_reminder_by_channel.contains_key(&channel_id) {
            return false;
        }
        self.last_reminder_by_channel.insert(channel_id, now);
        true
    }
}

/// Builds the reminder message. Returns the text and the users it may mention.
/// The caller is named once at the top, so they are left out of the list.
pub fn compose_message(caller_id: u64, members: &[u64]) -> (String, Vec<u64>) {
    let others_in_call: Vec<u64> = members
        .iter()
        .copied()
        .filter(|&member| member != caller_id)
        .collect();
    let mentioned: Vec<u64> = others_in_call.iter().copied().take(MAX_MENTIONS).collect();

    let mut mention_line = format!("<@{caller_id}> Don't forget the dua");
    for user_id in &mentioned {
        let _ = write!(mention_line, " <@{user_id}>");
    }
    let others = others_in_call.len().saturating_sub(mentioned.len());
    if others > 0 {
        let _ = write!(mention_line, " and {others} more");
    }

    (dua::group_reminder_message(&mention_line), mentioned)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: u64 = 100;
    const OTHER_CHANNEL: u64 = 101;

    #[test]
    fn a_channel_can_be_reminded_once_per_minute() {
        let mut cooldowns = Cooldowns::default();
        let start = Instant::now();

        assert!(cooldowns.try_claim(CHANNEL, start));
        assert!(!cooldowns.try_claim(CHANNEL, start + Duration::from_secs(59)));
        assert!(cooldowns.try_claim(CHANNEL, start + COOLDOWN));
    }

    #[test]
    fn channels_have_separate_cooldowns() {
        let mut cooldowns = Cooldowns::default();
        let now = Instant::now();

        assert!(cooldowns.try_claim(CHANNEL, now));
        assert!(cooldowns.try_claim(OTHER_CHANNEL, now));
    }

    #[test]
    fn expired_cooldowns_are_forgotten() {
        let mut cooldowns = Cooldowns::default();
        let start = Instant::now();
        cooldowns.try_claim(CHANNEL, start);

        cooldowns.try_claim(OTHER_CHANNEL, start + COOLDOWN);

        assert_eq!(cooldowns.last_reminder_by_channel.len(), 1);
    }

    #[test]
    fn the_message_mentions_everyone_else_in_the_call_once() {
        let (content, mentioned) = compose_message(1, &[1, 2, 3]);

        assert_eq!(mentioned, vec![2, 3]);
        assert!(content.contains("\n<@1> Don't forget the dua <@2> <@3>\n"));
        assert_eq!(content.matches("<@1>").count(), 1);
    }

    #[test]
    fn a_huge_call_stays_within_discords_message_limit() {
        let members: Vec<u64> = (1..=300).map(|n| 1_000_000_000_000_000_000 + n).collect();

        let (content, mentioned) = compose_message(members[0], &members);

        assert_eq!(mentioned.len(), MAX_MENTIONS);
        assert!(content.contains("and 249 more"));
        assert!(
            content.chars().count() <= 2_000,
            "{}",
            content.chars().count()
        );
    }
}
