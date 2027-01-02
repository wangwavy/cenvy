use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use serde_json::{Value, json};
use storage::SqlExecutor;
use telegram_bot::{BotError, TelegramApi, TelegramUpdate};
use tokio::sync::oneshot::{self, error::TryRecvError};

use crate::app::RuntimeApp;
use crate::error::RuntimeError;
use crate::logging::log;
use crate::server::{SHUTDOWN_CRON_TIMEOUT, current_unix_secs, run_scheduler_loop};
use crate::telegram_setup::resolve_bot_username;

const POLL_RETRY_BASE_BACKOFF: Duration = Duration::from_secs(2);
const POLL_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(30);
pub(crate) const ALLOWED_UPDATES: [&str; 3] = ["message", "callback_query", "my_chat_member"];

/// Summary of a single `getUpdates` long-poll batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollBatchStats {
    pub updates_received: usize,
    pub updates_processed: usize,
    pub updates_failed: usize,
    pub next_offset: i64,
}

/// Fetches a single `getUpdates` batch, dispatches each update, and advances `next_offset` past
/// all of them, including any that fail or cannot be read.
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

async fn fetch_updates<A: TelegramApi>(
    api: &A,
    offset: i64,
    timeout_secs: u32,
) -> Result<Vec<Value>, RuntimeError> {
    let raw = api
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

    serde_json::from_value(raw)
        .map_err(|err| RuntimeError::Io(format!("invalid getUpdates response: {err}")))
}

async fn process_updates_batch<E, A>(
    app: &RuntimeApp<E, A>,
    offset: i64,
    updates: Vec<Value>,
    now_unix_secs: i64,
    mut should_stop: impl FnMut() -> bool,
) -> (PollBatchStats, bool)
where
    E: SqlExecutor,
    A: TelegramApi,
{
    let updates_received = updates.len();
    let mut updates_processed = 0_usize;
    let mut updates_failed = 0_usize;
    let mut next_offset = offset;
    let mut not_started = false;

    // Updates are decoded one by one so a single unreadable one cannot block the whole queue.
    for raw in updates {
        // Telegram sends what is left again after the restart.
        if should_stop() {
            break;
        }
        let update_id = raw.get("update_id").and_then(Value::as_i64);
        let result = match serde_json::from_value::<TelegramUpdate>(raw) {
            Ok(update) => catch_panic(app.handle_update(&update, now_unix_secs)).await,
            // The decode error can quote the message text, so it stays out of the log.
            Err(_) => Err(RuntimeError::Io("unexpected shape".to_owned())),
        };
        match result {
            Ok(()) => updates_processed += 1,
            // Nothing has been done for this update yet, so it has to come again.
            Err(RuntimeError::NotStarted(err)) => {
                updates_failed += 1;
                not_started = true;
                log(format_args!(
                    "could not take on an update, trying it again: {err}"
                ));
                break;
            }
            Err(err) => {
                updates_failed += 1;
                log(format_args!(
                    "failed to handle update {}: {err}",
                    update_id.unwrap_or_default()
                ));
            }
        }
        if let Some(candidate) = update_id.and_then(|id| id.checked_add(1)) {
            // This can be lower than before: after a week without updates, Telegram starts their
            // IDs again at a random number.
            next_offset = candidate;
        }
    }

    (
        PollBatchStats {
            updates_received,
            updates_processed,
            updates_failed,
            next_offset,
        },
        not_started,
    )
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
    let updates = fetch_updates(app.api(), offset, timeout_secs).await?;
    // Sample the clock only after getUpdates resolves so timestamps reflect delivery time, not poll start.
    let now_unix_secs = clock();
    let (stats, _) = process_updates_batch(app, offset, updates, now_unix_secs, || false).await;
    Ok(stats)
}

/// Runs `work`, and turns a panic in it into an error so that one update cannot stop the bot.
async fn catch_panic(
    work: impl Future<Output = Result<(), RuntimeError>>,
) -> Result<(), RuntimeError> {
    let mut work = pin!(work);
    poll_fn(|cx| {
        let polled = catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(cx)));
        polled.unwrap_or_else(|_| {
            Poll::Ready(Err(RuntimeError::Io("stopped unexpectedly".to_owned())))
        })
    })
    .await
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
    tokio::select! {
        biased;
        _ = &mut shutdown_rx => return Ok(()),
        () = remove_webhook(app.api()) => {}
    }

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
    let mut retry_backoff = POLL_RETRY_BASE_BACKOFF;
    loop {
        let fetch_result = tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            result = fetch_updates(app.api(), offset, timeout_secs) => result,
        };

        match fetch_result {
            Ok(updates) => {
                let mut stopping = false;
                let should_stop = || {
                    stopping = !matches!(shutdown_rx.try_recv(), Err(TryRecvError::Empty));
                    stopping
                };
                let now = current_unix_secs();
                let (stats, not_started) =
                    process_updates_batch(&app, offset, updates, now, should_stop).await;
                offset = stats.next_offset;
                if stopping {
                    break;
                }
                if !not_started {
                    retry_backoff = POLL_RETRY_BASE_BACKOFF;
                    continue;
                }
                // The database is not taking writes. Give it a moment.
                let wait = retry_backoff;
                retry_backoff = next_retry_backoff(retry_backoff);
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            Err(err) => {
                let sleep_dur = poll_error_sleep(&err, retry_backoff);
                retry_backoff = next_retry_backoff(retry_backoff);
                log(format_args!(
                    "polling batch failed (retrying in {}s): {err}",
                    sleep_dur.as_secs()
                ));
                let is_conflict = is_conflict(&err);
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    () = async {
                        if is_conflict {
                            log("another copy of this bot is running, or a webhook was set. Removing the webhook.");
                            remove_webhook(app.api()).await;
                        }
                        tokio::time::sleep(sleep_dur).await;
                    } => {}
                }
            }
        }
    }

    let _ = cron_stop_tx.send(());
    if let Some(mut handle) = cron_handle
        && tokio::time::timeout(SHUTDOWN_CRON_TIMEOUT, &mut handle)
            .await
            .is_err()
    {
        handle.abort();
    }

    Ok(())
}

