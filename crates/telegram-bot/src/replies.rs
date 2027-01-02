//! Answering a person: in place, in private where the group need not see it, or as a question.

use storage::SqlExecutor;

use crate::context::{BotContext, BotError, IdGenerator};
use crate::outgoing::{has_dms, note_if_blocked};
use crate::telegram_api::{
    AnswerCallbackQueryRequest, EditMessageTextRequest, EphemeralMessageParameters, ForceReply,
    InlineKeyboardMarkup, LinkPreviewOptions, ReplyMarkup, SendMessageRequest, TelegramApi,
    TelegramApiError, TelegramMessage,
};

/// Sends a reply privately to `caller_user_id` when in a group chat.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_private_reply<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private_chat: bool,
    caller_user_id: Option<i64>,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
    allow_dm_fallback: bool,
) -> Result<TelegramMessage, BotError> {
    send_private_reply_for_callback(
        ctx,
        chat_id,
        is_private_chat,
        caller_user_id,
        None,
        text,
        reply_to_message_id,
        reply_markup,
        allow_dm_fallback,
    )
    .await
}

/// Sends a reply that only `caller_user_id` should read.
///
/// In a group it is shown to them alone, right there. If Telegram refuses that, it goes to their
/// DMs when `allow_dm_fallback` is set and they have DMs, and otherwise to the group, so that they
/// are never left without an answer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_private_reply_for_callback<
    E: SqlExecutor,
    A: TelegramApi,
    I: IdGenerator,
>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private_chat: bool,
    caller_user_id: Option<i64>,
    callback_query_id: Option<&str>,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
    allow_dm_fallback: bool,
) -> Result<TelegramMessage, BotError> {
    let message = SendMessageRequest {
        reply_to_message_id,
        reply_markup,
        ..SendMessageRequest::html(chat_id.to_string(), text)
    };
    let Some(uid) = caller_user_id.filter(|_| !is_private_chat) else {
        return Ok(ctx.send_message(message).await?);
    };

    // An answer to a tap names the tap, which says where and who. Any other names both.
    let is_tap = callback_query_id.is_some();
    let for_them_alone = SendMessageRequest {
        chat_id: message.chat_id.clone().filter(|_| !is_tap),
        reply_to_message_id: None,
        ephemeral: Some(EphemeralMessageParameters {
            receiver_user_id: (!is_tap).then_some(uid),
            callback_query_id: callback_query_id.map(str::to_owned),
            replace_callback_query_message: None,
        }),
        ..message.clone()
    };
    if let Ok(sent) = ctx.send_message(for_them_alone).await {
        return Ok(sent);
    }

    let uid = uid.to_string();
    if allow_dm_fallback && has_dms(ctx, &uid).await {
        let dm = SendMessageRequest {
            chat_id: Some(uid.clone()),
            reply_to_message_id: None,
            ..message.clone()
        };
        let sent = ctx.send_message(dm).await;
        note_if_blocked(ctx, &uid, sent.as_ref().err()).await;
        if let Ok(sent) = sent {
            return Ok(sent);
        }
    }
    Ok(ctx.send_message(message).await?)
}

pub(crate) async fn send_html<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
) -> Result<TelegramMessage, BotError> {
    let message = SendMessageRequest {
        reply_to_message_id,
        reply_markup,
        ..SendMessageRequest::html(chat_id, text)
    };
    Ok(ctx.send_message(message).await?)
}

pub(crate) async fn send_force_reply_prompt<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    text: &str,
    reply_to_message_id: Option<i64>,
) -> Result<TelegramMessage, BotError> {
    let markup = Some(force_reply());
    send_html(ctx, &chat_id.to_string(), text, reply_to_message_id, markup).await
}

pub(crate) fn force_reply() -> ReplyMarkup {
    ReplyMarkup::ForceReply(ForceReply {
        force_reply: true,
        selective: true,
    })
}

