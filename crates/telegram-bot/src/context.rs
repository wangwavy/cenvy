use std::error::Error;
use std::fmt;

use ledger_core::{CivilDate, LedgerError, format_utc_rfc3339, sgt_date_and_hour_from_unix_secs};
use paynow_qr::PayNowError;
use storage::{ActivityLogInput, CenvyRepository, MaybeSend, MaybeSync, SqlExecutor, StorageError};

use crate::telegram_api::{
    SendDocumentRequest, SendMessageRequest, SendPhotoRequest, TelegramApi, TelegramApiError,
    TelegramMessage,
};

const MIN_UNIX_SECS: i64 = 0;
/// `9999-12-31T15:59:59Z` = `9999-12-31T23:59:59+08:00` (largest timestamp whose SGT date fits in `CivilDate`).
const MAX_SGT_UNIX_SECS: i64 = 253_402_271_999;

/// Makes the IDs of new plans, payments and bills.
pub trait IdGenerator: MaybeSend + MaybeSync {
    /// Generates a new identifier prefixed with `prefix` (e.g., `"pln"`, `"led"`, `"clm"`).
    fn next_id(&self, prefix: &str) -> String;
}

/// A forum topic in a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Topic {
    pub chat_id: i64,
    pub id: i64,
}

/// Shared execution context passed to bot command, setup-flow, and callback handlers.
pub struct BotContext<'a, E: SqlExecutor, A: TelegramApi, I: IdGenerator> {
    pub repo: &'a CenvyRepository<E>,
    pub api: &'a A,
    pub ids: &'a I,
    pub bot_username: &'a str,
    pub now_unix_secs: i64,
    pub now_iso: &'a str,
    /// Where the update being handled comes from, so that answers go to the same topic.
    pub topic: Option<Topic>,
}

impl<E: SqlExecutor, A: TelegramApi, I: IdGenerator> BotContext<'_, E, A, I> {
    /// Returns the current `Asia/Singapore` (UTC+8) civil date derived from `now_unix_secs`.
    pub fn today_sgt(&self) -> CivilDate {
        let clamped = self.now_unix_secs.clamp(MIN_UNIX_SECS, MAX_SGT_UNIX_SECS);
        match sgt_date_and_hour_from_unix_secs(clamped) {
            Ok((date, _)) => date,
            Err(_) => unreachable!("clamped unix_secs is guaranteed within 1970..=9999 SGT"),
        }
    }

    fn topic_in(&self, chat_id: Option<&str>) -> Option<i64> {
        let topic = self.topic?;
        (chat_id == Some(topic.chat_id.to_string().as_str())).then_some(topic.id)
    }

    /// Sends a message, to the topic this update came from if it goes to that group.
    pub(crate) async fn send_message(
        &self,
        mut req: SendMessageRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let topic = self.topic_in(req.chat_id.as_deref());
        req.message_thread_id = req.message_thread_id.or(topic);
        self.api.send_message(req).await
    }

    /// Sends a picture, like [`Self::send_message`].
    pub(crate) async fn send_photo(
        &self,
        mut req: SendPhotoRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        req.message_thread_id = self.topic_in(req.chat_id.as_deref());
        self.api.send_photo(req).await
    }

    /// Sends a file, like [`Self::send_message`].
    pub(crate) async fn send_document(
        &self,
        mut req: SendDocumentRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        req.message_thread_id = self.topic_in(Some(&req.chat_id));
        self.api.send_document(req).await
    }

    /// Formats `(now_unix_secs + delta_secs)` as a UTC RFC-3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
    pub fn iso_plus_secs(&self, delta_secs: i64) -> String {
        format_utc_rfc3339(self.now_unix_secs.saturating_add(delta_secs))
    }
}

/// Best-effort bounded activity logger for plan lifecycle events.
///
/// PDPA hygiene: never pass raw display names, usernames, or PayNow proxies in `detail` —
/// store only Telegram user IDs in `actor_user_id`/`target_user_id` and non-PII labels in `detail`.
pub(crate) async fn log_plan_activity<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    event_type: &str,
    actor_user_id: Option<&str>,
    target_user_id: Option<&str>,
    amount_cents: Option<i64>,
    detail: Option<String>,
) {
    let _ = ctx
        .repo
        .record_activity(&ActivityLogInput {
            id: ctx.ids.next_id("act"),
            plan_id: plan_id.to_owned(),
            event_type: event_type.to_owned(),
            actor_user_id: actor_user_id.map(str::to_owned),
            target_user_id: target_user_id.map(str::to_owned),
            amount_cents,
            detail,
            created_at: ctx.now_iso.to_owned(),
        })
        .await;
}

/// Unified error type returned by bot handlers.
#[derive(Debug)]
pub enum BotError {
    Storage(StorageError),
    Telegram(TelegramApiError),
    Ledger(LedgerError),
    PayNow(PayNowError),
    Serialization(serde_json::Error),
}

impl fmt::Display for BotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(err) => write!(f, "storage error: {err}"),
            Self::Telegram(err) => write!(f, "telegram error: {err}"),
            Self::Ledger(err) => write!(f, "ledger error: {err}"),
            Self::PayNow(err) => write!(f, "paynow error: {err}"),
            Self::Serialization(err) => write!(f, "serialization error: {err}"),
        }
    }
}

impl Error for BotError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage(err) => Some(err),
            Self::Telegram(err) => Some(err),
            Self::Ledger(err) => Some(err),
            Self::PayNow(err) => Some(err),
            Self::Serialization(err) => Some(err),
        }
    }
}

impl From<StorageError> for BotError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl From<TelegramApiError> for BotError {
    fn from(err: TelegramApiError) -> Self {
        Self::Telegram(err)
    }
}

impl From<LedgerError> for BotError {
    fn from(err: LedgerError) -> Self {
        Self::Ledger(err)
    }
}

impl From<PayNowError> for BotError {
    fn from(err: PayNowError) -> Self {
        Self::PayNow(err)
    }
}

impl From<serde_json::Error> for BotError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_utc_rfc3339_handles_epoch_leap_day_and_bounds() {
        assert_eq!(format_utc_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(1_709_208_345), "2024-02-29T12:05:45Z");
        assert_eq!(
            format_utc_rfc3339(1_709_208_345 + 900),
            "2024-02-29T12:20:45Z"
        );
        assert_eq!(format_utc_rfc3339(i64::MIN), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(i64::MAX), "9999-12-31T23:59:59Z");
    }

    #[test]
    fn sgt_date_clamping_never_panics_at_extremes() {
        for ts in [i64::MIN, -1, 0, 1_775_000_000, MAX_SGT_UNIX_SECS, i64::MAX] {
            let clamped = ts.clamp(MIN_UNIX_SECS, MAX_SGT_UNIX_SECS);
            assert!(sgt_date_and_hour_from_unix_secs(clamped).is_ok());
        }
    }
}
