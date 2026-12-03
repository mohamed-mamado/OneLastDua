//! Decides whether a member gets the dua when their voice position changes.
//!
//! This is pure logic: no Discord, database, or clock access. The caller passes
//! in everything, including the current time, so every rule is easy to test.

use std::time::{Duration, SystemTime};

/// A gathering older than this is treated as stale and ignored, so a missed
/// "left voice" event can never trigger a reminder days later.
pub const MAX_GATHERING_AGE: Duration = Duration::from_secs(48 * 60 * 60);

/// Where a member is within one server's voice channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoicePosition {
    /// Not connected to any voice channel in this server.
    NotInVoice,
    /// In a regular voice channel.
    Normal { channel_id: u64 },
    /// In the server's AFK channel.
    Afk,
}

/// The member's reminder preferences that affect the decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReminderSettings {
    /// The dua is sent only if the gathering lasted at least this long.
    pub min_duration: Duration,
    /// Send when moving from one normal channel to another.
    pub send_on_move: bool,
    /// Send when moving into the AFK channel.
    pub send_on_afk: bool,
}

/// Time spent in normal voice channels, from when it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gathering {
    /// When the member entered a normal voice channel.
    pub started_at: SystemTime,
}

/// The result of a voice position change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// Whether to send the dua now.
    pub send_dua: bool,
    /// The gathering to keep after this change, or `None` if there is none.
    pub gathering: Option<Gathering>,
}

/// Decides what happens when a member moves from `from` to `to`.
///
/// `gathering` is the member's open gathering, if any. Without one, we never
/// saw them start, so no dua is sent.
pub fn decide(
    from: VoicePosition,
    to: VoicePosition,
    gathering: Option<Gathering>,
    settings: &ReminderSettings,
    now: SystemTime,
) -> Outcome {
    use VoicePosition::{Afk, Normal, NotInVoice};

    let gathering = gathering.filter(|gathering| !is_stale(gathering, now));

    // Mute, deafen, and similar updates arrive as voice changes too, with no move.
    if from == to {
        return Outcome {
            send_dua: false,
            gathering,
        };
    }

    let minimum_met = lasted_long_enough(gathering, settings.min_duration, now);
    let new_gathering = Some(Gathering { started_at: now });

    match (from, to) {
        (NotInVoice | Afk, Normal { .. }) => Outcome {
            send_dua: false,
            gathering: new_gathering,
        },
        (Normal { .. }, NotInVoice) => Outcome {
            send_dua: minimum_met,
            gathering: None,
        },
        (Normal { .. }, Normal { .. }) => Outcome {
            send_dua: settings.send_on_move && minimum_met,
            gathering: new_gathering,
        },
        (Normal { .. }, Afk) => Outcome {
            send_dua: settings.send_on_afk && minimum_met,
            gathering: None,
        },
        (NotInVoice | Afk, NotInVoice | Afk) => Outcome {
            send_dua: false,
            gathering: None,
        },
    }
}

fn elapsed_since(gathering: &Gathering, now: SystemTime) -> Duration {
    // A clock that moved backwards counts as no time passed, never as an error.
    now.duration_since(gathering.started_at)
        .unwrap_or(Duration::ZERO)
}

fn is_stale(gathering: &Gathering, now: SystemTime) -> bool {
    elapsed_since(gathering, now) > MAX_GATHERING_AGE
}

fn lasted_long_enough(gathering: Option<Gathering>, minimum: Duration, now: SystemTime) -> bool {
    gathering.is_some_and(|gathering| elapsed_since(&gathering, now) >= minimum)
}

#[cfg(test)]
mod tests {
    use super::*;
    use VoicePosition::{Afk, Normal, NotInVoice};

    const CHANNEL_A: VoicePosition = Normal { channel_id: 1 };
    const CHANNEL_B: VoicePosition = Normal { channel_id: 2 };

    fn minutes(count: u64) -> Duration {
        Duration::from_secs(count * 60)
    }

