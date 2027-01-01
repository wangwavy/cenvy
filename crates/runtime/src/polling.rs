use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use storage::SqlExecutor;
use telegram_bot::{BotError, TelegramApi, TelegramUpdate};
use tokio::sync::oneshot;

use crate::app::RuntimeApp;
use crate::error::RuntimeError;
use crate::server::{current_unix_secs, run_scheduler_loop};

const POLL_RETRY_BACKOFF: Duration = Duration::from_secs(2);
const ALLOWED_UPDATES: [&str; 2] = ["message", "callback_query"];

/// Summary of a single `getUpdates` long-poll batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollBatchStats {
    pub updates_received: usize,
    pub updates_processed: usize,
    pub updates_failed: usize,
    pub next_offset: i64,
}

/// Returns the 10 Telegram slash commands registered via `setMyCommands`.
pub fn default_bot_commands() -> Value {
    json!([
        { "command": "start", "description": "Start Cenvy or open a private PayNow QR" },
        { "command": "newplan", "description": "Create a recurring PayNow split plan" },
        { "command": "status", "description": "View active plans and balances" },
        { "command": "credit", "description": "Reply to a member to credit a prepayment" },
        { "command": "editplan", "description": "Edit price, pause/resume, or archive a plan" },
        { "command": "snooze", "description": "Snooze your reminders for 48 hours" },
        { "command": "export", "description": "Export chat ledger as CSV" },
        { "command": "forget", "description": "PDPA erasure of your personal data" },
        { "command": "cancel", "description": "Abort an in-progress setup flow" },
        { "command": "help", "description": "Show Cenvy commands and help" }
    ])
}

/// Registers Cenvy's 10 bot commands with Telegram's `setMyCommands` endpoint.
pub async fn register_bot_commands<A: TelegramApi>(api: &A) -> Result<(), RuntimeError> {
    api.raw_call(
        "setMyCommands",
        &json!({ "commands": default_bot_commands() }),
    )
    .await
    .map_err(BotError::from)?;
    Ok(())
}

/// Validates and registers the HTTPS webhook URL and secret token via `setWebhook`.
pub async fn register_webhook<A: TelegramApi>(
    api: &A,
    webhook_url: &str,
    secret_token: &str,
) -> Result<(), RuntimeError> {
    let trimmed_url = webhook_url.trim();
    if !trimmed_url.starts_with("https://") || trimmed_url.len() <= "https://".len() {
        return Err(RuntimeError::Config(
            "webhook URL must start with https://".to_owned(),
        ));
    }
    if secret_token.trim().is_empty() {
        return Err(RuntimeError::Config(
            "webhook secret token must not be empty".to_owned(),
        ));
    }

    api.raw_call(
        "setWebhook",
        &json!({
            "url": trimmed_url,
            "secret_token": secret_token,
            "allowed_updates": ALLOWED_UPDATES
        }),
    )
    .await
    .map_err(BotError::from)?;
    Ok(())
}

/// Fetches a single `getUpdates` batch, dispatches each update, and advances `next_offset` past all updates.
pub async fn poll_updates_once<E, A>(
    app: &RuntimeApp<E, A>,
    offset: i64,
    timeout_secs: u32,
    now_unix_secs: i64,
) -> Result<PollBatchStats, RuntimeError>
where
    E: SqlExecutor,
    A: TelegramApi,
{
    let raw = app
        .api()
        .raw_call(
            "getUpdates",
            &json!({
                "offset": offset,
                "timeout": timeout_secs,
                "allowed_updates": ALLOWED_UPDATES
            }),
        )
        .await
        .map_err(BotError::from)?;

    let updates: Vec<TelegramUpdate> = serde_json::from_value(raw)
        .map_err(|err| RuntimeError::Io(format!("invalid getUpdates response: {err}")))?;

    let updates_received = updates.len();
    let mut updates_processed = 0_usize;
    let mut updates_failed = 0_usize;
    let mut next_offset = offset;

    for update in &updates {
        match app.handle_update(update, now_unix_secs).await {
            Ok(()) => updates_processed += 1,
            Err(err) => {
                updates_failed += 1;
                eprintln!(
                    "[cenvy] failed to handle update {}: {err}",
                    update.update_id
                );
            }
        }
        if let Some(candidate) = update.update_id.checked_add(1) {
            next_offset = next_offset.max(candidate);
        }
    }

    Ok(PollBatchStats {
        updates_received,
        updates_processed,
        updates_failed,
        next_offset,
    })
}

/// Removes any active webhook (best-effort) and runs long-polling plus optional scheduled ticks until shutdown.
pub async fn run_polling_loop<E, A>(
    app: Arc<RuntimeApp<E, A>>,
    timeout_secs: u32,
    cron_interval_secs: u64,
    mut shutdown_rx: oneshot::Receiver<()>,
) -> Result<(), RuntimeError>
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    let _ = app
        .api()
        .raw_call("deleteWebhook", &json!({ "drop_pending_updates": false }))
        .await;

    let (cron_stop_tx, cron_stop_rx) = oneshot::channel::<()>();
    let cron_handle = if cron_interval_secs > 0 {
        let cron_app = Arc::clone(&app);
        Some(tokio::spawn(async move {
            run_scheduler_loop(cron_app, cron_interval_secs, cron_stop_rx).await;
        }))
    } else {
        drop(cron_stop_rx);
        None
    };

    let mut offset = 0_i64;
    loop {
        tokio::select! {
            _ = &mut shutdown_rx => break,
            result = poll_updates_once(&app, offset, timeout_secs, current_unix_secs()) => {
                match result {
                    Ok(stats) => offset = stats.next_offset,
                    Err(err) => {
                        eprintln!("[cenvy] polling batch failed: {err}");
                        tokio::select! {
                            _ = &mut shutdown_rx => break,
                            _ = tokio::time::sleep(POLL_RETRY_BACKOFF) => {}
                        }
                    }
                }
            }
        }
    }

    let _ = cron_stop_tx.send(());
    if let Some(handle) = cron_handle {
        let _ = handle.await;
    }

    Ok(())
}
