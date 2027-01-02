use storage::SqlExecutor;

use crate::add_member::handle_users_shared;
use crate::callbacks_handler::handle_callback_query;
use crate::commands::{handle_command, is_recognized_command};
use crate::context::{BotContext, BotError, IdGenerator, Topic};
use crate::group_events::{handle_my_chat_member, handle_people_joined, handle_person_left};
use crate::proof_flow::handle_proof_photo_upload;
use crate::setup_flow::{answer_stray_message, handle_setup_text_reply};
use crate::telegram_api::{
    AnswerCallbackQueryRequest, TelegramApi, TelegramChat, TelegramUpdate, TelegramUser,
};

/// How long it is enough to have seen someone in a group before writing it down again.
const SEEN_FOR_SECS: i64 = 6 * 60 * 60;

/// Top-level Telegram update router for webhook and polling runtimes.
///
/// Upserts callback query senders (preserving any existing DM opt-in) before dispatching callback
/// handlers. Message senders are NOT upserted unconditionally (PDPA data minimization): only
/// recognized non-`/forget` commands and verified active setup-flow replies persist user metadata.
pub async fn handle_telegram_update<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    update: &TelegramUpdate,
    ctx: &BotContext<'_, E, A, I>,
) -> Result<(), BotError> {
    let tapped = update.callback_query.as_ref();
    let message = update.message.as_ref();
    let topic = message
        .or(tapped.and_then(|cq| cq.message.as_ref()))
        .and_then(|msg| {
            let chat_id = msg.chat.id;
            msg.topic_id().map(|id| Topic { chat_id, id })
        });
    let ctx = &BotContext { topic, ..*ctx };
    if let Some(cq) = &update.callback_query {
        let is_forget_tap = cq
            .data
            .as_deref()
            .is_some_and(|data| data == "nav:forget" || data.starts_with("nav:forget_"));
        if !is_forget_tap && let Err(err) = upsert_sender(ctx, &cq.from).await {
            let _ = ctx
                .api
                .answer_callback_query(AnswerCallbackQueryRequest {
                    callback_query_id: cq.id.clone(),
                    text: Some("Something went wrong. Please try again.".to_string()),
                    show_alert: Some(true),
                })
                .await;
            return Err(err);
        }
        if let Some(msg) = &cq.message
            && msg.chat.chat_type != "private"
            && let Some(title) = msg.chat.title.as_deref()
        {
            let _ = ctx
                .repo
                .backfill_chat_title(&msg.chat.id.to_string(), title, ctx.now_iso)
                .await;
        }
        if !is_forget_tap && let Some(msg) = &cq.message {
            saw_in_group(ctx, &msg.chat, &cq.from).await;
        }
        handle_callback_query(cq, ctx).await?;
        return Ok(());
    }

    if let Some(change) = &update.my_chat_member {
        return handle_my_chat_member(ctx, change).await;
    }

    if let Some(msg) = &update.message {
        if let Some(new_chat_id) = msg.migrate_to_chat_id {
            ctx.repo
                .migrate_chat(
                    &msg.chat.id.to_string(),
                    &new_chat_id.to_string(),
                    ctx.now_iso,
                )
                .await?;
            return Ok(());
        }

        if handle_people_joined(ctx, msg).await? || handle_person_left(ctx, msg).await? {
            return Ok(());
        }

        if let Some(shared) = &msg.users_shared {
            handle_users_shared(ctx, msg, shared).await?;
            return Ok(());
        }

        let has_picture = !msg.photo.is_empty()
            || msg.document.as_ref().is_some_and(|file| {
                let mime_type = file.mime_type.as_deref().unwrap_or_default();
                mime_type.starts_with("image/")
            });
        if has_picture && handle_proof_photo_upload(ctx, msg).await? {
            return Ok(());
        }

        let is_command = msg
            .text
            .as_deref()
            .map(str::trim)
            .is_some_and(|text| text.starts_with('/'));

        let handled = if is_command {
            if msg.chat.chat_type != "private"
                && let Some(title) = msg.chat.title.as_deref()
                && msg
                    .text
                    .as_deref()
                    .is_some_and(|t| is_recognized_command(t, ctx.bot_username))
            {
                let _ = ctx
                    .repo
                    .backfill_chat_title(&msg.chat.id.to_string(), title, ctx.now_iso)
                    .await;
            }
            let handled = handle_command(ctx, msg).await?;
            let is_forget_cmd = msg.text.as_deref().map(str::trim).is_some_and(|t| {
                t.split_whitespace()
                    .next()
                    .and_then(|tok| tok.split('@').next())
                    .is_some_and(|c| c.eq_ignore_ascii_case("/forget"))
            });
            if handled
                && !is_forget_cmd
                && let Some(from) = &msg.from
                && !crate::telegram_api::is_stand_in(from.id)
            {
                saw_in_group(ctx, &msg.chat, from).await;
            }
            handled
        } else {
            handle_setup_text_reply(ctx, msg).await?
        };
        if !handled {
            answer_stray_message(ctx, msg).await?;
        }
    }

    Ok(())
}

/// Notes that someone who just used the bot in a group is in that group. Telegram often refuses to
/// say so itself.
async fn saw_in_group<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat: &TelegramChat,
    user: &TelegramUser,
) {
    if chat.chat_type == "private" {
        return;
    }
    let known_since = ctx.iso_plus_secs(-SEEN_FOR_SECS);
    let (chat_id, user_id) = (chat.id.to_string(), user.id.to_string());
    let _ = ctx
        .repo
        .saw_in_group(&chat_id, &user_id, &known_since, ctx.now_iso)
        .await;
}

pub(crate) async fn upsert_sender<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    user: &TelegramUser,
) -> Result<(), BotError> {
    let user_id = user.id.to_string();
    ctx.repo
        .upsert_user(
            &user_id,
            &user.display_name(),
            user.username.as_deref(),
            None,
            None,
            ctx.now_iso,
        )
        .await?;
    Ok(())
}
