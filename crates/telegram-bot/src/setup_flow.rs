use ledger_core::Cadence;
use storage::SqlExecutor;

use crate::add_member::{AddMemberSession, FLOW_ADD_MEMBER, handle_add_member_text_step};
use crate::callbacks::{CallbackAction, encode_callback};
use crate::claims::{FLOW_CONFIRM_CUSTOM_AMT, handle_confirm_custom_amt_text_reply};
use crate::commands::{cancel_setup_for_user, start_navigation_keyboard, who_are_you};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::edit_answers::handle_editplan_text_step;
use crate::edit_flow::{EditPlanSession, FLOW_EDITPLAN};
use crate::member_forms::{
    FLOW_MEMBER_CHARGE, FLOW_MEMBER_CREDIT, FLOW_MEMBER_NICKNAME, handle_member_form,
};
use crate::new_plan::{FLOW_NEWPLAN, handle_newplan_text_step};
use crate::prompts::{
    PromptMatch, is_paynow_reply, is_question_answer, is_reply_to_question, looks_like_paynow,
    match_prompt,
};
use crate::proof_flow::FLOW_PROOF_UPLOAD;
use crate::replies::send_private_reply;
use crate::router::upsert_sender;
use crate::telegram_api::{
    InlineKeyboardButton, ReplyMarkup, TelegramApi, TelegramMessage, is_stand_in,
};

/// TTL (15 minutes) for interactive `/newplan` and `/editplan` sessions.
pub const SETUP_SESSION_TTL_SECS: i64 = 900;

pub(crate) const MAX_PLAN_NAME_CHARS: usize = 80;
pub(crate) const MIN_SPLIT_SEATS: u32 = 1;
pub(crate) const MAX_SPLIT_SEATS: u32 = 50;

/// Returns the canonical `setup_sessions` key `"{chat_id}:{user_id}"`.
pub fn setup_session_key(chat_id: i64, user_id: i64) -> String {
    format!("{chat_id}:{user_id}")
}

