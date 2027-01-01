use std::collections::BTreeSet;

use ledger_core::{
    Cadence, CivilDate, MemberStatus, PlanMember, PlanStatus, RoundingMode, advance_cycle_date,
    preview_member_share_cents, rewind_cycle_date,
};
use paynow_qr::PayNowProxy;
use serde::{Deserialize, Serialize};
use storage::{PlanPatch, PlanRecord, SqlExecutor};

use crate::callbacks::CallbackAction;
use crate::commands::{
    count_active_slots, invite_button_row, plan_has_dm_members, plan_location_label,
    send_private_reply, send_private_reply_for_callback,
};
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{
    cadence_label, escape_html, format_sgd_u64, format_short_date, format_user_mention,
    parse_sgd_to_cents, plan_status_label, truncate_label,
};
use crate::setup_flow::{
    MAX_PLAN_NAME_CHARS, SETUP_SESSION_TTL_SECS, answer_callback, callback_button,
    dm_edit_message_id, edit_or_send, edit_or_send_private, initial_next_bill_date, message_id_opt,
    parse_cadence_value, send_force_reply_prompt, setup_session_key,
};
use crate::telegram_api::{
    InlineKeyboardMarkup, ReplyMarkup, TelegramApi, TelegramCallbackQuery, TelegramMessage,
};

