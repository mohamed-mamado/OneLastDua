//! Remembers who is in which voice channel, in memory only.
//!
//! Discord sends a full list of voice members when the bot connects, then only
//! changes. To know where a member came *from*, the bot must remember where
//! they were. Nothing here is ever written to disk; it disappears when the app
//! closes.

use std::collections::HashMap;

use crate::reminder::VoicePosition;

/// Voice positions of members in every server the bot is in.
#[derive(Debug, Default)]
pub struct VoiceTracker {
    servers: HashMap<u64, ServerVoice>,
}

#[derive(Debug, Default)]
struct ServerVoice {
    afk_channel_id: Option<u64>,
    /// Voice channel of each member currently in voice, by user ID.
    channel_by_user: HashMap<u64, u64>,
}

impl ServerVoice {
    fn position_in(&self, channel_id: Option<u64>) -> VoicePosition {
        match channel_id {
            None => VoicePosition::NotInVoice,
            Some(channel_id) if Some(channel_id) == self.afk_channel_id => VoicePosition::Afk,
            Some(channel_id) => VoicePosition::Normal { channel_id },
        }
    }
}

impl VoiceTracker {
    /// Replaces everything known about a server with a full snapshot from Discord.
    /// `members` holds `(user_id, channel_id)` for everyone in voice.
    pub fn load_server(
        &mut self,
        guild_id: u64,
        afk_channel_id: Option<u64>,
        members: impl IntoIterator<Item = (u64, u64)>,
    ) {
        let server = ServerVoice {
            afk_channel_id,
            channel_by_user: members.into_iter().collect(),
        };
        self.servers.insert(guild_id, server);
    }

    /// Updates a server's AFK channel after an admin changes it.
    pub fn set_afk_channel(&mut self, guild_id: u64, afk_channel_id: Option<u64>) {
        self.servers.entry(guild_id).or_default().afk_channel_id = afk_channel_id;
    }

    /// Whether the bot has joined this server (Discord sent it), as opposed to a
    /// server that only added the slash commands without the bot itself.
    pub fn knows_server(&self, guild_id: u64) -> bool {
        self.servers.contains_key(&guild_id)
    }

    /// Forgets a server entirely.
    pub fn remove_server(&mut self, guild_id: u64) {
        self.servers.remove(&guild_id);
    }

    /// Records that a member is now in `channel_id` (`None` = left voice).
    /// Returns where they were and where they are now.
    pub fn move_member(
        &mut self,
        guild_id: u64,
        user_id: u64,
        channel_id: Option<u64>,
    ) -> (VoicePosition, VoicePosition) {
        let server = self.servers.entry(guild_id).or_default();
        let previous_channel = match channel_id {
            Some(channel_id) => server.channel_by_user.insert(user_id, channel_id),
            None => server.channel_by_user.remove(&user_id),
        };
        (
            server.position_in(previous_channel),
            server.position_in(channel_id),
        )
    }

    /// Returns where a member is right now.
    pub fn position(&self, guild_id: u64, user_id: u64) -> VoicePosition {
        self.servers
            .get(&guild_id)
            .map_or(VoicePosition::NotInVoice, |server| {
                server.position_in(server.channel_by_user.get(&user_id).copied())
            })
    }

    /// Returns the servers where a member is in a normal (non-AFK) voice channel.
    pub fn servers_where_in_normal_channel(&self, user_id: u64) -> Vec<u64> {
        self.servers
            .iter()
            .filter(|(_, server)| {
                matches!(
                    server.position_in(server.channel_by_user.get(&user_id).copied()),
                    VoicePosition::Normal { .. }
                )
            })
            .map(|(&guild_id, _)| guild_id)
            .collect()
    }