/// Finds out what the bot is called, trying again for as long as Telegram can't be reached and no
/// name is `configured`. A PC is often online only some time after it starts.
pub async fn wait_for_bot_username<A: TelegramApi>(
    api: &A,
    configured: Option<&str>,
) -> Result<String, RuntimeError> {
    let mut backoff = POLL_RETRY_BASE_BACKOFF;
    loop {
        match resolve_bot_username(api, configured).await {
            Err(RuntimeError::Io(err)) => {
                log(format_args!(
                    "{err} Trying again in {}s.",
                    backoff.as_secs()
                ));
                tokio::time::sleep(backoff).await;
                backoff = next_retry_backoff(backoff);
            }
            settled => return settled,
        }
    }
}

/// Polling only works without a webhook.
async fn remove_webhook<A: TelegramApi>(api: &A) {
    let payload = json!({ "drop_pending_updates": false });
    if let Err(err) = api.raw_call("deleteWebhook", &payload).await {
        log(format_args!(
            "deleteWebhook warning: status={}",
            err.status_code
        ));
    }
}

fn is_conflict(err: &RuntimeError) -> bool {
    matches!(err, RuntimeError::Bot(BotError::Telegram(err)) if err.status_code == 409)
}

fn next_retry_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(POLL_RETRY_MAX_BACKOFF)
}

fn poll_error_sleep(err: &RuntimeError, backoff: Duration) -> Duration {
    match err {
        RuntimeError::Bot(BotError::Telegram(api_err)) if api_err.is_rate_limited() => {
            if let Some(secs) = api_err.retry_after_sec {
                return Duration::from_secs(secs.max(1));
            }
            backoff
        }
        _ => backoff,
    }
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
        SendMessageRequest, SendPhotoFileIdRequest, SendPhotoRequest, TelegramApiError,
        TelegramChat, TelegramMessage,
    };

    use super::*;
    use crate::config::{DEFAULT_BILLING_HOUR_SGT, DEFAULT_CRON_BATCH_LIMIT};
    use ledger_core::format_utc_rfc3339;

    struct AdvancingClockApi {
        clock: Arc<AtomicI64>,
        advance_by_secs: i64,
    }

    impl AdvancingClockApi {
        fn fake_message(chat_id: i64) -> TelegramMessage {
            TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: 1,
                ephemeral_message_id: None,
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
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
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

        async fn send_photo_file_id(
            &self,
            req: SendPhotoFileIdRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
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

    #[test]
    fn poll_retry_backoff_caps_at_30s_and_honors_429_retry_after() {
        let mut backoff = POLL_RETRY_BASE_BACKOFF;
        assert_eq!(backoff, Duration::from_secs(2));
        backoff = next_retry_backoff(backoff);
        assert_eq!(backoff, Duration::from_secs(4));
        backoff = next_retry_backoff(backoff);
        assert_eq!(backoff, Duration::from_secs(8));
        backoff = next_retry_backoff(backoff);
        assert_eq!(backoff, Duration::from_secs(16));
        backoff = next_retry_backoff(backoff);
        assert_eq!(backoff, Duration::from_secs(30));
        backoff = next_retry_backoff(backoff);
        assert_eq!(backoff, Duration::from_secs(30));

        let rate_limited = RuntimeError::Bot(BotError::Telegram(TelegramApiError {
            status_code: 429,
            description: "Too Many Requests".to_owned(),
            retry_after_sec: Some(12),
            migrate_to_chat_id: None,
        }));
        assert_eq!(
            poll_error_sleep(&rate_limited, Duration::from_secs(4)),
            Duration::from_secs(12)
        );

        let rate_limited_zero = RuntimeError::Bot(BotError::Telegram(TelegramApiError {
            status_code: 429,
            description: "Too Many Requests".to_owned(),
            retry_after_sec: Some(0),
            migrate_to_chat_id: None,
        }));
        assert_eq!(
            poll_error_sleep(&rate_limited_zero, Duration::from_secs(4)),
            Duration::from_secs(1)
        );

        let server_err = RuntimeError::Bot(BotError::Telegram(TelegramApiError {
            status_code: 500,
            description: "Internal Server Error".to_owned(),
            retry_after_sec: Some(99),
            migrate_to_chat_id: None,
        }));
        assert_eq!(
            poll_error_sleep(&server_err, Duration::from_secs(4)),
            Duration::from_secs(4)
        );
    }
}
