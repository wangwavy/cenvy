//! Plain messages the bot sends on its own, as opposed to replies to a tap or a command.

use storage::{PlanRecord, SqlExecutor};

use crate::context::{BotContext, IdGenerator};
use crate::telegram_api::{
    InlineKeyboardMarkup, ReplyMarkup, SendMessageRequest, TelegramApi, TelegramApiError,
    TelegramMessage,
};

/// How many calls to Telegram may run side by side. Its limit is about 30 messages a second.
pub(crate) const CALLS_AT_ONCE: usize = 10;

/// Sends an HTML message to a chat.
///
/// If the group has become a supergroup and the bot missed the notice, its plans are moved to the
/// new chat ID and the message goes there.
pub(crate) async fn send_to_chat<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    text: String,
    keyboard: Option<InlineKeyboardMarkup>,
) -> Result<TelegramMessage, TelegramApiError> {
    let request = SendMessageRequest {
        reply_markup: keyboard.map(ReplyMarkup::InlineKeyboard),
        ..SendMessageRequest::html(chat_id, text)
    };
    send_and_follow_group(ctx, chat_id, request).await
}

/// Sends an HTML message to the chat a plan lives in, and in a group to the plan's own topic.
pub(crate) async fn send_to_plan_chat<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    text: String,
    keyboard: Option<InlineKeyboardMarkup>,
) -> Result<TelegramMessage, TelegramApiError> {
    let plan = &plan_record.plan;
    let mut request = SendMessageRequest {
        reply_markup: keyboard.map(ReplyMarkup::InlineKeyboard),
        message_thread_id: plan_record.topic_id,
        ..SendMessageRequest::html(plan.chat_id.as_str(), text)
    };
    let sent = send_and_follow_group_explicit(ctx, &plan.chat_id, request.clone()).await;
    if sent.is_ok() && plan.chat_id.starts_with('-') {
        // The bot may not have been able to write here before. Telegram doesn't say when it can.
        let now = ctx.now_iso;
        let _ = ctx.repo.set_group_closed(&plan.chat_id, false, now).await;
    }
    let Some(topic_id) = plan_record.topic_id else {
        return sent;
    };
    if !sent.as_ref().is_err_and(TelegramApiError::is_topic_gone) {
        return sent;
    }
    // The topic was deleted or closed, so the plan goes on in the group's main chat.
    let _ = ctx.repo.leave_plan_topic(&plan.id, topic_id).await;
    request.message_thread_id = None;
    let fallback = send_and_follow_group_explicit(ctx, &plan.chat_id, request).await;
    if fallback.is_ok() && plan.chat_id.starts_with('-') {
        let _ = ctx
            .repo
            .set_group_closed(&plan.chat_id, false, ctx.now_iso)
            .await;
    }
    fallback
}

/// Sends a message using `request.message_thread_id` authoritatively (never overridden by
/// `ctx.topic`), while still following Telegram supergroup migrations.
async fn send_and_follow_group_explicit<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    mut request: SendMessageRequest,
) -> Result<TelegramMessage, TelegramApiError> {
    match ctx.api.send_message(request.clone()).await {
        Err(TelegramApiError {
            migrate_to_chat_id: Some(new_chat_id),
            ..
        }) => {
            let new_chat_id = new_chat_id.to_string();
            let moved = ctx
                .repo
                .migrate_chat(chat_id, &new_chat_id, ctx.now_iso)
                .await;
            if let Err(err) = moved {
                return Err(TelegramApiError {
                    status_code: 400,
                    description: format!("could not move plans to the new group: {err}"),
                    retry_after_sec: None,
                    migrate_to_chat_id: None,
                });
            }
            request.chat_id = Some(new_chat_id);
            ctx.api.send_message(request).await
        }
        result => result,
    }
}

async fn send_and_follow_group<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    mut request: SendMessageRequest,
) -> Result<TelegramMessage, TelegramApiError> {
    match ctx.send_message(request.clone()).await {
        Err(TelegramApiError {
            migrate_to_chat_id: Some(new_chat_id),
            ..
        }) => {
            let new_chat_id = new_chat_id.to_string();
            let moved = ctx
                .repo
                .migrate_chat(chat_id, &new_chat_id, ctx.now_iso)
                .await;
            if let Err(err) = moved {
                return Err(TelegramApiError {
                    status_code: 400,
                    description: format!("could not move plans to the new group: {err}"),
                    retry_after_sec: None,
                    migrate_to_chat_id: None,
                });
            }
            request.chat_id = Some(new_chat_id);
            ctx.send_message(request).await
        }
        result => result,
    }
}

/// Sends a private message, and turns a person's DMs off if they have blocked the bot.
pub(crate) async fn send_dm<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    user_id: &str,
    text: String,
    keyboard: Option<InlineKeyboardMarkup>,
) -> Result<(), TelegramApiError> {
    let sent = send_to_chat(ctx, user_id, text, keyboard).await;
    note_if_blocked(ctx, user_id, sent.as_ref().err()).await;
    sent.map(|_| ())
}

/// Turns a person's DMs off when a private send failed because it can't reach them any more.
pub(crate) async fn note_if_blocked<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    user_id: &str,
    err: Option<&TelegramApiError>,
) {
    if err.is_some_and(TelegramApiError::is_person_gone) {
        let _ = ctx
            .repo
            .set_user_dm_enabled(user_id, false, ctx.now_iso)
            .await;
    }
}

pub(crate) async fn has_dms<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    user_id: &str,
) -> bool {
    matches!(ctx.repo.get_user(user_id).await, Ok(Some(user)) if user.dm_enabled)
}

/// Tells the host something about their plan, if they get DMs.
pub(crate) async fn tell_host<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    text: String,
) {
    let host = &plan_record.plan.host_user_id;
    if has_dms(ctx, host).await {
        let _ = send_dm(ctx, host, text, None).await;
    }
}
