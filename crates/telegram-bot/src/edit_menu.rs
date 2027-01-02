//! The screens and buttons for changing a plan.

use std::fmt::Write as _;

use ledger_core::{
    Cadence, CivilDate, PlanMember, PlanStatus, RoundingMode, preview_member_share_cents,
};
use storage::PlanRecord;

use crate::callbacks::CallbackAction;
use crate::commands::{MAX_PLAN_BUTTONS, count_active_slots, plan_location_label};
use crate::edit_flow::format_reminder_days_summary;
use crate::formatting::{
    cadence_label, escape_html, format_sgd_u64, next_bill_line, people_sharing, plan_status_label,
};
use crate::keyboard::label_with_name;
use crate::new_plan::move_button;
use crate::schedule::earliest_next_bill_date;
use crate::setup_flow::{back_to_plan_button, callback_button};
use crate::telegram_api::{InlineKeyboardButton, InlineKeyboardMarkup};

/// The Manage screen of one plan. Most values are on its buttons, so this has the rest.
pub fn render_edit_plan_menu(
    plan_record: &PlanRecord,
    members: &[PlanMember],
    has_dm_members: bool,
) -> String {
    let plan = &plan_record.plan;
    let people = people_sharing(count_active_slots(plan, members), plan.split_seats);
    let share = preview_member_share_cents(plan, members, "")
        .map(|cents| format!("{} each · ", format_sgd_u64(cents)))
        .unwrap_or_default();
    format!(
        "<b>Manage Plan</b> — <b>{}</b> [{}]\n\
         📍 {}\n\
         <b>{}</b> · {share}{people}\n\
         {}\n\
         PayNow: <code>{}</code>\n\
         Reminders: {}\n\n\
         <i>Tap anything below to change it.</i>",
        escape_html(&plan.name),
        plan_status_label(plan.status),
        escape_html(&plan_location_label(plan_record, has_dm_members)),
        format_sgd_u64(plan.total_cents),
        next_bill_line(plan.status, plan.next_bill_date),
        escape_html(&plan_record.paynow_proxy_mask),
        format_reminder_days_summary(&plan.reminder_days),
    )
}

pub(crate) fn edit_button(
    plan_id: &str,
    label: impl Into<String>,
    field: impl Into<String>,
) -> Option<InlineKeyboardButton> {
    let action = CallbackAction::Edit {
        plan_id: plan_id.to_owned(),
        field: field.into(),
    };
    callback_button(label, &action)
}

pub(crate) fn keyboard_of<const N: usize>(
    rows: [Vec<Option<InlineKeyboardButton>>; N],
) -> InlineKeyboardMarkup {
    let rows = rows
        .into_iter()
        .map(|row| row.into_iter().flatten().collect());
    InlineKeyboardMarkup::new(rows.collect())
}

/// The buttons of the Manage screen: frequent schedule action at top, followed by 3 grouped hubs
/// and Activity, with Back isolated on its own row.
pub fn build_single_plan_edit_keyboard(
    record: &PlanRecord,
    today_sgt: CivilDate,
) -> InlineKeyboardMarkup {
    let plan = &record.plan;
    let button = |label: &str, field: &str| edit_button(&plan.id, label, field);
    let is_active = plan.status == PlanStatus::Active;
    let can_be_sooner = earliest_next_bill_date(record, today_sgt, plan.anchor_day, plan.cadence)
        .is_ok_and(|earliest| is_active && plan.next_bill_date > earliest);
    let (sooner_label, sooner_action) = if record.is_skipping() {
        ("⏮ Undo Skip", format!("unskip_{}", plan.next_bill_date))
    } else {
        ("⏮ Bill Sooner", format!("sooner_{}", plan.next_bill_date))
    };
    let sooner = edit_button(&plan.id, sooner_label, sooner_action);
    let top_row = if is_active {
        vec![
            button("⏭ Skip Bill", "skip"),
            sooner.filter(|_| can_be_sooner),
        ]
    } else {
        vec![button("▶️ Resume Plan", "resume")]
    };
    let activity = callback_button(
        "📜 Activity",
        &CallbackAction::History {
            plan_id: plan.id.clone(),
        },
    );
    keyboard_of([
        top_row,
        vec![
            button("💰 Cost & Split", "sec_split"),
            button("📅 Schedule", "sec_sched"),
        ],
        vec![button("⚙️ Plan & Group", "sec_plan"), activity],
        vec![back_to_plan_button(&plan.id)],
    ])
}

/// Submenu: `Manage › Cost & Split` (Name, Price, Split Seats, Host Share, Odd Cents).
pub(crate) fn render_cost_split_menu(record: &PlanRecord) -> (String, InlineKeyboardMarkup) {
    let plan = &record.plan;
    let button = |label: &str, field: &str| edit_button(&plan.id, label, field);
    let split = match plan.split_seats {
        Some(1) => "👥 Split: 1 Person".to_owned(),
        Some(n) => format!("👥 Split: {n} People"),
        None => "👥 Split: Whoever Joins".to_owned(),
    };
    let (my_share, flip_share) = if plan.host_participates {
        ("👤 I Pay a Share: Yes", "seat_no")
    } else {
        ("👤 I Pay a Share: No", "seat_yes")
    };
    let (odd_cents, flip_cents, meaning) = match plan.rounding_mode {
        RoundingMode::HostSafeCeil => (
            "⚖️ Odd Cents: Round Up",
            "rnd_turns",
            "everyone pays the same, rounded up",
        ),
        RoundingMode::FairRotation => (
            "⚖️ Odd Cents: Take Turns",
            "rnd_up",
            "you take turns paying the extra cent",
        ),
    };
    let text = format!(
        "<b>Manage › Cost & Split</b> — <b>{}</b>\n\nIf the price doesn't split evenly, {meaning}.",
        escape_html(&plan.name)
    );
    let keyboard = keyboard_of([
        vec![
            button("✏️ Name", "name"),
            button(&format!("💰 {}", format_sgd_u64(plan.total_cents)), "price"),
        ],
        vec![button(&split, "seats")],
        vec![button(my_share, flip_share)],
        vec![button(odd_cents, flip_cents)],
        vec![button("⬅️ Back", "menu")],
    ]);
    (text, keyboard)
}