    fn start_time() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000)
    }

    fn gathering_started_at_start_time() -> Option<Gathering> {
        Some(Gathering {
            started_at: start_time(),
        })
    }

    fn settings(min_minutes: u64, send_on_move: bool, send_on_afk: bool) -> ReminderSettings {
        ReminderSettings {
            min_duration: minutes(min_minutes),
            send_on_move,
            send_on_afk,
        }
    }

    /// Runs a change for a member whose gathering began at `start_time()`.
    fn after(
        elapsed: Duration,
        from: VoicePosition,
        to: VoicePosition,
        settings: &ReminderSettings,
    ) -> Outcome {
        decide(
            from,
            to,
            gathering_started_at_start_time(),
            settings,
            start_time() + elapsed,
        )
    }

    #[test]
    fn joining_a_normal_channel_starts_a_gathering() {
        let outcome = decide(
            NotInVoice,
            CHANNEL_A,
            None,
            &settings(0, false, false),
            start_time(),
        );

        assert_eq!(
            outcome,
            Outcome {
                send_dua: false,
                gathering: gathering_started_at_start_time(),
            }
        );
    }

    #[test]
    fn leaving_after_the_minimum_sends_the_dua() {
        let outcome = after(
            minutes(30),
            CHANNEL_A,
            NotInVoice,
            &settings(30, false, false),
        );

        assert_eq!(
            outcome,
            Outcome {
                send_dua: true,
                gathering: None,
            }
        );
    }

    #[test]
    fn leaving_before_the_minimum_sends_nothing() {
        let outcome = after(
            minutes(29),
            CHANNEL_A,
            NotInVoice,
            &settings(30, false, false),
        );

        assert_eq!(
            outcome,
            Outcome {
                send_dua: false,
                gathering: None,
            }
        );
    }

    #[test]
    fn zero_minimum_always_sends_on_leave() {
        let outcome = after(
            Duration::ZERO,
            CHANNEL_A,
            NotInVoice,
            &settings(0, false, false),
        );

        assert!(outcome.send_dua);
    }

    #[test]
    fn moving_channels_sends_only_when_enabled() {
        let enabled = after(minutes(10), CHANNEL_A, CHANNEL_B, &settings(0, true, false));
        let disabled = after(
            minutes(10),
            CHANNEL_A,
            CHANNEL_B,
            &settings(0, false, false),
        );

        assert!(enabled.send_dua);
        assert!(!disabled.send_dua);
    }

    #[test]
    fn moving_channels_respects_the_minimum() {
        let outcome = after(minutes(5), CHANNEL_A, CHANNEL_B, &settings(10, true, false));

        assert!(!outcome.send_dua);
    }

    #[test]
    fn moving_channels_restarts_the_gathering() {
        let now = start_time() + minutes(10);
        let outcome = decide(
            CHANNEL_A,
            CHANNEL_B,
            gathering_started_at_start_time(),
            &settings(0, true, false),
            now,
        );

        assert_eq!(outcome.gathering, Some(Gathering { started_at: now }));
    }

    #[test]
    fn moving_to_afk_sends_only_when_enabled() {
        let enabled = after(minutes(10), CHANNEL_A, Afk, &settings(0, false, true));
        let disabled = after(minutes(10), CHANNEL_A, Afk, &settings(0, false, false));

        assert!(enabled.send_dua);
        assert!(!disabled.send_dua);
    }

    #[test]
    fn moving_to_afk_respects_the_minimum() {
        let outcome = after(minutes(5), CHANNEL_A, Afk, &settings(10, false, true));

        assert!(!outcome.send_dua);
    }

    #[test]
    fn moving_to_afk_ends_the_gathering() {
        let outcome = after(minutes(10), CHANNEL_A, Afk, &settings(0, false, true));

        assert_eq!(outcome.gathering, None);
    }

    #[test]
    fn returning_from_afk_never_sends_and_starts_a_new_gathering() {
        let now = start_time() + minutes(10);
        let outcome = decide(Afk, CHANNEL_A, None, &settings(0, true, true), now);

        assert_eq!(
            outcome,
            Outcome {
                send_dua: false,
                gathering: Some(Gathering { started_at: now }),
            }
        );
    }

    #[test]
    fn leaving_from_afk_never_sends() {
        let outcome = decide(
            Afk,
            NotInVoice,
            None,
            &settings(0, true, true),
            start_time(),
        );

        assert_eq!(
            outcome,
            Outcome {
                send_dua: false,
                gathering: None,
            }
        );
    }

    #[test]
    fn leaving_without_a_known_gathering_never_sends() {
        let outcome = decide(
            CHANNEL_A,
            NotInVoice,
            None,
            &settings(0, true, true),
            start_time(),
        );

        assert!(!outcome.send_dua);
    }

    #[test]
    fn a_stale_gathering_never_sends() {
        let just_too_old = MAX_GATHERING_AGE + Duration::from_secs(1);
        let outcome = after(
            just_too_old,
            CHANNEL_A,
            NotInVoice,
            &settings(0, true, true),
        );

        assert!(!outcome.send_dua);
    }

    #[test]
    fn a_gathering_at_exactly_the_maximum_age_still_sends() {
        let outcome = after(
            MAX_GATHERING_AGE,
            CHANNEL_A,
            NotInVoice,
            &settings(0, false, false),
        );

        assert!(outcome.send_dua);
    }

    #[test]
    fn a_stale_gathering_is_dropped_on_any_update() {
        let just_too_old = MAX_GATHERING_AGE + Duration::from_secs(1);
        let outcome = after(just_too_old, CHANNEL_A, CHANNEL_A, &settings(0, true, true));

        assert_eq!(outcome.gathering, None);
    }

    #[test]
    fn mute_or_deafen_changes_keep_the_gathering_and_send_nothing() {
        let outcome = after(minutes(10), CHANNEL_A, CHANNEL_A, &settings(0, true, true));

        assert_eq!(
            outcome,
            Outcome {
                send_dua: false,
                gathering: gathering_started_at_start_time(),
            }
        );
    }

    #[test]
    fn a_clock_that_moved_backwards_counts_as_no_time() {
        let earlier = start_time() - minutes(5);
        let outcome = decide(
            CHANNEL_A,
            NotInVoice,
            gathering_started_at_start_time(),
            &settings(1, false, false),
            earlier,
        );

        assert!(!outcome.send_dua);
    }
}