pub(crate) const FLOW_EDITPLAN: &str = "editplan";
const MIN_SPLIT_SEATS: u32 = 1;
const MAX_SPLIT_SEATS: u32 = 50;
const MIN_REMINDER_DAY: u16 = 1;
const MAX_REMINDER_DAY: u16 = 60;
const MAX_REMINDER_DAYS_COUNT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EditTextField {
    Name,
    #[default]
    Price,
    AnchorDay,
    SplitSeats,
    PayNow,
    Reminders,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct EditPlanSession {
    pub(crate) plan_id: String,
    #[serde(default)]
    pub(crate) field: EditTextField,
    #[serde(default)]
    pub(crate) prompt_message_id: Option<i64>,
}

/// Renders the compact single-plan `⚙️ Manage` hub summary card in Telegram HTML.
pub fn render_edit_plan_menu(
    plan_record: &PlanRecord,
    members: &[PlanMember],
    has_dm_members: bool,
) -> String {
    let plan = &plan_record.plan;
    let location = plan_location_label(plan_record, has_dm_members);
    let active_slots = count_active_slots(plan, members);
    let share_and_seats = match (preview_member_share_cents(plan, members), plan.split_seats) {
        (Some(share), Some(target)) => format!(
            " ({} ea · {active_slots}/{target} seats)",
            format_sgd_u64(share)
        ),
        (Some(share), None) => {
            let unit = if active_slots == 1 { "seat" } else { "seats" };
            format!(" ({} ea · {active_slots} {unit})", format_sgd_u64(share))
        }
        (None, Some(target)) => format!(" ({active_slots}/{target} seats)"),
        (None, None) => " (Auto seats)".to_string(),
    };
    let host_split = if plan.host_participates {
        "Yes"
    } else {
        "No (collect only)"
    };
    let odd_cents = match plan.rounding_mode {
        RoundingMode::HostSafeCeil => "Round up (+1¢)",
        RoundingMode::FairRotation => "Rotate 1¢",
    };
    let reminders = format_reminder_days_summary(&plan.reminder_days);
    let next_short = format_short_date(plan.next_bill_date);

    format!(
        "<b>Manage Plan</b> — <b>{}</b> [{}]\n\
         📍 {}\n\
         Total: <b>{}</b>{share_and_seats}\n\
         Next bill: {next_short} (Day {}, {})\n\
         PayNow: <code>{}</code>\n\
         Host split: {host_split} · Odd cents: {odd_cents}\n\
         Reminders: {reminders}",
        escape_html(&plan.name),
        plan_status_label(plan.status),
        escape_html(&location),
        format_sgd_u64(plan.total_cents),
        plan.anchor_day,
        cadence_label(plan.cadence),
        escape_html(&plan_record.paynow_proxy_mask),
    )
}

/// Builds the frequency-first, logically grouped `⚙️ Manage` hub inline keyboard for a single plan.
pub fn build_single_plan_edit_keyboard(
    record: &PlanRecord,
    bot_username: &str,
    today_sgt: CivilDate,
) -> InlineKeyboardMarkup {
    let plan_id = &record.plan.id;
    let mut rows = Vec::with_capacity(5);

    let edit_btn = |label: &str, field: &str| {
        callback_button(
            label,
            &CallbackAction::Edit {
                plan_id: plan_id.clone(),
                field: field.to_string(),
            },
        )
    };

    // Row 1 (Most used — Edit & Nudge): Edit Details + Remind (when Active or Paused)
    let mut row1 = Vec::with_capacity(2);
    if let Some(btn) = edit_btn("✏️ Edit Details", "fields") {
        row1.push(btn);
    }
    if matches!(record.plan.status, PlanStatus::Active | PlanStatus::Paused)
        && let Some(btn) = callback_button(
            "🔔 Remind",
            &CallbackAction::RemindNow {
                plan_id: plan_id.clone(),
            },
        )
    {
        row1.push(btn);
    }
    if !row1.is_empty() {
        rows.push(row1);
    }

    // Row 2 (Invite pair): Copy Invite + Share
    if record.plan.status != PlanStatus::Archived {
        rows.push(invite_button_row(
            bot_username,
            plan_id,
            &record.plan.name,
            "📋 Copy Invite",
            "📤 Share",
        ));
    }

    // Row 3 (Schedule pair, when Active): Skip Bill + optional Rewind Bill
    if record.plan.status == PlanStatus::Active {
        let can_rewind = initial_next_bill_date(today_sgt, record.plan.anchor_day)
            .is_ok_and(|earliest| record.plan.next_bill_date > earliest);
        let mut row3 = Vec::with_capacity(2);
        if let Some(btn) = edit_btn("⏭ Skip Bill", "skip") {
            row3.push(btn);
        }
        if can_rewind && let Some(btn) = edit_btn("⏮ Rewind Bill", "rewind") {
            row3.push(btn);
        }
        if !row3.is_empty() {
            rows.push(row3);
        }
    }

    // Row 4 (Audit & Lifecycle): Activity + Pause/Resume
    let mut row4 = Vec::with_capacity(2);
    if let Some(btn) = callback_button(
        "📜 Activity",
        &CallbackAction::History {
            plan_id: plan_id.clone(),
        },
    ) {
        row4.push(btn);
    }
    let (toggle_label, toggle_field) = if record.plan.status == PlanStatus::Paused {
        ("▶️ Resume", "resume")
    } else {
        ("⏸ Pause", "pause")
    };
    if let Some(btn) = edit_btn(toggle_label, toggle_field) {
        row4.push(btn);
    }
    if !row4.is_empty() {
        rows.push(row4);
    }

    // Row 5 (Destructive & Nav): Archive + Back
    let mut row5 = Vec::with_capacity(2);
    if let Some(btn) = edit_btn("🗄 Archive", "arch") {
        row5.push(btn);
    }
    if let Some(btn) = callback_button(
        "⬅️ Back",
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ) {
        row5.push(btn);
    }
    if !row5.is_empty() {
        rows.push(row5);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

/// Builds the 2-column logically grouped `✏️ Edit Details` sub-menu keyboard for a single plan.
fn build_edit_details_keyboard(plan_id: &str) -> InlineKeyboardMarkup {
    let edit_btn = |label: &str, field: &str| {
        callback_button(
            label,
            &CallbackAction::Edit {
                plan_id: plan_id.to_owned(),
                field: field.to_string(),
            },
        )
    };

    let pairs = [
        ("✏️ Name", "name", "💰 Price", "price"),
        ("📅 Bill Day", "day", "🔁 Cadence", "cad"),
        ("🎯 Split Seats", "seats", "👤 Host Split", "seat"),
        ("⚖️ Odd Cents", "rnd", "🔔 Reminders", "rem"),
        ("💳 PayNow", "paynow", "⬅️ Manage", "menu"),
    ];

    let mut rows = Vec::with_capacity(pairs.len());
    for (left_label, left_field, right_label, right_field) in pairs {
        let mut row = Vec::with_capacity(2);
        if let Some(btn) = edit_btn(left_label, left_field) {
            row.push(btn);
        }
        if let Some(btn) = edit_btn(right_label, right_field) {
            row.push(btn);
        }
        if !row.is_empty() {
            rows.push(row);
        }
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

/// Builds the `/editplan` inline keyboard: full 12-control menu when 1 plan is in scope, or a
/// clean picker with per-plan `⚙️ Edit` + Pause/Resume shortcuts when multiple plans are in scope.
pub fn build_edit_plan_keyboard(
    plans: &[PlanRecord],
    bot_username: &str,
    today_sgt: CivilDate,
) -> InlineKeyboardMarkup {
    if plans.len() == 1 {
        return build_single_plan_edit_keyboard(&plans[0], bot_username, today_sgt);
    }

    let mut rows = Vec::with_capacity(plans.len() + 1);
    for record in plans {
        let plan_id = &record.plan.id;
        let short = truncate_label(&record.plan.name, 16);
        let mut row = Vec::new();
        if let Some(btn) = callback_button(
            format!("⚙️ Edit: {short}"),
            &CallbackAction::Edit {
                plan_id: plan_id.clone(),
                field: "menu".to_string(),
            },
        ) {
            row.push(btn);
        }

        let (toggle_label, toggle_field) = if record.plan.status == PlanStatus::Paused {
            ("▶️ Resume", "resume")
        } else {
            ("⏸ Pause", "pause")
        };
        if let Some(btn) = callback_button(
            toggle_label,
            &CallbackAction::Edit {
                plan_id: plan_id.clone(),
                field: toggle_field.to_string(),
            },
        ) {
            row.push(btn);
        }

        if !row.is_empty() {
            rows.push(row);
        }
    }

    if let Some(btn) = callback_button(
        "📊 My Plans",
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

/// Handles inline keyboard callbacks for the `⚙️ Edit Plan` hub (`CallbackAction::Edit`).
pub async fn handle_edit_callback_with_answered<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    plan_id: &str,
    field: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(msg) = &query.message else {
        answer_callback(
            ctx,
            &query.id,
            "Message no longer available.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    };

    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = query.from.id.to_string();

    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &query.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        answer_callback(
            ctx,
            &query.id,
            "Only the plan host can edit this plan.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let sess_key = setup_session_key(chat_id, query.from.id);
    if plan_record.plan.status == PlanStatus::Archived {
        delete_editplan_session_for_plan(ctx, &sess_key, plan_id).await?;
        answer_callback(ctx, &query.id, "Plan is archived.", true, answered).await?;
        return Ok(());
    }

    let mention = format_user_mention(&caller_id, &query.from.display_name());
    let escaped_name = escape_html(&plan_record.plan.name);

    match field {
        "menu" => {
            let members = ctx.repo.list_plan_members(plan_id).await?;
            let has_dm_members = plan_has_dm_members(ctx, &plan_record.plan, &members).await?;
            let text = render_edit_plan_menu(&plan_record, &members, has_dm_members);
            let kb =
                build_single_plan_edit_keyboard(&plan_record, ctx.bot_username, ctx.today_sgt());
            if let Some(mid) = dm_edit_message_id(msg) {
                edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
            } else {
                let replace_in_place = msg.text.as_deref().is_some_and(|t| {
                    t.contains("Manage Plan")
                        || t.contains("Edit Plan")
                        || t.contains("Edit Details")
                        || t.contains("Recent Activity")
                        || t.contains("Skip Next Bill?")
                        || t.contains("Cadence for ")
                        || t.contains("Split Seats for ")
                        || t.contains("Archive ")
                        || t.contains(" paused.")
                        || t.contains(" resumed.")
                        || t.contains(" archived.")
                });
                if replace_in_place {
                    edit_or_send_private(
                        ctx,
                        chat_id,
                        is_private,
                        query.from.id,
                        Some(&query.id),
                        msg.message_id,
                        text,
                        Some(kb),
                    )
                    .await?;
                } else {
                    send_private_reply_for_callback(
                        ctx,
                        chat_id,
                        is_private,
                        Some(query.from.id),
                        Some(&query.id),
                        &text,
                        None,
                        Some(ReplyMarkup::InlineKeyboard(kb)),
                        true,
                    )
                    .await?;
                }
            }
            answer_callback(ctx, &query.id, "Manage plan", false, answered).await?;
        }
        "fields" => {
            let text =
                format!("<b>✏️ Edit Details — {escaped_name}</b>\nChoose a setting to update:");
            let kb = build_edit_details_keyboard(plan_id);
            if let Some(mid) = dm_edit_message_id(msg) {
                edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
            } else {
                edit_or_send_private(
                    ctx,
                    chat_id,
                    is_private,
                    query.from.id,
                    Some(&query.id),
                    msg.message_id,
                    text,
                    Some(kb),
                )
                .await?;
            }
            answer_callback(ctx, &query.id, "Edit details", false, answered).await?;
        }
        "skip" => {
            if plan_record.plan.status != PlanStatus::Active {
                answer_callback(
                    ctx,
                    &query.id,
                    "Only active plans can skip the next bill.",
                    true,
                    answered,
                )
                .await?;
                return Ok(());
            }
            let old_date = plan_record.plan.next_bill_date;
            let new_date = advance_cycle_date(
                plan_record.plan.anchor_day,
                old_date,
                plan_record.plan.cadence,
            )?;
            let old_short = format_short_date(old_date);
            let new_short = format_short_date(new_date);
            let text = format!(
                "⏭ <b>Skip Next Bill?</b>\n<b>{escaped_name}</b>: <code>{old_short}</code> → <code>{new_short}</code>\nNo one will be billed for {old_short}."
            );
            let mut row = Vec::new();
            if let Some(btn) = callback_button(
                "✅ Yes, Skip",
                &CallbackAction::Edit {
                    plan_id: plan_id.to_owned(),
                    field: "skipok".to_string(),
                },
            ) {
                row.push(btn);
            }
            if let Some(btn) = callback_button(
                "↩️ Cancel",
                &CallbackAction::Edit {
                    plan_id: plan_id.to_owned(),
                    field: "menu".to_string(),
                },
            ) {
                row.push(btn);
            }
            let kb = InlineKeyboardMarkup {
                inline_keyboard: if row.is_empty() {
                    Vec::new()
                } else {
                    vec![row]
                },
            };
            if let Some(mid) = dm_edit_message_id(msg) {
                edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
            } else {
                edit_or_send_private(
                    ctx,
                    chat_id,
                    is_private,
                    query.from.id,
                    Some(&query.id),
                    msg.message_id,
                    text,
                    Some(kb),
                )
                .await?;
            }
            answer_callback(ctx, &query.id, "Confirm skip", false, answered).await?;
        }
        "skipok" => {
            if plan_record.plan.status != PlanStatus::Active {
                answer_callback(
                    ctx,
                    &query.id,
                    "Only active plans can skip the next bill.",
                    true,
                    answered,
                )
                .await?;
                return Ok(());
            }
            let old_date = plan_record.plan.next_bill_date;
            let new_date = advance_cycle_date(
                plan_record.plan.anchor_day,
                old_date,
                plan_record.plan.cadence,
            )?;
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        next_bill_date: Some(new_date),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "bill_skipped",
                Some(&caller_id),
                None,
                None,
                Some(format!(
                    "{} → {}",
                    format_short_date(old_date),
                    format_short_date(new_date)
                )),
            )
            .await;
            let toast = format!("Skipped → next bill {}.", format_short_date(new_date));
            rerender_single_plan_edit(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                &query.id,
                msg.message_id,
                plan_id,
                &toast,
                answered,
            )
            .await?;
        }
        "rewind" => {
            if plan_record.plan.status != PlanStatus::Active {
                answer_callback(
                    ctx,
                    &query.id,
                    "Only active plans can rewind the bill date.",
                    true,
                    answered,
                )
                .await?;
                return Ok(());
            }
            let earliest = initial_next_bill_date(ctx.today_sgt(), plan_record.plan.anchor_day)?;
            if plan_record.plan.next_bill_date <= earliest {
                answer_callback(
                    ctx,
                    &query.id,
                    "Already on the earliest upcoming bill date.",
                    true,
                    answered,
                )
                .await?;
                return Ok(());
            }
            let old_date = plan_record.plan.next_bill_date;
            let rewound = rewind_cycle_date(
                plan_record.plan.anchor_day,
                old_date,
                plan_record.plan.cadence,
            )?
            .max(earliest);
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        next_bill_date: Some(rewound),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "bill_rewound",
                Some(&caller_id),
                None,
                None,
                Some(format!(
                    "{} → {}",
                    format_short_date(old_date),
                    format_short_date(rewound)
                )),
            )
            .await;
            let toast = format!("Rewound → next bill {}.", format_short_date(rewound));
            rerender_single_plan_edit(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                &query.id,
                msg.message_id,
                plan_id,
                &toast,
                answered,
            )
            .await?;
        }
        "name" => {
            answer_callback(ctx, &query.id, "Reply with new plan name.", false, answered).await?;
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!(
                    "<b>New name for {escaped_name}</b>\n{mention}, reply with the new plan name (1–{MAX_PLAN_NAME_CHARS} chars · /cancel to stop):"
                ),
                None,
            )
            .await?;
            save_editplan_session(
                ctx,
                &sess_key,
                &EditPlanSession {
                    plan_id: plan_id.to_owned(),
                    field: EditTextField::Name,
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "price" => {
            answer_callback(ctx, &query.id, "Reply with new SGD total.", false, answered).await?;
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!(
                    "<b>New price for {escaped_name}</b> (now <b>{}</b>)\n{mention}, reply with new SGD total (e.g. <code>20.00</code> · /cancel to stop):",
                    format_sgd_u64(plan_record.plan.total_cents)
                ),
                None,
            )
            .await?;
            save_editplan_session(
                ctx,
                &sess_key,
                &EditPlanSession {
                    plan_id: plan_id.to_owned(),
                    field: EditTextField::Price,
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "day" => {
            answer_callback(
                ctx,
                &query.id,
                "Reply with billing day (1–31).",
                false,
                answered,
            )
            .await?;
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!(
                    "<b>Billing day for {escaped_name}</b> (now Day {})\n{mention}, reply with a day from <code>1</code> to <code>31</code> (or /cancel):",
                    plan_record.plan.anchor_day
                ),
                None,
            )
            .await?;
            save_editplan_session(
                ctx,
                &sess_key,
                &EditPlanSession {
                    plan_id: plan_id.to_owned(),
                    field: EditTextField::AnchorDay,
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "cad" => {
            let text = format!(
                "<b>🔁 Cadence for {escaped_name}</b>\nCurrent: <b>{}</b>. Choose new cadence:",
                cadence_label(plan_record.plan.cadence)
            );
            let kb = edit_cadence_keyboard(plan_id);
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                Some(&query.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &query.id, "Choose cadence", false, answered).await?;
        }
        "cad_monthly" | "cad_quarterly" | "cad_semiannual" | "cad_yearly" => {
            let raw = field.strip_prefix("cad_").unwrap_or("");
            let Some(cadence) = parse_cadence_value(raw) else {
                answer_callback(ctx, &query.id, "Invalid cadence.", true, answered).await?;
                return Ok(());
            };
            let next_bill_date =
                initial_next_bill_date(ctx.today_sgt(), plan_record.plan.anchor_day)?;
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        cadence: Some(cadence),
                        next_bill_date: Some(next_bill_date),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "plan_edited",
                Some(&caller_id),
                None,
                None,
                Some("Cadence".to_string()),
            )
            .await;
            rerender_single_plan_edit(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                &query.id,
                msg.message_id,
                plan_id,
                cadence_label(cadence),
                answered,
            )
            .await?;
        }
        "seats" => {
            let current = match plan_record.plan.split_seats {
                Some(n) => format!("{n} seats"),
                None => "Auto (joined)".to_string(),
            };
            let text = format!(
                "<b>🎯 Split Seats for {escaped_name}</b>\nCurrent: <b>{current}</b>.\nChoose fixed seats or Auto:"
            );
            let kb = edit_seats_keyboard(plan_id);
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                Some(&query.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &query.id, "Choose split seats", false, answered).await?;
        }
        "seats_auto" => {
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        split_seats: Some(None),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "plan_edited",
                Some(&caller_id),
                None,
                None,
                Some("Seats".to_string()),
            )
            .await;
            rerender_single_plan_edit(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                &query.id,
                msg.message_id,
                plan_id,
                "Split seats: Auto",
                answered,
            )
            .await?;
        }
        "seats_custom" => {
            answer_callback(
                ctx,
                &query.id,
                "Reply with number of seats (1–50).",
                false,
                answered,
            )
            .await?;
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!(
                    "<b>Split Seats for {escaped_name}</b>\n{mention}, reply with a number from <code>{MIN_SPLIT_SEATS}</code> to <code>{MAX_SPLIT_SEATS}</code>, or <code>auto</code> (or /cancel):"
                ),
                None,
            )
            .await?;
            save_editplan_session(
                ctx,
                &sess_key,
                &EditPlanSession {
                    plan_id: plan_id.to_owned(),
                    field: EditTextField::SplitSeats,
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        other if other.starts_with("seats_") => {
            let parsed = other
                .strip_prefix("seats_")
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|n| (MIN_SPLIT_SEATS..=MAX_SPLIT_SEATS).contains(n));
            let Some(seats) = parsed else {
                answer_callback(ctx, &query.id, "Invalid seats option.", true, answered).await?;
                return Ok(());
            };
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        split_seats: Some(Some(seats)),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "plan_edited",
                Some(&caller_id),
                None,
                None,
                Some("Seats".to_string()),
            )
            .await;
            let toast = format!("Split seats: {seats}");
            rerender_single_plan_edit(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                &query.id,
                msg.message_id,
                plan_id,
                &toast,
                answered,
            )
            .await?;
        }
        "paynow" => {
            answer_callback(
                ctx,
                &query.id,
                "Reply with new PayNow mobile or UEN.",
                false,
                answered,
            )
            .await?;
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!(
                    "<b>💳 PayNow for {escaped_name}</b>\n{mention}, reply with new PayNow mobile or UEN.\n<i>Auto-deleted &amp; encrypted.</i>"
                ),
                None,
            )
            .await?;
            save_editplan_session(
                ctx,
                &sess_key,
                &EditPlanSession {
                    plan_id: plan_id.to_owned(),
                    field: EditTextField::PayNow,
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "seat" => {
            let new_host_participates = !plan_record.plan.host_participates;
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        host_participates: Some(new_host_participates),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            ctx.repo
                .upsert_plan_member(
                    plan_id,
                    &plan_record.plan.host_user_id,
                    if new_host_participates {
                        MemberStatus::Active
                    } else {
                        MemberStatus::Removed
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "plan_edited",
                Some(&caller_id),
                None,
                None,
                Some("Host split".to_string()),
            )
            .await;
            let toast = if new_host_participates {
                "Host split: ON"
            } else {
                "Host split: OFF"
            };
            rerender_single_plan_edit(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                &query.id,
                msg.message_id,
                plan_id,
                toast,
                answered,
            )
            .await?;
        }
        "rnd" => {
            let new_rounding = match plan_record.plan.rounding_mode {
                RoundingMode::HostSafeCeil => RoundingMode::FairRotation,
                RoundingMode::FairRotation => RoundingMode::HostSafeCeil,
            };
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        rounding_mode: Some(new_rounding),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "plan_edited",
                Some(&caller_id),
                None,
                None,
                Some("Odd cents".to_string()),
            )
            .await;
            let toast = match new_rounding {
                RoundingMode::HostSafeCeil => "Round up (+1¢)",
                RoundingMode::FairRotation => "Rotate 1¢ each cycle",
            };
            rerender_single_plan_edit(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                &query.id,
                msg.message_id,
                plan_id,
                toast,
                answered,
            )
            .await?;
        }
        "rem" => {
            answer_callback(
                ctx,
                &query.id,
                "Reply with reminder days or off.",
                false,
                answered,
            )
            .await?;
            let current = format_reminder_days_summary(&plan_record.plan.reminder_days);
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!(
                    "<b>🔔 Reminders for {escaped_name}</b> (now: {current})\n{mention}, reply with reminder days after bill (e.g. <code>3, 7, 14</code>) or <code>off</code> (or /cancel):"
                ),
                None,
            )
            .await?;
            save_editplan_session(
                ctx,
                &sess_key,
                &EditPlanSession {
                    plan_id: plan_id.to_owned(),
                    field: EditTextField::Reminders,
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "pause" => {
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        status: Some(PlanStatus::Paused),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "plan_paused",
                Some(&caller_id),
                None,
                None,
                None,
            )
            .await;
            let remaining =
                reload_hosted_plans_in_scope(ctx, &chat_id_str, is_private, &caller_id).await?;
            let from_single_menu = msg.text.as_deref().is_some_and(|t| t.contains("PayNow:"));
            if remaining.len() > 1 && !from_single_menu {
                let text = format!("<b>Edit Plan</b>\n⏸ <b>{escaped_name}</b> paused.");
                let kb = build_edit_plan_keyboard(&remaining, ctx.bot_username, ctx.today_sgt());
                edit_or_send_private(
                    ctx,
                    chat_id,
                    is_private,
                    query.from.id,
                    Some(&query.id),
                    msg.message_id,
                    text,
                    Some(kb),
                )
                .await?;
                answer_callback(ctx, &query.id, "Plan paused.", false, answered).await?;
            } else {
                rerender_single_plan_edit(
                    ctx,
                    chat_id,
                    is_private,
                    query.from.id,
                    &query.id,
                    msg.message_id,
                    plan_id,
                    "Plan paused.",
                    answered,
                )
                .await?;
            }
        }
        "resume" => {
            let today = ctx.today_sgt();
            let mut next_bill_date = plan_record.plan.next_bill_date;
            while next_bill_date < today {
                next_bill_date = advance_cycle_date(
                    plan_record.plan.anchor_day,
                    next_bill_date,
                    plan_record.plan.cadence,
                )?;
            }

            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        status: Some(PlanStatus::Active),
                        next_bill_date: Some(next_bill_date),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "plan_resumed",
                Some(&caller_id),
                None,
                None,
                None,
            )
            .await;

            let remaining =
                reload_hosted_plans_in_scope(ctx, &chat_id_str, is_private, &caller_id).await?;
            let from_single_menu = msg.text.as_deref().is_some_and(|t| t.contains("PayNow:"));
            if remaining.len() > 1 && !from_single_menu {
                let text = format!(
                    "<b>Edit Plan</b>\n▶️ <b>{escaped_name}</b> resumed. Next bill: <code>{next_bill_date}</code>."
                );
                let kb = build_edit_plan_keyboard(&remaining, ctx.bot_username, ctx.today_sgt());
                edit_or_send_private(
                    ctx,
                    chat_id,
                    is_private,
                    query.from.id,
                    Some(&query.id),
                    msg.message_id,
                    text,
                    Some(kb),
                )
                .await?;
                answer_callback(ctx, &query.id, "Plan resumed.", false, answered).await?;
            } else {
                rerender_single_plan_edit(
                    ctx,
                    chat_id,
                    is_private,
                    query.from.id,
                    &query.id,
                    msg.message_id,
                    plan_id,
                    "Plan resumed.",
                    answered,
                )
                .await?;
            }
        }
        "arch" | "archive" => {
            let text = format!(
                "⚠️ Archive <b>{escaped_name}</b>?\nNo more bills or reminders will be sent."
            );
            let mut row = Vec::new();
            if let Some(btn) = callback_button(
                "🗄 Yes, Archive",
                &CallbackAction::Edit {
                    plan_id: plan_id.to_owned(),
                    field: "archok".to_string(),
                },
            ) {
                row.push(btn);
            }
            if let Some(btn) = callback_button(
                "↩️ Cancel",
                &CallbackAction::Edit {
                    plan_id: plan_id.to_owned(),
                    field: "menu".to_string(),
                },
            ) {
                row.push(btn);
            }
            let kb = InlineKeyboardMarkup {
                inline_keyboard: if row.is_empty() {
                    Vec::new()
                } else {
                    vec![row]
                },
            };
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                Some(&query.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &query.id, "Confirm archive?", false, answered).await?;
        }
        "archok" => {
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        status: Some(PlanStatus::Archived),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "plan_archived",
                Some(&caller_id),
                None,
                None,
                None,
            )
            .await;
            delete_editplan_session_for_plan(ctx, &sess_key, plan_id).await?;

            let remaining =
                reload_hosted_plans_in_scope(ctx, &chat_id_str, is_private, &caller_id).await?;
            let text = if remaining.len() == 1 {
                let members = ctx.repo.list_plan_members(&remaining[0].plan.id).await?;
                let has_dm_members = plan_has_dm_members(ctx, &remaining[0].plan, &members).await?;
                format!(
                    "🗄 <b>{escaped_name}</b> archived.\n\n{}",
                    render_edit_plan_menu(&remaining[0], &members, has_dm_members)
                )
            } else if remaining.len() > 1 {
                format!("<b>Edit Plan</b>\n🗄 <b>{escaped_name}</b> archived.")
            } else {
                format!("🗄 <b>{escaped_name}</b> archived.")
            };
            let kb = build_edit_plan_keyboard(&remaining, ctx.bot_username, ctx.today_sgt());
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                Some(&query.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &query.id, "Plan archived.", false, answered).await?;
        }
        _ => {
            answer_callback(ctx, &query.id, "Unknown action.", true, answered).await?;
        }
    }

    Ok(())
}

/// Handles a text reply belonging to an active `⚙️ Edit Plan` text session.
pub(crate) async fn handle_editplan_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    user_id: i64,
    session_key: &str,
    mut edit_session: EditPlanSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";

    // Privacy hygiene: delete any PayNow reply IMMEDIATELY before doing anything else.
    let manual_delete_note = if edit_session.field == EditTextField::PayNow {
        let delete_failed = ctx
            .api
            .delete_message(&chat_id_str, msg.message_id)
            .await
            .is_err();
        if delete_failed && !is_private {
            "\n⚠️ Couldn't auto-delete — please delete your message."
        } else {
            ""
        }
    } else {
        ""
    };
    let reply_to = if edit_session.field == EditTextField::PayNow {
        None
    } else {
        Some(msg.message_id)
    };

    let Some(plan_record) = ctx.repo.get_plan(&edit_session.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(user_id),
            &format!("Plan not found.{manual_delete_note}"),
            reply_to,
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    let user_id_str = user_id.to_string();
    if plan_record.plan.host_user_id != user_id_str
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(user_id),
            &format!("Only the plan host can edit this plan.{manual_delete_note}"),
            reply_to,
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    if plan_record.plan.status == PlanStatus::Archived {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(user_id),
            &format!(
                "<b>{}</b> is archived and can't be edited.{manual_delete_note}",
                escape_html(&plan_record.plan.name)
            ),
            reply_to,
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    let plan_id = plan_record.plan.id.clone();
    let display_name = msg
        .from
        .as_ref()
        .map(crate::telegram_api::TelegramUser::display_name)
        .unwrap_or_else(|| format!("User {user_id}"));
    let mention = format_user_mention(&user_id_str, &display_name);

    let confirmation = match edit_session.field {
        EditTextField::Name => {
            let char_count = text.chars().count();
            if text.is_empty() || char_count > MAX_PLAN_NAME_CHARS {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    &format!("Enter a plan name (1–{MAX_PLAN_NAME_CHARS} chars, or /cancel)."),
                    reply_to,
                )
                .await?;
                edit_session.prompt_message_id = message_id_opt(&sent);
                save_editplan_session(ctx, session_key, &edit_session).await?;
                return Ok(true);
            }
            ctx.repo
                .update_plan(
                    &plan_id,
                    &PlanPatch {
                        name: Some(text.to_owned()),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                &plan_id,
                "plan_edited",
                Some(&user_id_str),
                None,
                None,
                Some("Name".to_string()),
            )
            .await;
            format!("✅ Renamed to <b>{}</b>.", escape_html(text))
        }
        EditTextField::Price => {
            let Some(cents) = parse_sgd_to_cents(text) else {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    "Invalid SGD amount. Reply with a number like <code>20.00</code> (or /cancel).",
                    reply_to,
                )
                .await?;
                edit_session.prompt_message_id = message_id_opt(&sent);
                save_editplan_session(ctx, session_key, &edit_session).await?;
                return Ok(true);
            };
            ctx.repo
                .update_plan(
                    &plan_id,
                    &PlanPatch {
                        total_cents: Some(cents),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                &plan_id,
                "plan_edited",
                Some(&user_id_str),
                None,
                i64::try_from(cents).ok(),
                Some("Price".to_string()),
            )
            .await;
            format!(
                "✅ <b>{}</b> updated to <b>{}</b>.",
                escape_html(&plan_record.plan.name),
                format_sgd_u64(cents)
            )
        }
        EditTextField::AnchorDay => {
            let parsed_day = text.parse::<u8>().ok().filter(|d| (1..=31).contains(d));
            let Some(day) = parsed_day else {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    "Reply with a day from <code>1</code> to <code>31</code> (or /cancel).",
                    reply_to,
                )
                .await?;
                edit_session.prompt_message_id = message_id_opt(&sent);
                save_editplan_session(ctx, session_key, &edit_session).await?;
                return Ok(true);
            };
            let next_bill_date = initial_next_bill_date(ctx.today_sgt(), day)?;
            ctx.repo
                .update_plan(
                    &plan_id,
                    &PlanPatch {
                        anchor_day: Some(day),
                        next_bill_date: Some(next_bill_date),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                &plan_id,
                "plan_edited",
                Some(&user_id_str),
                None,
                None,
                Some("Bill day".to_string()),
            )
            .await;
            format!(
                "✅ Bill day set to <b>Day {day}</b> (next bill <code>{next_bill_date}</code>)."
            )
        }
        EditTextField::SplitSeats => {
            let parsed = if text.eq_ignore_ascii_case("auto") {
                Some(None)
            } else {
                text.parse::<u32>()
                    .ok()
                    .filter(|n| (MIN_SPLIT_SEATS..=MAX_SPLIT_SEATS).contains(n))
                    .map(Some)
            };
            let Some(split_seats) = parsed else {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    &format!(
                        "Reply with a number from <code>{MIN_SPLIT_SEATS}</code> to <code>{MAX_SPLIT_SEATS}</code>, or <code>auto</code> (or /cancel)."
                    ),
                    reply_to,
                )
                .await?;
                edit_session.prompt_message_id = message_id_opt(&sent);
                save_editplan_session(ctx, session_key, &edit_session).await?;
                return Ok(true);
            };
            ctx.repo
                .update_plan(
                    &plan_id,
                    &PlanPatch {
                        split_seats: Some(split_seats),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                &plan_id,
                "plan_edited",
                Some(&user_id_str),
                None,
                None,
                Some("Seats".to_string()),
            )
            .await;
            match split_seats {
                Some(n) => format!("✅ Split seats set to <b>{n}</b>."),
                None => "✅ Split seats set to <b>Auto (joined)</b>.".to_string(),
            }
        }
        EditTextField::PayNow => {
            let Ok(proxy) = PayNowProxy::parse(text) else {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    &format!(
                        "{mention}, enter a valid SG mobile (8 digits starting with 8 or 9) or UEN.{manual_delete_note}"
                    ),
                    None,
                )
                .await?;
                edit_session.prompt_message_id = message_id_opt(&sent);
                save_editplan_session(ctx, session_key, &edit_session).await?;
                return Ok(true);
            };
            let masked = proxy.mask();
            ctx.repo
                .update_plan(
                    &plan_id,
                    &PlanPatch {
                        proxy: Some(proxy),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                &plan_id,
                "plan_edited",
                Some(&user_id_str),
                None,
                None,
                Some("PayNow".to_string()),
            )
            .await;
            format!(
                "✅ PayNow updated to <code>{}</code>.{manual_delete_note}",
                escape_html(&masked)
            )
        }
        EditTextField::Reminders => {
            let Some(days) = parse_reminder_days(text) else {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    &format!(
                        "Reply with 1–{MAX_REMINDER_DAYS_COUNT} days ({MIN_REMINDER_DAY}–{MAX_REMINDER_DAY}, e.g. <code>3, 7, 14</code>) or <code>off</code> (or /cancel)."
                    ),
                    reply_to,
                )
                .await?;
                edit_session.prompt_message_id = message_id_opt(&sent);
                save_editplan_session(ctx, session_key, &edit_session).await?;
                return Ok(true);
            };
            let summary = format_reminder_days_summary(&days);
            ctx.repo
                .update_plan(
                    &plan_id,
                    &PlanPatch {
                        reminder_days: Some(days),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            log_plan_activity(
                ctx,
                &plan_id,
                "plan_edited",
                Some(&user_id_str),
                None,
                None,
                Some("Reminders".to_string()),
            )
            .await;
            format!("✅ Reminders updated to <b>{summary}</b>.")
        }
    };

    ctx.repo.delete_setup_session(session_key).await?;

    if let Some(updated) = ctx.repo.get_plan(&plan_id).await? {
        let members = ctx.repo.list_plan_members(&plan_id).await?;
        let has_dm_members = plan_has_dm_members(ctx, &updated.plan, &members).await?;
        let menu_text = render_edit_plan_menu(&updated, &members, has_dm_members);
        let kb = build_single_plan_edit_keyboard(&updated, ctx.bot_username, ctx.today_sgt());
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(user_id),
            &format!("{confirmation}\n\n{menu_text}"),
            reply_to,
            Some(ReplyMarkup::InlineKeyboard(kb)),
            true,
        )
        .await?;
    } else {
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(user_id),
            &confirmation,
            reply_to,
            None,
            true,
        )
        .await?;
    }

    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn rerender_single_plan_edit<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller_user_id: i64,
    callback_query_id: &str,
    message_id: i64,
    plan_id: &str,
    toast: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    if let Some(updated) = ctx.repo.get_plan(plan_id).await? {
        let members = ctx.repo.list_plan_members(plan_id).await?;
        let has_dm_members = plan_has_dm_members(ctx, &updated.plan, &members).await?;
        let text = render_edit_plan_menu(&updated, &members, has_dm_members);
        let kb = build_single_plan_edit_keyboard(&updated, ctx.bot_username, ctx.today_sgt());
        edit_or_send_private(
            ctx,
            chat_id,
            is_private,
            caller_user_id,
            Some(callback_query_id),
            message_id,
            text,
            Some(kb),
        )
        .await?;
    }
    answer_callback(ctx, callback_query_id, toast, false, answered).await
}

fn edit_cadence_keyboard(plan_id: &str) -> InlineKeyboardMarkup {
    let btn = |label: &str, field: &str| {
        callback_button(
            label,
            &CallbackAction::Edit {
                plan_id: plan_id.to_owned(),
                field: field.to_string(),
            },
        )
    };
    let mut row1 = Vec::new();
    if let Some(b) = btn(cadence_label(Cadence::Monthly), "cad_monthly") {
        row1.push(b);
    }
    if let Some(b) = btn(cadence_label(Cadence::Quarterly), "cad_quarterly") {
        row1.push(b);
    }
    let mut row2 = Vec::new();
    if let Some(b) = btn(cadence_label(Cadence::Semiannual), "cad_semiannual") {
        row2.push(b);
    }
    if let Some(b) = btn(cadence_label(Cadence::Yearly), "cad_yearly") {
        row2.push(b);
    }
    let mut rows = vec![row1, row2];
    if let Some(back) = btn("↩️ Back", "fields") {
        rows.push(vec![back]);
    }
    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn edit_seats_keyboard(plan_id: &str) -> InlineKeyboardMarkup {
    let btn = |label: &str, field: &str| {
        callback_button(
            label,
            &CallbackAction::Edit {
                plan_id: plan_id.to_owned(),
                field: field.to_string(),
            },
        )
    };
    let mut rows = Vec::new();
    if let Some(auto) = btn("Auto (joined)", "seats_auto") {
        rows.push(vec![auto]);
    }
    let mut num_row = Vec::new();
    for n in 2..=6 {
        if let Some(b) = btn(&n.to_string(), &format!("seats_{n}")) {
            num_row.push(b);
        }
    }
    if !num_row.is_empty() {
        rows.push(num_row);
    }
    let mut bottom = Vec::new();
    if let Some(custom) = btn("⌨️ Custom (1–50)", "seats_custom") {
        bottom.push(custom);
    }
    if let Some(back) = btn("↩️ Back", "fields") {
        bottom.push(back);
    }
    if !bottom.is_empty() {
        rows.push(bottom);
    }
    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn parse_reminder_days(input: &str) -> Option<Vec<u16>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "off" | "none" | "0") {
        return Some(Vec::new());
    }

    let mut days = BTreeSet::new();
    for token in trimmed.split(|c: char| c == ',' || c.is_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let d = token.parse::<u16>().ok()?;
        if !(MIN_REMINDER_DAY..=MAX_REMINDER_DAY).contains(&d) {
            return None;
        }
        days.insert(d);
    }

    if days.is_empty() || days.len() > MAX_REMINDER_DAYS_COUNT {
        return None;
    }
    Some(days.into_iter().collect())
}

fn format_reminder_days_summary(days: &[u16]) -> String {
    if days.is_empty() {
        "Off".to_string()
    } else {
        let list = days
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!("Day {list}")
    }
}

async fn reload_hosted_plans_in_scope<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id_str: &str,
    is_private: bool,
    caller_id: &str,
) -> Result<Vec<PlanRecord>, BotError> {
    let all_plans = if is_private {
        ctx.repo.list_plans_for_user(caller_id).await?
    } else {
        ctx.repo.list_plans_by_chat(chat_id_str, false).await?
    };
    Ok(all_plans
        .into_iter()
        .filter(|p| p.plan.host_user_id == caller_id && p.plan.status != PlanStatus::Archived)
        .collect())
}

async fn delete_editplan_session_for_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    sess_key: &str,
    plan_id: &str,
) -> Result<(), BotError> {
    if let Some(sess) = ctx.repo.get_setup_session(sess_key, ctx.now_iso).await?
        && sess.flow == FLOW_EDITPLAN
        && serde_json::from_str::<EditPlanSession>(&sess.state_json)
            .is_ok_and(|s| s.plan_id == plan_id)
    {
        ctx.repo.delete_setup_session(sess_key).await?;
    }
    Ok(())
}

async fn save_editplan_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &EditPlanSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_EDITPLAN, &state_json, &expires_at)
        .await?;
    Ok(())
}