/// Submenu: `Manage › Schedule` (Billing Day, Cadence, Reminders).
pub(crate) fn render_schedule_menu(record: &PlanRecord) -> (String, InlineKeyboardMarkup) {
    let plan = &record.plan;
    let button = |label: &str, field: &str| edit_button(&plan.id, label, field);
    let rem_label = if plan.reminder_days.is_empty() {
        "🔔 Reminders: Off".to_owned()
    } else {
        let mut candidate = String::from("🔔 Reminders: ");
        for (i, day) in plan.reminder_days.iter().enumerate() {
            if i > 0 {
                candidate.push_str(", ");
            }
            let _ = write!(candidate, "{day}");
        }
        candidate.push('d');
        if crate::keyboard::label_width(&candidate) <= crate::keyboard::FULL_ROW_WIDTH {
            candidate
        } else {
            "🔔 Reminders".to_owned()
        }
    };
    let text = format!(
        "<b>Manage › Schedule</b> — <b>{}</b>\n{}\nReminders: {}",
        escape_html(&plan.name),
        next_bill_line(plan.status, plan.next_bill_date),
        format_reminder_days_summary(&plan.reminder_days),
    );
    let keyboard = keyboard_of([
        vec![
            button(&format!("📅 Day {}", plan.anchor_day), "day"),
            button(&format!("🔁 {}", cadence_label(plan.cadence)), "cad"),
        ],
        vec![button(&rem_label, "rem")],
        vec![button("⬅️ Back", "menu")],
    ]);
    (text, keyboard)
}

/// Submenu: `Manage › Plan & Group` (PayNow, Move/Group/DMs, Pause/Resume, Archive).
pub(crate) fn render_plan_group_menu(
    record: &PlanRecord,
    bot_username: &str,
) -> (String, InlineKeyboardMarkup) {
    let plan = &record.plan;
    let button = |label: &str, field: &str| edit_button(&plan.id, label, field);
    let text = format!(
        "<b>Manage › Plan & Group</b> — <b>{}</b>\nPayNow: <code>{}</code>\n\n<b>Pause</b> stops bills for a while. <b>Archive</b> ends the plan.",
        escape_html(&plan.name),
        escape_html(&record.paynow_proxy_mask),
    );
    let in_group = plan.chat_id.starts_with('-');
    let move_label = if in_group {
        "👥 Change Group"
    } else {
        "👥 Use in a Group"
    };
    let pause = if plan.status == PlanStatus::Paused {
        button("▶️ Resume Plan", "resume")
    } else {
        button("⏸ Pause Plan", "pause")
    };
    let keyboard = keyboard_of([
        vec![button("💳 Change PayNow", "paynow")],
        vec![
            Some(move_button(bot_username, &plan.id, move_label)),
            button("💬 DMs Only", "dms").filter(|_| in_group),
        ],
        vec![pause, button("🗄 Archive", "arch")],
        vec![button("⬅️ Back", "menu")],
    ]);
    (text, keyboard)
}

/// Builds the `/editplan` inline keyboard: compact 4-row Manage hub when 1 plan is in scope, or a
/// picker with one button per plan when multiple plans are in scope.
pub fn build_edit_plan_keyboard(
    plans: &[PlanRecord],
    today_sgt: CivilDate,
) -> InlineKeyboardMarkup {
    if plans.len() == 1 {
        return build_single_plan_edit_keyboard(&plans[0], today_sgt);
    }

    let plan_buttons = plans.iter().take(MAX_PLAN_BUTTONS).map(|record| {
        let label = label_with_name("⚙️ ", &record.plan.name, "");
        edit_button(&record.plan.id, label, "menu")
    });
    let my_plans = CallbackAction::Nav {
        target: "status".to_string(),
    };
    let buttons = plan_buttons.chain([callback_button("📊 My Plans", &my_plans)]);
    InlineKeyboardMarkup::new(buttons.flatten().map(|button| vec![button]).collect())
}

pub(crate) fn edit_cadence_keyboard(plan_id: &str) -> InlineKeyboardMarkup {
    let button = |cadence, field| edit_button(plan_id, cadence_label(cadence), field);
    keyboard_of([
        vec![
            button(Cadence::Monthly, "cad_monthly"),
            button(Cadence::Quarterly, "cad_quarterly"),
        ],
        vec![
            button(Cadence::Semiannual, "cad_semiannual"),
            button(Cadence::Yearly, "cad_yearly"),
        ],
        vec![edit_button(plan_id, "⬅️ Back", "sec_sched")],
    ])
}

pub(crate) fn edit_seats_keyboard(plan_id: &str) -> InlineKeyboardMarkup {
    let number = |n: u32| edit_button(plan_id, n.to_string(), format!("seats_{n}"));
    keyboard_of([
        vec![edit_button(plan_id, "Whoever Joins", "seats_auto")],
        (2..=6).map(number).collect(),
        vec![
            edit_button(plan_id, "⌨️ Other Number", "seats_custom"),
            edit_button(plan_id, "⬅️ Back", "sec_split"),
        ],
    ])
}