/// Handles a text reply belonging to an active `/newplan` or `/editplan` session.
///
/// Returns `Ok(true)` if an active session consumed the message, or `Ok(false)` otherwise.
pub async fn handle_setup_text_reply<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<bool, BotError> {
    let (Some(from), Some(raw_text)) = (&msg.from, msg.text.as_deref()) else {
        return Ok(false);
    };

    let text = raw_text.trim();
    if text.starts_with('/') {
        return Ok(false);
    }

    if is_stand_in(from.id) {
        let is_answer = is_question_answer(msg);
        if is_answer {
            let text = format!("{}{}", who_are_you(from.id), delete_paynow(ctx, msg).await);
            reply_to_sender(ctx, msg, from.id, &text).await?;
        }
        return Ok(is_answer);
    }

    let key = setup_session_key(msg.chat.id, from.id);
    let record = ctx.repo.get_setup_session(&key, ctx.now_iso).await?;
    let matched = record
        .as_ref()
        .map_or(PromptMatch::Unrelated, |r| match_prompt(msg, &r.state_json));
    let Some(record) = record.filter(|_| matched == PromptMatch::Answer) else {
        return handle_unmatched_reply(ctx, msg, from.id, matched).await;
    };
    if ["cancel", "stop"]
        .iter()
        .any(|word| text.eq_ignore_ascii_case(word))
    {
        let is_private = msg.chat.chat_type == "private";
        let reply_to = Some(msg.message_id);
        cancel_setup_for_user(ctx, msg.chat.id, is_private, from.id, reply_to).await?;
        return Ok(true);
    }

    upsert_sender(ctx, from).await?;
    match record.flow.as_str() {
        FLOW_NEWPLAN => handle_newplan_text_step(ctx, msg, from, &record, text).await,
        FLOW_EDITPLAN => match serde_json::from_str::<EditPlanSession>(&record.state_json) {
            Ok(edit_session) => {
                handle_editplan_text_step(ctx, msg, from.id, &key, edit_session, text).await
            }
            Err(_) => {
                let _ = ctx.repo.delete_setup_session(&key).await;
                Ok(false)
            }
        },
        FLOW_ADD_MEMBER => match serde_json::from_str::<AddMemberSession>(&record.state_json) {
            Ok(session) => handle_add_member_text_step(ctx, msg, from, &key, session, text).await,
            Err(_) => {
                let _ = ctx.repo.delete_setup_session(&key).await;
                Ok(false)
            }
        },
        FLOW_MEMBER_CREDIT | FLOW_MEMBER_CHARGE | FLOW_MEMBER_NICKNAME => {
            handle_member_form(ctx, msg, from, &record, text).await
        }
        FLOW_CONFIRM_CUSTOM_AMT => {
            handle_confirm_custom_amt_text_reply(ctx, msg, from, &key, &record, text).await
        }
        FLOW_PROOF_UPLOAD => {
            let text = "Send the screenshot as a photo, or /cancel to skip it.";
            reply_to_sender(ctx, msg, from.id, text).await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Handles text that does not answer the current question: ordinary chat is ignored, but a reply
/// to an old question gets an explanation, and PayNow details are deleted as promised.
async fn handle_unmatched_reply<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    user_id: i64,
    matched: PromptMatch,
) -> Result<bool, BotError> {
    if !is_paynow_reply(msg) && !is_reply_to_question(msg) {
        return Ok(false);
    }
    let mut text = if matched == PromptMatch::OlderPrompt {
        "That question was replaced by a newer one, so nothing was changed. Answer the newest question, or tap the button again.".to_owned()
    } else {
        "That took too long, so nothing was saved. Please start again.".to_owned()
    };
    text.push_str(delete_paynow(ctx, msg).await);
    reply_to_sender(ctx, msg, user_id, &text).await?;
    Ok(true)
}

/// Deletes an answer that gives PayNow details, as the question promised. Returns what to add to
/// the reply if that didn't work.
async fn delete_paynow<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> &'static str {
    if !is_paynow_reply(msg) {
        return "";
    }
    let chat_id = msg.chat.id.to_string();
    let deleted = ctx.api.delete_message(&chat_id, msg.message_id).await;
    if deleted.is_err() && msg.chat.chat_type != "private" {
        "\n⚠️ I couldn't delete your message, so please delete it yourself."
    } else {
        ""
    }
}

/// Answers something in a private chat that no question was waiting for, so that nobody is left
/// wondering. In a group, people talk to each other, so nothing is said there.
pub(crate) async fn answer_stray_message<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    if msg.chat.chat_type != "private" {
        return Ok(());
    }
    let chat_id = msg.chat.id.to_string();
    let answer = match msg.text.as_deref().map(str::trim) {
        Some(text) if text.starts_with('/') => {
            "I don't know that command. /help lists the ones I do."
        }
        // The question promised to delete it, and may have ended since.
        Some(text) if looks_like_paynow(text) => {
            let _ = ctx.api.delete_message(&chat_id, msg.message_id).await;
            "No question was waiting for that number, so I deleted it and saved nothing. Questions end after 15 minutes."
        }
        Some(_) => {
            "I only understand buttons. Tap My Plans to see what you owe, pay, or say you've paid.\nIf you were answering a question, it has ended, so start again."
        }
        None if msg.contact.is_some() => {
            "To add a friend, open your plan, then tap 👥 Members and ➕ Add Member."
        }
        None if !msg.photo.is_empty() || msg.document.is_some() => {
            "Is that a payment screenshot? Tap My Plans, then 📸 Screenshot. If you don't see it, tap I Paid first."
        }
        None => return Ok(()),
    };
    let keyboard = Some(ReplyMarkup::InlineKeyboard(start_navigation_keyboard(true)));
    send_private_reply(ctx, msg.chat.id, true, None, answer, None, keyboard, true).await?;
    Ok(())
}

pub(crate) async fn reply_to_sender<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    user_id: i64,
    text: &str,
) -> Result<(), BotError> {
    let is_private = msg.chat.chat_type == "private";
    send_private_reply(
        ctx,
        msg.chat.id,
        is_private,
        Some(user_id),
        text,
        None,
        None,
        true,
    )
    .await?;
    Ok(())
}

/// Returns why `name` cannot be a plan's name, worded as a question for a better one.
pub(crate) fn plan_name_problem(name: &str) -> Option<String> {
    let chars = name.chars().count();
    if chars == 0 || chars > MAX_PLAN_NAME_CHARS {
        return Some(format!(
            "Enter a plan name (1–{MAX_PLAN_NAME_CHARS} chars, or /cancel)."
        ));
    }
    looks_like_paynow(name).then(|| {
        "That looks like a PayNow number, and everyone in the plan would see it. Reply with a plan name (or /cancel)."
            .to_owned()
    })
}

/// The Back button of a screen that belongs to one plan.
pub(crate) fn back_to_plan_button(plan_id: &str) -> Option<InlineKeyboardButton> {
    callback_button(
        "⬅️ Back",
        &CallbackAction::OpenPlan {
            plan_id: plan_id.to_owned(),
        },
    )
}

pub(crate) fn parse_cadence_value(value: &str) -> Option<Cadence> {
    match value {
        "monthly" => Some(Cadence::Monthly),
        "quarterly" => Some(Cadence::Quarterly),
        "semiannual" => Some(Cadence::Semiannual),
        "yearly" => Some(Cadence::Yearly),
        _ => None,
    }
}

pub(crate) fn callback_button(
    label: impl Into<String>,
    action: &CallbackAction,
) -> Option<InlineKeyboardButton> {
    encode_callback(action)
        .ok()
        .map(|data| InlineKeyboardButton::callback(label, data))
}
