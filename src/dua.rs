//! The dua text sent to users, and how it is laid out in Discord and Telegram.
//!
//! Source: Jami` at-Tirmidhi 3433, graded sahih by al-Albani; checked by the maintainer.
//! Never change the words without a cited source.

use std::fmt::Write as _;

/// The dua's Arabic name, used as the title.
const TITLE: &str = "🤲 كفارة المجلس";

/// Kaffarat al-Majlis, the expiation of the gathering. Jami` at-Tirmidhi 3433, graded
/// sahih by al-Albani: <https://dorar.net/hadith/sharh/77061>, <https://sunnah.com/tirmidhi:3433>.
///
/// Shown without diacritics, one phrase per line, so it is easy to read on
/// phones. Removing diacritics does not change the words.
const PHRASES: [&str; 3] = [
    "سبحانك اللهم وبحمدك",
    "أشهد أن لا إله إلا أنت",
    "أستغفرك وأتوب إليك",
];

/// The private reminder delivered by DM when a gathering ends.
pub fn reminder_message() -> String {
    format!("# {TITLE}\n{}", discord_dua_lines())
}

/// The reminder posted in a server's bot channel, mentioning only that user.
pub fn channel_reminder_message(user_id: u64) -> String {
    format!("# {TITLE}\n<@{user_id}>\n{}", discord_dua_lines())
}

/// The `/dua-all` message: title, the line naming who is reminded, then the dua.
pub fn group_reminder_message(mention_line: &str) -> String {
    format!("# {TITLE}\n{mention_line}\n{}", discord_dua_lines())
}

/// The private reminder in Telegram's HTML format. Telegram has no heading
/// sizes, so the title and each phrase are bold, and the dua sits in a quote
/// block so it stands out.
pub fn telegram_message() -> String {
    let mut message = format!("<b>{TITLE}</b>\n\n<blockquote>");
    for (index, phrase) in PHRASES.iter().enumerate() {
        if index > 0 {
            message.push('\n');
        }
        let _ = write!(message, "<b>{phrase}</b>");
    }
    message.push_str("</blockquote>");
    message
}

/// Each phrase as a medium Discord heading, on its own line.
fn discord_dua_lines() -> String {
    PHRASES
        .iter()
        .map(|phrase| format!("### {phrase}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_start_their_own_lines() {
        // Discord only renders `#` headings at the start of a line.
        for message in [
            reminder_message(),
            channel_reminder_message(1),
            group_reminder_message("<@1> Don't forget the dua"),
        ] {
            assert!(message.starts_with("# "));
            assert_eq!(message.matches("\n### ").count(), 3, "{message}");
        }
    }

    #[test]
    fn the_channel_reminder_mentions_the_user() {
        assert!(channel_reminder_message(42).contains("\n<@42>\n"));
    }

    #[test]
    fn the_telegram_message_has_every_phrase_in_bold() {
        let message = telegram_message();

        for phrase in PHRASES {
            assert!(message.contains(&format!("<b>{phrase}</b>")), "{message}");
        }
    }

    #[test]
    fn the_telegram_title_is_outside_the_quote() {
        let message = telegram_message();

        assert!(message.starts_with(&format!("<b>{TITLE}</b>\n\n<blockquote><b>")));
        assert!(message.ends_with("</b></blockquote>"));
    }
}
