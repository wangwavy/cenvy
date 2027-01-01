use storage::SqlExecutor;

use crate::callbacks_handler::handle_callback_query;
use crate::commands::handle_command;
use crate::context::{BotContext, BotError, IdGenerator};
use crate::setup_flow::handle_setup_text_reply;
use crate::telegram_api::{TelegramApi, TelegramUpdate, TelegramUser};

/// Top-level Telegram update router for webhook and polling runtimes.
///
/// Always upserts the sender with `dm_enabled: None` (preserving any existing DM opt-in) before
/// dispatching callback queries, slash commands, or active setup-flow text replies.
pub async fn handle_telegram_update<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    update: &TelegramUpdate,
    ctx: &BotContext<'_, E, A, I>,
) -> Result<(), BotError> {
    if let Some(cq) = &update.callback_query {
        upsert_sender(ctx, &cq.from).await?;
        handle_callback_query(cq, ctx).await?;
        return Ok(());
    }

    if let Some(msg) = &update.message {
        if let Some(from) = &msg.from {
            upsert_sender(ctx, from).await?;
        }

        let is_command = msg
            .text
            .as_deref()
            .map(str::trim)
            .is_some_and(|text| text.starts_with('/'));

        if is_command {
            handle_command(ctx, msg).await?;
        } else {
            handle_setup_text_reply(ctx, msg).await?;
        }
    }

    Ok(())
}

async fn upsert_sender<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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
