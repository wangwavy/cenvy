use std::fmt;

use crate::error::LedgerError;

const MIN_YEAR: u16 = 1970;
const MAX_YEAR: u16 = 9999;
const MIN_UNIX_SECS: i64 = 0;
/// `9999-12-31T23:59:59Z` (largest UTC timestamp whose year fits in 4 digits).
const MAX_UTC_UNIX_SECS: i64 = 253_402_300_799;
const SGT_OFFSET_SECS: i64 = 28_800;
const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_HOUR: i64 = 3_600;
const SECS_PER_MINUTE: i64 = 60;
const UNIX_TO_CIVIL_EPOCH_DAYS: i64 = 719_468;
const DAYS_PER_ERA: i64 = 146_097;

/// Proleptic Gregorian civil date constrained to `1970..=9999`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CivilDate {
    year: u16,
    month: u8,
    day: u8,
}

/// Billing or settlement cadence for recurring schedule advancement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cadence {
    Monthly,
    Quarterly,
    Semiannual,
    Yearly,
}

impl Cadence {
    /// Returns how many months one bill covers.
    pub fn months(self) -> u32 {
        match self {
            Self::Monthly => 1,
            Self::Quarterly => 3,
            Self::Semiannual => 6,
            Self::Yearly => 12,
        }
    }

    /// Lists the months (`YYYY-MM`) that share one bill with the month of `bill_date`.
    ///
    /// A plan has one bill per period, so a share charged by hand for any month less than a period
    /// away pays for that same bill, even if the bill date has moved since.
    pub fn same_bill_keys(self, bill_date: CivilDate) -> Vec<String> {
        const MIN_MONTH: u32 = MIN_YEAR as u32 * 12;
        const MAX_MONTH: u32 = MAX_YEAR as u32 * 12 + 11;
        let bill_month = u32::from(bill_date.year) * 12 + u32::from(bill_date.month) - 1;
        let reach = self.months() - 1;
        let start = bill_month.saturating_sub(reach).max(MIN_MONTH);
        let end = bill_month.saturating_add(reach).min(MAX_MONTH);
        (start..=end)
            .map(|month| format!("{:04}-{:02}", month / 12, month % 12 + 1))
            .collect()
    }
}

/// Returns `true` if `year` is a Gregorian leap year.
pub fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

/// Returns the number of days in `(year, month)`, or `LedgerError::InvalidDate` for invalid months.
pub fn days_in_month(year: u16, month: u8) -> Result<u8, LedgerError> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Ok(31),
        4 | 6 | 9 | 11 => Ok(30),
        2 => Ok(if is_leap_year(year) { 29 } else { 28 }),
        _ => Err(LedgerError::InvalidDate),
    }
}

impl CivilDate {
    /// Constructs a validated `CivilDate` with `year` in `1970..=9999`.
    pub fn new(year: u16, month: u8, day: u8) -> Result<Self, LedgerError> {
        if !(MIN_YEAR..=MAX_YEAR).contains(&year) {
            return Err(LedgerError::InvalidDate);
        }
        let max_day = days_in_month(year, month)?;
        if !(1..=max_day).contains(&day) {
            return Err(LedgerError::InvalidDate);
        }
        Ok(Self { year, month, day })
    }

    /// Parses a strict 10-byte ASCII `YYYY-MM-DD` string.
    pub fn parse(s: &str) -> Result<Self, LedgerError> {
        let bytes = s.as_bytes();
        if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return Err(LedgerError::InvalidDate);
        }
        let year = parse_ascii_u16(&bytes[0..4])?;
        let month_u16 = parse_ascii_u16(&bytes[5..7])?;
        let day_u16 = parse_ascii_u16(&bytes[8..10])?;
        let month = u8::try_from(month_u16).map_err(|_| LedgerError::InvalidDate)?;
        let day = u8::try_from(day_u16).map_err(|_| LedgerError::InvalidDate)?;
        Self::new(year, month, day)
    }

    /// Returns the 4-digit year.
    pub fn year(self) -> u16 {
        self.year
    }

    /// Returns the 1-indexed month (`1..=12`).
    pub fn month(self) -> u8 {
        self.month
    }

    /// Returns the 1-indexed day of month (`1..=31`).
    pub fn day(self) -> u8 {
        self.day
    }

    /// Formats the civil date as `"YYYY-MM-DD"`.
    pub fn format(self) -> String {
        self.to_string()
    }

    /// Formats the billing cycle key as `"YYYY-MM"`.
    pub fn cycle_key(self) -> String {
        format!("{:04}-{:02}", self.year, self.month)
    }

    /// Shifts this date by `days` using O(1) Gregorian civil math.
    pub fn add_days(self, days: i32) -> Result<Self, LedgerError> {
        let base_days = days_from_civil(self.year, self.month, self.day);
        let target_days = base_days
            .checked_add(i64::from(days))
            .ok_or(LedgerError::ArithmeticOverflow)?;
        civil_from_days(target_days)
    }

    /// Returns signed days from `self` to `later` (`later - self`).
    pub fn diff_days(self, later: Self) -> i64 {
        days_from_civil(later.year, later.month, later.day)
            - days_from_civil(self.year, self.month, self.day)
    }
}

