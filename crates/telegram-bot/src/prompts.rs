//! Matching a typed reply to the question it answers.

use paynow_qr::PayNowProxy;
use serde::Deserialize;

use crate::telegram_api::TelegramMessage;

/// Whether a message answers the question a person was last asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptMatch {
    Answer,
    /// A reply to an older question, which must not be taken as the answer to the newest one.
    OlderPrompt,
    Unrelated,
}

/// The part that every saved question has in common.
#[derive(Deserialize)]
struct SavedPrompt {
    #[serde(default)]
    prompt_message_id: Option<i64>,
}

/// Compares a message with the question saved in `state_json`.
pub(crate) fn match_prompt(msg: &TelegramMessage, state_json: &str) -> PromptMatch {
    let prompt_id = serde_json::from_str::<SavedPrompt>(state_json)
        .ok()
        .and_then(|saved| saved.prompt_message_id);
    let replied_to = reply_to_bot(msg);
    if msg.chat.chat_type == "private" {
        // Typing without using Reply is normal in a private chat.
        return match (replied_to.map(|r| r.message_id), prompt_id) {
            (Some(replied), Some(expected)) if replied != expected => PromptMatch::OlderPrompt,
            _ => PromptMatch::Answer,
        };
    }
    match (msg.reply_to_message.as_deref(), prompt_id) {
        (Some(replied), Some(expected)) if replied.message_id == expected => PromptMatch::Answer,
        (Some(_), Some(_)) if replied_to.is_some() => PromptMatch::OlderPrompt,
        // A question only one person can see has no message ID to compare. Ordinary group chat is
        // still never an answer.
        (Some(_), None) if replied_to.is_some() => PromptMatch::Answer,
        _ => PromptMatch::Unrelated,
    }
}

/// Returns the message being replied to, if a bot wrote it (ignoring forum topic creation openers).
fn reply_to_bot(msg: &TelegramMessage) -> Option<&TelegramMessage> {
    msg.reply_to_message.as_deref().filter(|replied| {
        Some(replied.message_id) != msg.message_thread_id
            && replied.from.as_ref().is_some_and(|from| from.is_bot)
    })
}

/// Returns whether a message gives PayNow details in reply to one of the bot's questions for them.
///
/// The question promises that the answer is deleted, so that has to happen even when the question
/// has expired or been replaced since.
pub(crate) fn is_paynow_reply(msg: &TelegramMessage) -> bool {
    let asked = reply_to_bot(msg)
        .and_then(|prompt| prompt.text.as_deref())
        .is_some_and(|text| text.contains("PayNow mobile") || text.contains("valid SG mobile"));
    asked && msg.text.as_deref().is_some_and(looks_like_paynow)
}

/// Returns whether a message replies to one of the bot's questions, whoever it was for.
pub(crate) fn is_question_answer(msg: &TelegramMessage) -> bool {
    reply_to_bot(msg)
        .and_then(|prompt| prompt.text.as_deref())
        .is_some_and(|text| text.contains("/cancel") || text.contains("eply with"))
}

/// Returns whether a message replies to one of the bot's questions for this person.
pub(crate) fn is_reply_to_question(msg: &TelegramMessage) -> bool {
    let asked_sender = |prompt: &TelegramMessage| {
        prompt.entities.iter().any(|entity| {
            let asked = entity.user.as_ref().map(|user| user.id);
            asked.is_some() && asked == msg.from.as_ref().map(|from| from.id)
        })
    };
    is_question_answer(msg)
        && (msg.chat.chat_type == "private" || reply_to_bot(msg).is_some_and(asked_sender))
}

/// Returns whether text is, or holds little more than, a PayNow number.
pub(crate) fn looks_like_paynow(text: &str) -> bool {
    PayNowProxy::parse(text).is_ok()
}

/// Says what happens to a PayNow number that somebody types. Only an admin may delete other
/// people's messages in a group.
pub(crate) fn paynow_promise(is_private: bool) -> &'static str {
    if is_private {
        "<i>I delete your reply and keep the number encrypted.</i>"
    } else {
        "<i>I keep the number encrypted, and delete your reply if I'm an admin here. If I'm not, please delete it.</i>"
    }
}

/// Cleans up a typed name: one line, single spaces.
pub(crate) fn clean_name(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
