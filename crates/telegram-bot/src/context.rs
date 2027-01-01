use std::error::Error;
use std::fmt;

use ledger_core::{CivilDate, LedgerError, sgt_date_and_hour_from_unix_secs};
use paynow_qr::PayNowError;
use storage::{CenvyRepository, SqlExecutor, StorageError};

use crate::telegram_api::{TelegramApi, TelegramApiError};

const MIN_UNIX_SECS: i64 = 0;
/// `9999-12-31T15:59:59Z` = `9999-12-31T23:59:59+08:00` (largest timestamp whose SGT date fits in `CivilDate`).
const MAX_SGT_UNIX_SECS: i64 = 253_402_271_999;
/// `9999-12-31T23:59:59Z` (largest UTC timestamp whose year fits in 4 digits).
const MAX_UTC_UNIX_SECS: i64 = 253_402_300_799;
const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_HOUR: i64 = 3_600;
const SECS_PER_MINUTE: i64 = 60;
const UNIX_TO_CIVIL_EPOCH_DAYS: i64 = 719_468;
const DAYS_PER_ERA: i64 = 146_097;

/// Deterministic or runtime-supplied prefixed ID generator (`not(wasm32)` thread-safe variant).
#[cfg(not(target_arch = "wasm32"))]
pub trait IdGenerator: Send + Sync {
    /// Generates a new identifier prefixed with `prefix` (e.g., `"pln"`, `"led"`, `"clm"`).
    fn next_id(&self, prefix: &str) -> String;
}

/// Deterministic or runtime-supplied prefixed ID generator (`wasm32` single-threaded variant).
#[cfg(target_arch = "wasm32")]
pub trait IdGenerator {
    /// Generates a new identifier prefixed with `prefix` (e.g., `"pln"`, `"led"`, `"clm"`).
    fn next_id(&self, prefix: &str) -> String;
}

/// Shared execution context passed to bot command, setup-flow, and callback handlers.
pub struct BotContext<'a, E: SqlExecutor, A: TelegramApi, I: IdGenerator> {
    pub repo: &'a CenvyRepository<E>,
    pub api: &'a A,
    pub ids: &'a I,
    pub bot_username: &'a str,
    pub now_unix_secs: i64,
    pub now_iso: &'a str,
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

    /// Formats `(now_unix_secs + delta_secs)` as a UTC RFC-3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
    pub fn iso_plus_secs(&self, delta_secs: i64) -> String {
        let ts = self
            .now_unix_secs
            .saturating_add(delta_secs)
            .clamp(MIN_UNIX_SECS, MAX_UTC_UNIX_SECS);
        format_utc_rfc3339(ts)
    }
}

/// Pure-Rust UTC RFC-3339 formatter (`YYYY-MM-DDTHH:MM:SSZ`) from clamped Unix seconds (`0..=MAX_UTC_UNIX_SECS`).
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