impl fmt::Display for CivilDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Formats a Unix timestamp (seconds) as UTC RFC-3339 (`YYYY-MM-DDTHH:MM:SSZ`),
/// clamped to `1970-01-01T00:00:00Z..=9999-12-31T23:59:59Z`.
pub fn format_utc_rfc3339(unix_secs: i64) -> String {
    let ts = unix_secs.clamp(MIN_UNIX_SECS, MAX_UTC_UNIX_SECS);
    let days = ts.div_euclid(SECS_PER_DAY);
    let secs_in_day = ts.rem_euclid(SECS_PER_DAY);
    let hour = secs_in_day / SECS_PER_HOUR;
    let minute = (secs_in_day % SECS_PER_HOUR) / SECS_PER_MINUTE;
    let second = secs_in_day % SECS_PER_MINUTE;
    let date = civil_from_days(days).expect("clamped timestamp always produces a valid CivilDate");

    format!(
        "{:04}-{:02}-{:02}T{hour:02}:{minute:02}:{second:02}Z",
        date.year, date.month, date.day
    )
}

/// Converts a Unix timestamp (seconds) into an `Asia/Singapore` (UTC+8) `(CivilDate, hour)`.
pub fn sgt_date_and_hour_from_unix_secs(unix_secs: i64) -> Result<(CivilDate, u8), LedgerError> {
    let sgt_secs = unix_secs
        .checked_add(SGT_OFFSET_SECS)
        .ok_or(LedgerError::ArithmeticOverflow)?;
    let days = sgt_secs.div_euclid(SECS_PER_DAY);
    let secs_in_day = sgt_secs.rem_euclid(SECS_PER_DAY);
    let date = civil_from_days(days)?;
    let hour =
        u8::try_from(secs_in_day / SECS_PER_HOUR).map_err(|_| LedgerError::ArithmeticOverflow)?;
    Ok((date, hour))
}

/// Converts a stored UTC RFC-3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`) into its `Asia/Singapore` date.
pub fn sgt_date_from_utc_rfc3339(timestamp: &str) -> Result<CivilDate, LedgerError> {
    let (date, time) = timestamp.split_once('T').ok_or(LedgerError::InvalidDate)?;
    let date = CivilDate::parse(date)?;
    let time = time.strip_suffix('Z').ok_or(LedgerError::InvalidDate)?;
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time, None),
    };
    if frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())) {
        return Err(LedgerError::InvalidDate);
    }
    let bytes = hms.as_bytes();
    if bytes.len() != 8 || bytes[2] != b':' || bytes[5] != b':' {
        return Err(LedgerError::InvalidDate);
    }
    let hour = parse_ascii_u16(&bytes[0..2])?;
    let minute = parse_ascii_u16(&bytes[3..5])?;
    let second = parse_ascii_u16(&bytes[6..8])?;
    if hour >= 24 || minute >= 60 || second >= 60 {
        return Err(LedgerError::InvalidDate);
    }
    // Singapore is 8 hours ahead all year, so its next day starts at 16:00 UTC.
    if hour >= 16 {
        date.add_days(1)
    } else {
        Ok(date)
    }
}