    /// Returns every member in voice in a server, with their position.
    pub fn members_in_voice(&self, guild_id: u64) -> Vec<(u64, VoicePosition)> {
        self.servers.get(&guild_id).map_or_else(Vec::new, |server| {
            server
                .channel_by_user
                .iter()
                .map(|(&user_id, &channel_id)| (user_id, server.position_in(Some(channel_id))))
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VoicePosition::{Afk, Normal, NotInVoice};

    const SERVER: u64 = 1;
    const OTHER_SERVER: u64 = 2;
    const USER: u64 = 10;
    const OTHER_USER: u64 = 11;
    const CHANNEL_A: u64 = 100;
    const CHANNEL_B: u64 = 101;
    const AFK_CHANNEL: u64 = 199;

    fn tracker_with_afk() -> VoiceTracker {
        let mut tracker = VoiceTracker::default();
        tracker.load_server(SERVER, Some(AFK_CHANNEL), []);
        tracker
    }

    #[test]
    fn only_joined_servers_are_known() {
        let mut tracker = tracker_with_afk();

        assert!(tracker.knows_server(SERVER));
        assert!(!tracker.knows_server(OTHER_SERVER));

        tracker.remove_server(SERVER);
        assert!(!tracker.knows_server(SERVER));
    }

    #[test]
    fn joining_leaving_and_moving_are_reported() {
        let mut tracker = tracker_with_afk();

        assert_eq!(
            tracker.move_member(SERVER, USER, Some(CHANNEL_A)),
            (
                NotInVoice,
                Normal {
                    channel_id: CHANNEL_A
                }
            )
        );
        assert_eq!(
            tracker.move_member(SERVER, USER, Some(CHANNEL_B)),
            (
                Normal {
                    channel_id: CHANNEL_A
                },
                Normal {
                    channel_id: CHANNEL_B
                }
            )
        );
        assert_eq!(
            tracker.move_member(SERVER, USER, None),
            (
                Normal {
                    channel_id: CHANNEL_B
                },
                NotInVoice
            )
        );
    }

    #[test]
    fn the_afk_channel_is_recognised() {
        let mut tracker = tracker_with_afk();
        tracker.move_member(SERVER, USER, Some(CHANNEL_A));

        assert_eq!(
            tracker.move_member(SERVER, USER, Some(AFK_CHANNEL)),
            (
                Normal {
                    channel_id: CHANNEL_A
                },
                Afk
            )
        );
    }

    #[test]
    fn a_snapshot_replaces_old_knowledge() {
        let mut tracker = tracker_with_afk();
        tracker.move_member(SERVER, USER, Some(CHANNEL_A));

        tracker.load_server(SERVER, Some(AFK_CHANNEL), [(OTHER_USER, CHANNEL_B)]);

        assert_eq!(tracker.position(SERVER, USER), NotInVoice);
        assert_eq!(
            tracker.position(SERVER, OTHER_USER),
            Normal {
                channel_id: CHANNEL_B
            }
        );
    }

    #[test]
    fn a_new_afk_channel_applies_immediately() {
        let mut tracker = tracker_with_afk();
        tracker.move_member(SERVER, USER, Some(CHANNEL_A));

        tracker.set_afk_channel(SERVER, Some(CHANNEL_A));

        assert_eq!(tracker.position(SERVER, USER), Afk);
    }

    #[test]
    fn servers_are_kept_separate() {
        let mut tracker = tracker_with_afk();
        tracker.move_member(SERVER, USER, Some(CHANNEL_A));

        assert_eq!(tracker.position(OTHER_SERVER, USER), NotInVoice);
    }

    #[test]
    fn a_removed_server_is_forgotten() {
        let mut tracker = tracker_with_afk();
        tracker.move_member(SERVER, USER, Some(CHANNEL_A));

        tracker.remove_server(SERVER);

        assert!(tracker.members_in_voice(SERVER).is_empty());
    }

    #[test]
    fn members_in_voice_lists_everyone_with_their_position() {
        let mut tracker = tracker_with_afk();
        tracker.move_member(SERVER, USER, Some(CHANNEL_A));
        tracker.move_member(SERVER, OTHER_USER, Some(AFK_CHANNEL));

        let mut members = tracker.members_in_voice(SERVER);
        members.sort_by_key(|(user_id, _)| *user_id);

        assert_eq!(
            members,
            vec![
                (
                    USER,
                    Normal {
                        channel_id: CHANNEL_A
                    }
                ),
                (OTHER_USER, Afk)
            ]
        );
    }
}
