//! Next-bill-date rules shared by every control that moves a plan's schedule.
//!
//! A plan is billed at most once per calendar month and once per cadence period. Any edit that
//! recomputes the schedule therefore starts from the newest billed cycle, never from today alone.

use ledger_core::{Cadence, CivilDate, advance_cycle_date, days_in_month};
use storage::PlanRecord;

use crate::context::BotError;

/// Returns the first `anchor_day` on or after `today_sgt`, clamped to the month's length.
pub(crate) fn initial_next_bill_date(
    today_sgt: CivilDate,
    anchor_day: u8,
) -> Result<CivilDate, BotError> {
    let this_month = on_anchor_day(today_sgt, anchor_day)?;
    if this_month >= today_sgt {
        Ok(this_month)
    } else {
        Ok(advance_cycle_date(
            anchor_day,
            this_month,
            Cadence::Monthly,
        )?)
    }
}

/// Returns the first bill of a new plan: the next `anchor_day`, and for a plan that is not billed
/// every month, the next one that keeps a bill in `bill_month`.
pub(crate) fn first_bill_date(
    today_sgt: CivilDate,
    anchor_day: u8,
    cadence: Cadence,
    bill_month: Option<u8>,
) -> Result<CivilDate, BotError> {
    let mut date = initial_next_bill_date(today_sgt, anchor_day)?;
    let Some(bill_month) = bill_month else {
        return Ok(date);
    };
    let is_due = |date: CivilDate| {
        let months_apart = u32::from(date.month()) + 12 - u32::from(bill_month);
        months_apart.is_multiple_of(cadence.months())
    };
    while !is_due(date) {
        date = advance_cycle_date(anchor_day, date, Cadence::Monthly)?;
    }
    Ok(date)
}

/// Returns the earliest date this plan may be billed next: an upcoming `anchor_day` that is at
/// least one full `cadence` step after the newest billed cycle.
pub(crate) fn earliest_next_bill_date(
    record: &PlanRecord,
    today_sgt: CivilDate,
    anchor_day: u8,
    cadence: Cadence,
) -> Result<CivilDate, BotError> {
    let upcoming = initial_next_bill_date(today_sgt, anchor_day)?;
    match record.last_billed_date {
        Some(last) => Ok(upcoming.max(advance_cycle_date(anchor_day, last, cadence)?)),
        None => Ok(upcoming),
    }
}

/// Returns the next bill date after the host changes the bill day. The bills that were not coming
/// before, because they are skipped or paid for already, still don't come.
pub(crate) fn next_bill_date_for_new_day(
    record: &PlanRecord,
    today_sgt: CivilDate,
    new_day: u8,
) -> Result<CivilDate, BotError> {
    let plan = &record.plan;
    let earliest = |day| earliest_next_bill_date(record, today_sgt, day, plan.cadence);
    let is_further_off = plan.next_bill_date > earliest(plan.anchor_day)?;
    let not_before = if is_further_off {
        Some(plan.next_bill_date)
    } else {
        record.skipped_until
    };
    let new_date = earliest(new_day)?;
    Ok(match not_before {
        Some(date) => new_date.max(on_anchor_day(date, new_day)?),
        None => new_date,
    })
}

fn on_anchor_day(month_of: CivilDate, anchor_day: u8) -> Result<CivilDate, BotError> {
    let max_day = days_in_month(month_of.year(), month_of.month())?;
    Ok(CivilDate::new(
        month_of.year(),
        month_of.month(),
        anchor_day.min(max_day),
    )?)
}
