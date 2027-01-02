use std::fmt;

use ledger_core::format_utc_rfc3339;
use storage::{CenvyRepository, SqlExecutor};
use telegram_bot::{
    BotContext, IdGenerator, ScheduledTickOptions, TelegramApi, TelegramUpdate, TickStats,
    handle_telegram_update, run_scheduled_tick,
};

use crate::config::{MAX_BILLING_HOUR_SGT, MAX_CRON_BATCH_LIMIT, MAX_WEBHOOK_BODY_BYTES};
use crate::error::RuntimeError;
use crate::id_gen::SystemIdGenerator;
use crate::logging::log;
use crate::security::verify_webhook_secret;

const JSON_CONTENT_TYPE: &str = "application/json";
const DEFAULT_MAX_ATTEMPTS: u32 = 5;
/// How long a handled `update_id` is remembered. Telegram keeps undelivered updates for 24 hours.
const UPDATE_DEDUPE_TTL_SECS: i64 = 48 * 3_600;

/// Transport-agnostic HTTP response emitted by [`RuntimeApp`] handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

impl HttpResponse {
    pub(crate) fn json(status: u16, body: &'static str) -> Self {
        Self {
            status,
            content_type: JSON_CONTENT_TYPE,
            body: body.to_owned(),
        }
    }
}

/// The bot itself, without the server or the polling loop around it.
pub struct RuntimeApp<E: SqlExecutor, A: TelegramApi, I: IdGenerator = SystemIdGenerator> {
    repo: CenvyRepository<E>,
    api: A,
    ids: I,
    webhook_secret: String,
    bot_username: String,
    cron_batch_limit: usize,
    billing_hour_sgt: u8,
}

impl<E: SqlExecutor, A: TelegramApi, I: IdGenerator> fmt::Debug for RuntimeApp<E, A, I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeApp")
            .field("webhook_secret", &"[REDACTED]")
            .field("bot_username", &self.bot_username)
            .field("cron_batch_limit", &self.cron_batch_limit)
            .field("billing_hour_sgt", &self.billing_hour_sgt)
            .finish_non_exhaustive()
    }
}

impl<E: SqlExecutor, A: TelegramApi> RuntimeApp<E, A, SystemIdGenerator> {
    /// Creates a [`RuntimeApp`] backed by the default [`SystemIdGenerator`].
    pub fn new(
        repo: CenvyRepository<E>,
        api: A,
        webhook_secret: impl Into<String>,
        bot_username: impl Into<String>,
        cron_batch_limit: usize,
        billing_hour_sgt: u8,
    ) -> Self {
        Self::with_id_generator(
            repo,
            api,
            SystemIdGenerator::default(),
            webhook_secret,
            bot_username,
            cron_batch_limit,
            billing_hour_sgt,
        )
    }
}

impl<E: SqlExecutor, A: TelegramApi, I: IdGenerator> RuntimeApp<E, A, I> {
    /// Creates a [`RuntimeApp`] with an explicit [`IdGenerator`] implementation.
    pub fn with_id_generator(
        repo: CenvyRepository<E>,
        api: A,
        ids: I,
        webhook_secret: impl Into<String>,
        bot_username: impl Into<String>,
        cron_batch_limit: usize,
        billing_hour_sgt: u8,
    ) -> Self {
        Self {
            repo,
            api,
            ids,
            webhook_secret: webhook_secret.into(),
            bot_username: bot_username.into(),
            cron_batch_limit: cron_batch_limit.clamp(1, MAX_CRON_BATCH_LIMIT),
            billing_hour_sgt: billing_hour_sgt.min(MAX_BILLING_HOUR_SGT),
        }
    }

    /// Returns a shared reference to the underlying [`CenvyRepository`].
    pub fn repo(&self) -> &CenvyRepository<E> {
        &self.repo
    }

    /// Returns a shared reference to the underlying [`TelegramApi`] client.
    pub fn api(&self) -> &A {
        &self.api
    }