/// Advances `current` by one `cadence` step, clamping to the month's length using `anchor_day`.
pub fn advance_cycle_date(
    anchor_day: u8,
    current: CivilDate,
    cadence: Cadence,
) -> Result<CivilDate, LedgerError> {
    if !(1..=31).contains(&anchor_day) {
        return Err(LedgerError::InvalidAnchorDay);
    }

    let months_to_add = cadence.months();

    let zero_based_month = u32::from(current.month - 1);
    let total_months = u32::from(current.year)
        .checked_mul(12)
        .and_then(|m| m.checked_add(zero_based_month))
        .and_then(|m| m.checked_add(months_to_add))
        .ok_or(LedgerError::ArithmeticOverflow)?;

    let target_year = u16::try_from(total_months / 12).map_err(|_| LedgerError::InvalidDate)?;
    let target_month = u8::try_from(total_months % 12 + 1).map_err(|_| LedgerError::InvalidDate)?;
    let max_day = days_in_month(target_year, target_month)?;
    let target_day = anchor_day.min(max_day);
    CivilDate::new(target_year, target_month, target_day)
}

/// Rewinds `current` by one `cadence` step, clamping to the month's length using `anchor_day`.
pub fn rewind_cycle_date(
    anchor_day: u8,
    current: CivilDate,
    cadence: Cadence,
) -> Result<CivilDate, LedgerError> {
    if !(1..=31).contains(&anchor_day) {
        return Err(LedgerError::InvalidAnchorDay);
    }

    let months_to_sub = cadence.months();

    let zero_based_month = u32::from(current.month - 1);
    let current_total_months = u32::from(current.year)
        .checked_mul(12)
        .and_then(|m| m.checked_add(zero_based_month))
        .ok_or(LedgerError::ArithmeticOverflow)?;
    let target_total_months = current_total_months
        .checked_sub(months_to_sub)
        .ok_or(LedgerError::InvalidDate)?;

    let target_year =
        u16::try_from(target_total_months / 12).map_err(|_| LedgerError::InvalidDate)?;
    if target_year < MIN_YEAR {
        return Err(LedgerError::InvalidDate);
    }
    let target_month =
        u8::try_from(target_total_months % 12 + 1).map_err(|_| LedgerError::InvalidDate)?;
    let max_day = days_in_month(target_year, target_month)?;
    let target_day = anchor_day.min(max_day);
    CivilDate::new(target_year, target_month, target_day)
}

fn parse_ascii_u16(digits: &[u8]) -> Result<u16, LedgerError> {
    let mut acc: u16 = 0;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return Err(LedgerError::InvalidDate);
        }
        acc = acc
            .checked_mul(10)
            .and_then(|v| v.checked_add(u16::from(byte - b'0')))
            .ok_or(LedgerError::InvalidDate)?;
    }
    Ok(acc)
}

// Howard Hinnant's O(1) Gregorian days_from_civil relative to 1970-01-01.
fn days_from_civil(year: u16, month: u8, day: u8) -> i64 {
    let mut y = i64::from(year);
    let m = i64::from(month);
    let d = i64::from(day);
    if m <= 2 {
        y -= 1;
    }
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let adj_month = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * adj_month + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * DAYS_PER_ERA + doe - UNIX_TO_CIVIL_EPOCH_DAYS
}

// Howard Hinnant's O(1) Gregorian civil_from_days relative to 1970-01-01.
fn civil_from_days(days_since_epoch: i64) -> Result<CivilDate, LedgerError> {
    let z = days_since_epoch
        .checked_add(UNIX_TO_CIVIL_EPOCH_DAYS)
        .ok_or(LedgerError::ArithmeticOverflow)?;
    let era = z.div_euclid(DAYS_PER_ERA);
    let doe = z.rem_euclid(DAYS_PER_ERA);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = era
        .checked_mul(400)
        .and_then(|v| v.checked_add(yoe))
        .ok_or(LedgerError::ArithmeticOverflow)?;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y
        .checked_add(if m <= 2 { 1 } else { 0 })
        .ok_or(LedgerError::ArithmeticOverflow)?;
    let year_u16 = u16::try_from(year).map_err(|_| LedgerError::InvalidDate)?;
    let month_u8 = u8::try_from(m).map_err(|_| LedgerError::InvalidDate)?;
    let day_u8 = u8::try_from(d).map_err(|_| LedgerError::InvalidDate)?;
    CivilDate::new(year_u16, month_u8, day_u8)
}
