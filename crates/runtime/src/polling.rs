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
    poll_updates_once_with_clock(app, offset, timeout_secs, || now_unix_secs).await
}

pub(crate) async fn poll_updates_once_with_clock<E, A, F>(
    app: &RuntimeApp<E, A>,
    offset: i64,
    timeout_secs: u32,
    mut clock: F,
) -> Result<PollBatchStats, RuntimeError>
where
    E: SqlExecutor,
    A: TelegramApi,
    F: FnMut() -> i64,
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

    // Sample the clock only after getUpdates resolves so timestamps reflect delivery time, not poll start.
    let now_unix_secs = clock();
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
            result = poll_updates_once_with_clock(&app, offset, timeout_secs, current_unix_secs) => {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use storage::{CenvyRepository, ProxyCipher, SqlValue, SqliteExecutor, run_migrations};
    use telegram_bot::{
        AnswerCallbackQueryRequest, EditMessageTextRequest, SendDocumentRequest,
        SendMessageRequest, SendPhotoRequest, TelegramApiError, TelegramChat, TelegramMessage,
    };

    use super::*;
    use crate::app::format_utc_rfc3339;
    use crate::config::{DEFAULT_BILLING_HOUR_SGT, DEFAULT_CRON_BATCH_LIMIT};

    struct AdvancingClockApi {
        clock: Arc<AtomicI64>,
        advance_by_secs: i64,
    }

    impl AdvancingClockApi {
        fn fake_message(chat_id: i64) -> TelegramMessage {
            TelegramMessage {
                message_id: 1,
                from: None,
                chat: TelegramChat {
                    id: chat_id,
                    chat_type: "private".to_owned(),
                    title: None,
                    username: None,
                },
                text: None,
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
            }
        }
    }

    impl TelegramApi for AdvancingClockApi {
        async fn send_message(
            &self,
            req: SendMessageRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            let chat_id = req
                .chat_id
                .as_deref()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            Ok(Self::fake_message(chat_id))
        }

        async fn send_photo(
            &self,
            req: SendPhotoRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            let chat_id = req
                .chat_id
                .as_deref()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            Ok(Self::fake_message(chat_id))
        }

        async fn send_document(
            &self,
            req: SendDocumentRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
            Ok(Self::fake_message(chat_id))
        }

        async fn edit_message_text(
            &self,
            req: EditMessageTextRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
            Ok(Self::fake_message(chat_id))
        }

        async fn answer_callback_query(
            &self,
            _req: AnswerCallbackQueryRequest,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }

        async fn delete_message(
            &self,
            _chat_id: &str,
            _message_id: i64,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }

        async fn raw_call(
            &self,
            method: &str,
            _payload: &Value,
        ) -> Result<Value, TelegramApiError> {
            assert_eq!(method, "getUpdates");
            // Simulate a long poll taking 25 seconds before Telegram responds.
            self.clock.fetch_add(self.advance_by_secs, Ordering::SeqCst);
            Ok(json!([
                {
                    "update_id": 500,
                    "message": {
                        "message_id": 1,
                        "from": {
                            "id": 7777,
                            "first_name": "Late",
                            "username": "late_user"
                        },
                        "chat": {
                            "id": 7777,
                            "type": "private",
                            "username": "late_user"
                        },
                        "text": "/start"
                    }
                }
            ]))
        }
    }

    #[tokio::test]
    async fn poll_updates_once_with_clock_reads_clock_after_get_updates_returns() {
        let pre_poll_unix = 1_775_091_600_i64;
        let advance_by_secs = 25_i64;
        let simulated_clock = Arc::new(AtomicI64::new(pre_poll_unix));

        let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
        run_migrations(&sqlite).await.expect("migrations");
        let cipher = ProxyCipher::from_base64_key(&STANDARD.encode([0x42_u8; 32])).expect("cipher");
        let repo = CenvyRepository::new(sqlite, cipher);
        let api = AdvancingClockApi {
            clock: Arc::clone(&simulated_clock),
            advance_by_secs,
        };
        let app = RuntimeApp::new(
            repo,
            api,
            "secret",
            "CenvyBot",
            DEFAULT_CRON_BATCH_LIMIT,
            DEFAULT_BILLING_HOUR_SGT,
        );

        let stats =
            poll_updates_once_with_clock(&app, 0, 30, || simulated_clock.load(Ordering::SeqCst))
                .await
                .expect("poll succeeds");
        assert_eq!(stats.updates_processed, 1);
        assert_eq!(stats.next_offset, 501);

        let row = app
            .repo()
            .executor()
            .query_one(
                "SELECT created_at FROM users WHERE telegram_user_id = ?",
                &[SqlValue::Text("7777".to_owned())],
            )
            .await
            .expect("query created_at")
            .expect("user row stored");
        let created_at = row.get_str(0).expect("created_at text");
        assert_eq!(
            created_at,
            format_utc_rfc3339(pre_poll_unix + advance_by_secs)
        );
        assert_ne!(created_at, format_utc_rfc3339(pre_poll_unix));
    }
}
