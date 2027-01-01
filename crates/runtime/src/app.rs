use std::fmt;

use storage::{CenvyRepository, SqlExecutor};
use telegram_bot::{
    BotContext, IdGenerator, ScheduledTickOptions, TelegramApi, TelegramUpdate, TickStats,
    handle_telegram_update, run_scheduled_tick,
};

use crate::config::{
    MAX_BILLING_HOUR_SGT, MAX_CRON_BATCH_LIMIT, MAX_WEBHOOK_BODY_BYTES, normalize_bot_username,
};
use crate::error::RuntimeError;
use crate::id_gen::SystemIdGenerator;
use crate::security::verify_webhook_secret;

const JSON_CONTENT_TYPE: &str = "application/json";
const DEFAULT_MAX_ATTEMPTS: u32 = 5;

const MIN_UNIX_SECS: i64 = 0;
/// `9999-12-31T23:59:59Z` (largest UTC timestamp whose year fits in 4 digits).
const MAX_UTC_UNIX_SECS: i64 = 253_402_300_799;
const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_HOUR: i64 = 3_600;
const SECS_PER_MINUTE: i64 = 60;
const UNIX_TO_CIVIL_EPOCH_DAYS: i64 = 719_468;
const DAYS_PER_ERA: i64 = 146_097;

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

/// Transport-agnostic application core shared by the native `axum` server and future `wasm32` Worker.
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
        let raw_username = bot_username.into();
        Self {
            repo,
            api,
            ids,
            webhook_secret: webhook_secret.into(),
            bot_username: normalize_bot_username(Some(&raw_username)),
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

        let update: TelegramUpdate = match serde_json::from_slice(body) {
            Ok(update) => update,
            Err(_) => return HttpResponse::json(400, r#"{"ok":false,"error":"invalid_json"}"#),
        };

        match self.handle_update(&update, now_unix_secs).await {
            Ok(()) => HttpResponse::json(200, r#"{"ok":true}"#),
            Err(_) => {
                eprintln!("[cenvy] webhook update failed with internal error");
                HttpResponse::json(500, r#"{"ok":false,"error":"internal_error"}"#)
            }
        }
    }

    /// Dispatches a parsed Telegram update through the transport-agnostic bot router.
    pub async fn handle_update(
        &self,
        update: &TelegramUpdate,
        now_unix_secs: i64,
    ) -> Result<(), RuntimeError> {
        let now_iso = format_utc_rfc3339(now_unix_secs);
        let ctx = BotContext {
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

/// Pure-Rust UTC RFC-3339 formatter (`YYYY-MM-DDTHH:MM:SSZ`) from Unix seconds clamped to `1970..=9999`.
pub(crate) fn format_utc_rfc3339(unix_secs: i64) -> String {
    let ts = unix_secs.clamp(MIN_UNIX_SECS, MAX_UTC_UNIX_SECS);
    let days = ts.div_euclid(SECS_PER_DAY);
    let secs_in_day = ts.rem_euclid(SECS_PER_DAY);
    let hour = secs_in_day / SECS_PER_HOUR;
    let minute = (secs_in_day % SECS_PER_HOUR) / SECS_PER_MINUTE;
    let second = secs_in_day % SECS_PER_MINUTE;

    // Howard Hinnant's O(1) Gregorian civil_from_days relative to 1970-01-01.
    let z = days + UNIX_TO_CIVIL_EPOCH_DAYS;
    let era = z.div_euclid(DAYS_PER_ERA);
    let doe = z.rem_euclid(DAYS_PER_ERA);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_utc_rfc3339_handles_epoch_leap_day_and_bounds() {
        assert_eq!(format_utc_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(1_709_208_345), "2024-02-29T12:05:45Z");
        assert_eq!(format_utc_rfc3339(1_775_091_600), "2026-04-02T01:00:00Z");
        assert_eq!(format_utc_rfc3339(i64::MIN), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(i64::MAX), "9999-12-31T23:59:59Z");
    }
}
