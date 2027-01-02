//! Keeps button labels short enough to be read in full on a phone.
//!
//! Telegram cuts a label that is too long and ends it with "…". Buttons in one row share its width
//! equally, so how much fits depends on how many there are.

use crate::telegram_api::{InlineKeyboardButton, InlineKeyboardMarkup};

/// How wide the label of a button on its own row may be, in units of one ordinary letter.
pub(crate) const FULL_ROW_WIDTH: usize = 31;
/// How wide each of two labels sharing a row may be.
const HALF_ROW_WIDTH: usize = 15;
/// Telegram's side padding on each button, in the same units.
const BUTTON_PADDING: usize = 1;

impl InlineKeyboardMarkup {
    /// Lays out buttons, giving each its own row wherever the labels would not fit side by side.
    pub fn new(rows: Vec<Vec<InlineKeyboardButton>>) -> Self {
        let mut inline_keyboard = Vec::with_capacity(rows.len());
        for row in rows {
            let limit = label_width_limit(row.len());
            if row.iter().all(|button| label_width(&button.text) <= limit) {
                inline_keyboard.push(row);
            } else {
                inline_keyboard.extend(row.into_iter().map(|button| vec![button]));
            }
        }
        inline_keyboard.retain(|row| !row.is_empty());
        Self { inline_keyboard }
    }
}

/// The widest label that is shown in full when `buttons` share one row.
pub fn label_width_limit(buttons: usize) -> usize {
    match buttons {
        0 | 1 => FULL_ROW_WIDTH,
        2 => HALF_ROW_WIDTH,
        n => (FULL_ROW_WIDTH / n).saturating_sub(BUTTON_PADDING),
    }
}

/// Estimates how wide a label is drawn. Emoji and East Asian characters take about two letters.
pub fn label_width(label: &str) -> usize {
    label
        .chars()
        .map(|ch| match ch {
            // Joiners, variation selectors and the keycap mark change the character before them.
            '\u{200b}'..='\u{200f}' | '\u{fe00}'..='\u{fe0f}' | '\u{20e3}' => 0,
            '\u{0300}'..='\u{036f}' => 0,
            '\u{2010}'..='\u{2027}' => 1,
            ch if ch >= '\u{1100}' => 2,
            _ => 1,
        })
        .sum()
}

/// Builds a full-row label around a name. The name gives way first, by whole words where possible,
/// so that amounts and counts are never cut. The full name is in the text above the button.
pub(crate) fn label_with_name(before: &str, name: &str, after: &str) -> String {
    let room = FULL_ROW_WIDTH.saturating_sub(label_width(before) + label_width(after));
    format!("{before}{}{after}", fit_name(name, room))
}

fn fit_name(name: &str, room: usize) -> &str {
    let name = name.trim();
    if label_width(name) <= room {
        return name;
    }
    let mut end = 0;
    let mut word_end = 0;
    for (start, ch) in name.char_indices() {
        let next = start + ch.len_utf8();
        if label_width(&name[..next]) > room {
            break;
        }
        if ch.is_whitespace() {
            word_end = start;
        }
        end = next;
    }
    // Cutting inside a word is better than a name that says almost nothing.
    let cut = if label_width(&name[..word_end]) * 3 >= room {
        word_end
    } else {
        end
    };
    name[..cut].trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(label: &str) -> InlineKeyboardButton {
        InlineKeyboardButton::callback(label, "nav:status")
    }

    #[test]
    fn rows_that_do_not_fit_are_split() {
        let markup = InlineKeyboardMarkup::new(vec![
            vec![button("👥 Members"), button("🔔 Remind")],
            vec![button("💰 S$100.00 for everyone"), button("Back")],
            vec![],
            (2..=6).map(|n| button(&n.to_string())).collect(),
        ]);
        let sizes: Vec<usize> = markup.inline_keyboard.iter().map(Vec::len).collect();
        assert_eq!(sizes, [2, 1, 1, 5]);
    }

    #[test]
    fn emoji_count_as_drawn() {
        assert_eq!(label_width("👥 Members"), 10);
        assert_eq!(label_width("⬅️ Back"), 7);
        assert_eq!(label_width("1️⃣"), 1);
        assert_eq!(label_width("José"), 4);
        assert_eq!(label_width("小明"), 4);
    }

    #[test]
    fn a_long_name_gives_way_to_the_amount() {
        let label = label_with_name(
            "💳 ",
            "Family Streaming Bundle With Friends",
            " (owe S$3.50)",
        );
        assert_eq!(label, "💳 Family (owe S$3.50)");
        for name in [
            "A",
            "Abcdefghijklmnopqrstuvwxyzabcdefgh",
            "🎵🎶🎵🎶🎵🎶🎵🎶🎵🎶🎵🎶",
            "小明小明小明小明小明小明小明",
            "",
            "   ",
        ] {
            let label = label_with_name("⏳ ", name, " (12 to confirm)");
            assert!(label_width(&label) <= FULL_ROW_WIDTH, "{label}");
            assert!(label.ends_with(" (12 to confirm)") && !label.contains('…'));
        }
    }
}