pub(crate) fn dm_edit_message_id(msg: &TelegramMessage) -> Option<i64> {
    (msg.chat.chat_type == "private" && msg.message_id > 0 && msg.photo.is_empty())
        .then_some(msg.message_id)
}

fn is_message_not_modified(err: &TelegramApiError) -> bool {
    err.description
        .to_ascii_lowercase()
        .contains("message is not modified")
}

/// Replaces a message, or sends a new one that only `caller_user_id` should read. Returns the
/// [`screen_id`] of the message that shows the text now.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn edit_or_send_private<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller_user_id: i64,
    callback_query_id: Option<&str>,
    message_id: i64,
    text: String,
    reply_markup: Option<InlineKeyboardMarkup>,
) -> Result<Option<i64>, BotError> {
    if message_id > 0 {
        match ctx
            .api
            .edit_message_text(EditMessageTextRequest {
                chat_id: chat_id.to_string(),
                message_id,
                text: text.clone(),
                parse_mode: Some("HTML"),
                reply_markup: reply_markup.clone(),
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await
        {
            Ok(_) => return Ok(Some(message_id)),
            Err(ref err) if is_message_not_modified(err) => return Ok(Some(message_id)),
            Err(_) => {}
        }
    }

    let sent = send_private_reply_for_callback(
        ctx,
        chat_id,
        is_private,
        Some(caller_user_id),
        callback_query_id,
        &text,
        None,
        reply_markup.map(ReplyMarkup::InlineKeyboard),
        true,
    )
    .await?;

    Ok(screen_id(&sent))
}

pub(crate) async fn edit_or_send<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    message_id: i64,
    text: String,
    reply_markup: Option<InlineKeyboardMarkup>,
) -> Result<(), BotError> {
    let edit_res = ctx
        .api
        .edit_message_text(EditMessageTextRequest {
            chat_id: chat_id.to_owned(),
            message_id,
            text: text.clone(),
            parse_mode: Some("HTML"),
            reply_markup: reply_markup.clone(),
            link_preview_options: Some(LinkPreviewOptions::disabled()),
        })
        .await;

    match edit_res {
        Ok(_) => Ok(()),
        Err(ref err) if is_message_not_modified(err) => Ok(()),
        Err(_) => {
            let markup = reply_markup.map(ReplyMarkup::InlineKeyboard);
            send_html(ctx, chat_id, &text, None, markup).await?;
            Ok(())
        }
    }
}

pub(crate) fn message_id_opt(msg: &TelegramMessage) -> Option<i64> {
    (msg.message_id > 0).then_some(msg.message_id)
}

/// Tells one message from another, also those that only one person in a group can see.
pub(crate) fn screen_id(msg: &TelegramMessage) -> Option<i64> {
    message_id_opt(msg).or(msg.ephemeral_message_id)
}

/// Answers a button tap.
///
/// The toast is best effort: Telegram refuses it once the tap is about 15 seconds old, and by then
/// the ledger may already have changed, so a refusal must not stop the messages that follow.
pub(crate) async fn answer_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    callback_query_id: &str,
    text: &str,
    show_alert: bool,
    answered: &mut bool,
) -> Result<(), BotError> {
    *answered = true;
    let bounded = (!text.is_empty()).then(|| truncate_utf16(text, 200));
    let _ = ctx
        .api
        .answer_callback_query(AnswerCallbackQueryRequest {
            callback_query_id: callback_query_id.to_owned(),
            // Moving between screens needs no pop-up, so those taps pass an empty text.
            text: bounded,
            show_alert: Some(show_alert),
        })
        .await;
    Ok(())
}

/// Truncates `text` so it never exceeds `max_units` UTF-16 code units (Telegram's toast limit).
fn truncate_utf16(text: &str, max_units: usize) -> String {
    if text.encode_utf16().count() <= max_units {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut units = 0usize;
    let limit = max_units.saturating_sub(1);
    for ch in text.chars() {
        let len = ch.len_utf16();
        if units + len > limit {
            break;
        }
        out.push(ch);
        units += len;
    }
    out.push('…');
    out
}