    /// Handles `GET /health` by verifying database connectivity with `SELECT 1`.
    pub async fn handle_health(&self) -> HttpResponse {
        match self.repo.executor().query_one("SELECT 1", &[]).await {
            Ok(_) => HttpResponse::json(200, r#"{"ok":true,"service":"cenvy","db":"ok"}"#),
            Err(_) => HttpResponse::json(503, r#"{"ok":false,"service":"cenvy","db":"error"}"#),
        }
    }

    /// Verifies the `X-Telegram-Bot-Api-Secret-Token` header in constant time.
    pub fn verify_webhook_secret(&self, secret_header: Option<&str>) -> bool {
        verify_webhook_secret(secret_header, &self.webhook_secret)
    }

    /// Handles `POST /webhook` with constant-time secret verification, body size cap, and JSON validation.
    pub async fn handle_webhook(
        &self,
        secret_header: Option<&str>,
        body: &[u8],
        now_unix_secs: i64,
    ) -> HttpResponse {
        if !self.verify_webhook_secret(secret_header) {
            return HttpResponse::json(401, r#"{"ok":false,"error":"unauthorized"}"#);
        }

        self.handle_webhook_verified(body, now_unix_secs).await
    }

    /// Handles a pre-authenticated `POST /webhook` body with size cap and JSON validation.
    pub async fn handle_webhook_verified(&self, body: &[u8], now_unix_secs: i64) -> HttpResponse {
        if body.len() > MAX_WEBHOOK_BODY_BYTES {
            return HttpResponse::json(413, r#"{"ok":false,"error":"payload_too_large"}"#);
        }

        // Parse directly into `TelegramUpdate` in one pass; only on failure check whether the
        // body was valid JSON with an unexpected shape (which Telegram expects us to acknowledge).
        let update = match serde_json::from_slice::<TelegramUpdate>(body) {
            Ok(update) => update,
            Err(_) => {
                if serde_json::from_slice::<serde_json::Value>(body).is_ok() {
                    log("skipped a webhook update with an unexpected shape");
                    return HttpResponse::json(200, r#"{"ok":true}"#);
                }
                return HttpResponse::json(400, r#"{"ok":false,"error":"invalid_json"}"#);
            }
        };

        match self.handle_update(&update, now_unix_secs).await {
            Ok(()) => HttpResponse::json(200, r#"{"ok":true}"#),
            Err(err) => {
                log(format_args!(
                    "failed to handle webhook update {}: {err}",
                    update.update_id
                ));
                HttpResponse::json(500, r#"{"ok":false,"error":"internal_error"}"#)
            }
        }
    }

    /// Dispatches a parsed Telegram update through the transport-agnostic bot router, at most once.
    ///
    /// Telegram delivers an update again after a webhook error, a timeout, or a polling restart.
    /// The `update_id` is claimed before any work starts, so a repeat can never charge, pay, or
    /// message twice.
    pub async fn handle_update(
        &self,
        update: &TelegramUpdate,
        now_unix_secs: i64,
    ) -> Result<(), RuntimeError> {
        if update.message.is_none()
            && update.callback_query.is_none()
            && update.my_chat_member.is_none()
        {
            return Ok(());
        }

        let now_iso = format_utc_rfc3339(now_unix_secs);
        let first_delivery = self
            .repo
            .claim_idempotency_key(
                &format!("upd:{}", update.update_id),
                &format_utc_rfc3339(now_unix_secs.saturating_add(UPDATE_DEDUPE_TTL_SECS)),
                &now_iso,
            )
            .await
            .map_err(RuntimeError::NotStarted)?;
        if !first_delivery {
            return Ok(());
        }

        let ctx = BotContext {
            topic: None,
            repo: &self.repo,
            api: &self.api,
            ids: &self.ids,
            bot_username: &self.bot_username,
            now_unix_secs,
            now_iso: &now_iso,
        };

        handle_telegram_update(update, &ctx)
            .await
            .map_err(RuntimeError::from)
    }

    /// Executes a single idempotent billing, reminder, and bounded outbox drain tick.
    pub async fn handle_scheduled(&self, now_unix_secs: i64) -> Result<TickStats, RuntimeError> {
        let now_iso = format_utc_rfc3339(now_unix_secs);
        let ctx = BotContext {
            topic: None,
            repo: &self.repo,
            api: &self.api,
            ids: &self.ids,
            bot_username: &self.bot_username,
            now_unix_secs,
            now_iso: &now_iso,
        };

        run_scheduled_tick(
            &ctx,
            ScheduledTickOptions {
                billing_hour_sgt: self.billing_hour_sgt,
                max_batch: self.cron_batch_limit,
                max_attempts: DEFAULT_MAX_ATTEMPTS,
            },
        )
        .await
        .map_err(RuntimeError::from)
    }
}
