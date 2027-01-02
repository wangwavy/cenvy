//! The buttons of the Manage screens.

use std::borrow::Cow;
use std::fmt::Write as _;

use ledger_core::{
    MemberStatus, PlanStatus, RoundingMode, advance_cycle_date, compute_member_balances,
    rewind_cycle_date,
};
use serde::{Deserialize, Serialize};
use storage::{PlanPatch, PlanRecord, SqlExecutor};

use crate::access::plan_for_host;
use crate::commands::plan_has_dm_members;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::edit_menu::{
    build_edit_plan_keyboard, build_single_plan_edit_keyboard, edit_button, edit_cadence_keyboard,
    edit_seats_keyboard, keyboard_of, render_cost_split_menu, render_edit_plan_menu,
    render_plan_group_menu, render_schedule_menu,
};
use crate::formatting::{
    cadence_label, escape_html, format_sgd, format_sgd_u64, format_short_date, format_user_mention,
};
use crate::move_plan::handle_leave_group_callback;
use crate::prompts::paynow_promise;
use crate::replies::{
    answer_callback, dm_edit_message_id, edit_or_send_private, message_id_opt,
    send_force_reply_prompt,
};
use crate::schedule::earliest_next_bill_date;
use crate::scheduler::catch_up;
use crate::setup_flow::{
    MAX_PLAN_NAME_CHARS, MAX_SPLIT_SEATS, MIN_SPLIT_SEATS, SETUP_SESSION_TTL_SECS,
    parse_cadence_value, setup_session_key,
};
use crate::telegram_api::{
    InlineKeyboardMarkup, TelegramApi, TelegramCallbackQuery, TelegramMessage,
};

pub(crate) const FLOW_EDITPLAN: &str = "editplan";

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

/// A question about a plan that waits for a typed answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct EditPlanSession {
    pub(crate) plan_id: String,
    #[serde(default)]
    pub(crate) field: EditTextField,
    #[serde(default)]
    pub(crate) prompt_message_id: Option<i64>,
}

/// Handles one button of the Manage screens. `field` says which.
pub(crate) async fn handle_edit_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    plan_id: &str,
    field: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(msg) = &query.message else {
        let text = "Message no longer available.";
        return answer_callback(ctx, &query.id, text, true, answered).await;
    };
    let refusal = "Only the plan host can edit this plan.";
    let Some(record) = plan_for_host(query, ctx, plan_id, refusal, answered).await? else {
        return Ok(());
    };
    let plan = &record.plan;
    let is_private = msg.chat.chat_type == "private";
    if plan.status == PlanStatus::Archived {
        drop_question_about(ctx, msg.chat.id, query.from.id, plan_id).await?;
        return answer_callback(ctx, &query.id, "Plan is archived.", true, answered).await;
    }
    let record = catch_up(ctx, record).await?;
    let plan = &record.plan;

    let mention = format_user_mention(&plan.host_user_id, &query.from.display_name());
    let name = escape_html(&plan.name);
    let button = |label: &str, field: &str| edit_button(plan_id, label, field);

    // Skip, Undo Skip, and Bill Sooner carry the bill date they were offered for, e.g.
    // `skipok_2027-02-05`. If the date has moved since, the tap is a repeat or the button is old,
    // so nothing is changed.
    let old_date = plan.next_bill_date;
    let (field, offered_for) = match field.split_once('_') {
        Some((action @ ("skipok" | "rewind" | "unskip" | "sooner"), date)) => (action, Some(date)),
        _ => (field, None),
    };
    if offered_for.is_some_and(|date| date != old_date.to_string()) {
        let toast = format!("Next bill is {}.", format_short_date(old_date));
        return show_menu(ctx, query, msg, plan_id, &toast, answered).await;
    }
    if matches!(field, "skip" | "skipok" | "rewind" | "unskip" | "sooner")
        && plan.status != PlanStatus::Active
    {
        let text = "Only active plans can do that.";
        return answer_callback(ctx, &query.id, text, true, answered).await;
    }

    // Each of these asks for a typed answer: what it is about, the toast, and the question.
    let question = match field {
        "name" => Some((
            EditTextField::Name,
            "Reply with new plan name.",
            format!(
                "<b>New name for {name}</b>\n{mention}, reply with the new plan name (1–{MAX_PLAN_NAME_CHARS} chars · /cancel to stop):"
            ),
        )),
        "price" => Some((
            EditTextField::Price,
            "Reply with new SGD total.",
            format!(
                "<b>New price for {name}</b> (now <b>{}</b>)\n{mention}, reply with new SGD total (e.g. <code>20.00</code> · /cancel to stop):",
                format_sgd_u64(plan.total_cents)
            ),
        )),
        "day" => Some((
            EditTextField::AnchorDay,
            "Reply with billing day (1–31).",
            format!(
                "<b>Billing day for {name}</b> (now Day {})\n{mention}, reply with a day from <code>1</code> to <code>31</code> (or /cancel):",
                plan.anchor_day
            ),
        )),
        "seats_custom" => Some((
            EditTextField::SplitSeats,
            "Reply with the number of people.",
            format!(
                "<b>👥 How many people share {name}?</b>\n{mention}, reply with a number from <code>{MIN_SPLIT_SEATS}</code> to <code>{MAX_SPLIT_SEATS}</code>, or <code>auto</code> (or /cancel):"
            ),
        )),
        "paynow" => Some((
            EditTextField::PayNow,
            "Reply with new PayNow mobile or UEN.",
            format!(
                "<b>💳 PayNow for {name}</b>\n{mention}, reply with new PayNow mobile or UEN.\n{}",
                paynow_promise(is_private)
            ),
        )),
        "rem" => Some((
            EditTextField::Reminders,
            "Reply with reminder days or off.",
            format!(
                "<b>🔔 Reminders for {name}</b> (now: {})\n{mention}, how many days after the bill should reminders go out? Reply like <code>3, 7, 14</code>, or <code>off</code> (or /cancel).",
                format_reminder_days_summary(&plan.reminder_days)
            ),
        )),
        _ => None,
    };
    if let Some((field, toast, text)) = question {
        answer_callback(ctx, &query.id, toast, false, answered).await?;
        let sent = send_force_reply_prompt(ctx, msg.chat.id, &text, None).await?;
        let session = EditPlanSession {
            plan_id: plan_id.to_owned(),
            field,
            prompt_message_id: message_id_opt(&sent),
        };
        let key = setup_session_key(msg.chat.id, query.from.id);
        return save_editplan_session(ctx, &key, &session).await;
    }

    match field {
        "dms" | "dmsok" => {
            let confirmed = field == "dmsok";
            handle_leave_group_callback(query, ctx, &record, msg, confirmed, answered).await
        }
        // "fields" / "seat" / "rnd" are buttons from menus sent before the last update.
        "menu" | "fields" | "seat" | "rnd" => {
            let (text, keyboard) = render_menu(ctx, &record).await?;
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "", false, answered).await
        }
        "sec_split" => {
            let (text, keyboard) = render_cost_split_menu(&record);
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "", false, answered).await
        }
        "sec_sched" => {
            let (text, keyboard) = render_schedule_menu(&record);
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "", false, answered).await
        }
        "sec_plan" | "more" => {
            let (text, keyboard) = render_plan_group_menu(&record, ctx.bot_username);
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "", false, answered).await
        }
        "skip" => {
            let new_date = advance_cycle_date(plan.anchor_day, old_date, plan.cadence)?;
            let (old_short, new_short) = (format_short_date(old_date), format_short_date(new_date));
            let text = format!(
                "⏭ <b>Skip Next Bill?</b>\n<b>{name}</b>: <code>{old_short}</code> → <code>{new_short}</code>\nNo one will be billed for {old_short}."
            );
            let yes = button("✅ Yes, Skip", &format!("skipok_{old_date}"));
            let keyboard = keyboard_of([vec![yes, button("⬅️ Back", "menu")]]);
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "", false, answered).await
        }
        "skipok" | "rewind" | "unskip" | "sooner" => {
            let step = |date| advance_cycle_date(plan.anchor_day, date, plan.cadence);
            let (new_date, event, still_skips) = if field == "skipok" {
                (step(old_date)?, "bill_skipped", true)
            } else {
                let today = ctx.today_sgt();
                let earliest =
                    earliest_next_bill_date(&record, today, plan.anchor_day, plan.cadence)?;
                if old_date <= earliest {
                    let text = "Already on the earliest upcoming bill date.";
                    return answer_callback(ctx, &query.id, text, true, answered).await;
                }
                if matches!(field, "unskip" | "rewind") {
                    if !record.is_skipping() {
                        let text = "No skipped bill to undo.";
                        return show_menu(ctx, query, msg, plan_id, text, answered).await;
                    }
                    // Skips are undone one by one; clear `skipped_until` once back at earliest.
                    let rewound =
                        rewind_cycle_date(plan.anchor_day, old_date, plan.cadence)?.max(earliest);
                    (rewound, "bill_rewound", rewound > earliest)
                } else {
                    if record.is_skipping() {
                        let text = "Use Undo Skip to undo a skipped bill.";
                        return show_menu(ctx, query, msg, plan_id, text, answered).await;
                    }
                    (earliest, "bill_rewound", false)
                }
            };
            let patch = PlanPatch {
                next_bill_date: Some(new_date),
                skipped_until: Some(still_skips.then_some(new_date)),
                only_if_next_bill_is: Some(old_date),
                ..PlanPatch::default()
            };
            if !ctx.repo.update_plan(plan_id, &patch, ctx.now_iso).await? {
                return show_menu(ctx, query, msg, plan_id, CHANGED_JUST_NOW, answered).await;
            }
            let (old_short, new_short) = (format_short_date(old_date), format_short_date(new_date));
            let detail = Some(format!("{old_short} → {new_short}"));
            let host = Some(plan.host_user_id.as_str());
            log_plan_activity(ctx, plan_id, event, host, None, None, detail).await;
            let toast = if event == "bill_skipped" {
                format!("Skipped → next bill {new_short}.")
            } else if record.is_skipping() {
                format!("Skip undone. Next bill {new_short}.")
            } else {
                format!("Next bill {new_short}.")
            };
            show_menu(ctx, query, msg, plan_id, &toast, answered).await
        }
        "cad" => {
            let text = format!(
                "<b>🔁 How often is {name} billed?</b>\nNow: <b>{}</b>",
                cadence_label(plan.cadence)
            );
            let keyboard = edit_cadence_keyboard(plan_id);
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "", false, answered).await
        }
        "cad_monthly" | "cad_quarterly" | "cad_semiannual" | "cad_yearly" => {
            let Some(cadence) = parse_cadence_value(&field["cad_".len()..]) else {
                return answer_callback(ctx, &query.id, "Invalid cadence.", true, answered).await;
            };
            if cadence != plan.cadence {
                // The time until the next bill is paid for already, so its date stays.
                let patch = PlanPatch {
                    cadence: Some(cadence),
                    ..PlanPatch::default()
                };
                save_edit(ctx, &record, "Cadence", patch).await?;
            }
            let toast = format!(
                "{}. The next bill is still {}, for {}.",
                cadence_label(cadence),
                format_short_date(old_date),
                format_sgd_u64(plan.total_cents)
            );
            show_schedule(ctx, query, msg, plan_id, &toast, answered).await
        }
        "seats" => {
            let current = match plan.split_seats {
                Some(n) => format!("{n} people"),
                None => "whoever joins".to_string(),
            };
            let text = format!(
                "<b>👥 How many people share {name}?</b>\nNow: <b>{current}</b>\n\nPick a number to keep each share the same, even while fewer have joined."
            );
            let keyboard = edit_seats_keyboard(plan_id);
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "", false, answered).await
        }
        other if other.starts_with("seats_") => {
            let (seats, toast) = match &other["seats_".len()..] {
                "auto" => (None, "Split between whoever joins".to_owned()),
                n => {
                    let n = n.parse::<u32>().ok();
                    let n = n.filter(|n| (MIN_SPLIT_SEATS..=MAX_SPLIT_SEATS).contains(n));
                    let Some(n) = n else {
                        let text = "Invalid seats option.";
                        return answer_callback(ctx, &query.id, text, true, answered).await;
                    };
                    (Some(n), format!("Split between {n}"))
                }
            };
            let patch = PlanPatch {
                split_seats: Some(seats),
                ..PlanPatch::default()
            };
            save_edit(ctx, &record, "Seats", patch).await?;
            show_cost_split(ctx, query, msg, plan_id, &toast, answered).await
        }
        // The button names the value it sets, so that a double tap does not flip it back.
        "seat_yes" | "seat_no" => {
            let pays = field == "seat_yes";
            let (status, toast) = if pays {
                (MemberStatus::Active, "You now pay a share.")
            } else {
                (MemberStatus::Removed, "You no longer pay a share.")
            };
            ctx.repo
                .upsert_plan_member(plan_id, &plan.host_user_id, status, ctx.now_iso)
                .await?;
            let patch = PlanPatch {
                host_participates: Some(pays),
                ..PlanPatch::default()
            };
            save_edit(ctx, &record, "Host share", patch).await?;
            show_cost_split(ctx, query, msg, plan_id, toast, answered).await
        }
        "rnd_up" | "rnd_turns" => {
            let (mode, toast) = if field == "rnd_up" {
                (RoundingMode::HostSafeCeil, "Everyone rounds up 1¢.")
            } else {
                let toast = "You all take turns paying the extra 1¢.";
                (RoundingMode::FairRotation, toast)
            };
            let patch = PlanPatch {
                rounding_mode: Some(mode),
                ..PlanPatch::default()
            };
            save_edit(ctx, &record, "Odd cents", patch).await?;
            show_cost_split(ctx, query, msg, plan_id, toast, answered).await
        }
        // An old button must not run a resume on a plan that is already active, because that would
        // step over a bill that is due but not sent yet.
        "pause" if plan.status == PlanStatus::Paused => {
            let toast = "Plan is already paused.";
            show_menu(ctx, query, msg, plan_id, toast, answered).await
        }
        "resume" if plan.status == PlanStatus::Active => {
            let toast = "Plan is already active.";
            show_menu(ctx, query, msg, plan_id, toast, answered).await
        }
        "pause" => {
            save_status(ctx, &record, PlanStatus::Paused, None).await?;
            show_menu(ctx, query, msg, plan_id, "Plan paused.", answered).await
        }
        "resume" => {
            let mut next = old_date;
            while next < ctx.today_sgt() {
                next = advance_cycle_date(plan.anchor_day, next, plan.cadence)?;
            }
            save_status(ctx, &record, PlanStatus::Active, Some(next)).await?;
            show_menu(ctx, query, msg, plan_id, "Plan resumed.", answered).await
        }
        "arch" => {
            let entries = ctx.repo.list_ledger_entries(plan_id).await?;
            let outstanding = compute_member_balances(&entries)?
                .values()
                .filter(|&&cents| cents > 0)
                .fold(0_i64, |sum, &cents| sum.saturating_add(cents));
            let unpaid = if outstanding > 0 {
                format!(
                    "\n\n<b>{}</b> is still unpaid. The plan stays in /status until you settle it.",
                    format_sgd(outstanding)
                )
            } else {
                String::new()
            };
            let text = format!(
                "⚠️ Archive <b>{name}</b>?\nNo more bills or reminders will be sent, and you can't undo this. To stop for a while, use Pause.{unpaid}"
            );
            let yes = button("🗄 Yes, Archive", "archok");
            let keyboard = keyboard_of([vec![yes], vec![button("⬅️ Back", "sec_plan")]]);
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "", false, answered).await
        }
        "archok" => {
            save_status(ctx, &record, PlanStatus::Archived, None).await?;
            drop_question_about(ctx, msg.chat.id, query.from.id, plan_id).await?;

            let chat_id = msg.chat.id.to_string();
            let host = &plan.host_user_id;
            let mut others = if is_private {
                ctx.repo.list_plans_for_user(host).await?
            } else {
                ctx.repo.list_plans_by_chat(&chat_id, false).await?
            };
            others
                .retain(|p| p.plan.host_user_id == *host && p.plan.status != PlanStatus::Archived);
            let text = match &others[..] {
                [] => format!("🗄 <b>{name}</b> archived."),
                [only] => {
                    let (menu, _) = render_menu(ctx, only).await?;
                    format!("🗄 <b>{name}</b> archived.\n\n{menu}")
                }
                _ => format!("<b>Manage Plan</b>\n🗄 <b>{name}</b> archived."),
            };
            let keyboard = build_edit_plan_keyboard(&others, ctx.today_sgt());
            show(ctx, query, msg, text, keyboard).await?;
            answer_callback(ctx, &query.id, "Plan archived.", false, answered).await
        }
        _ => {
            let text = "This button is from an old menu. Send /editplan for a new one.";
            answer_callback(ctx, &query.id, text, true, answered).await
        }
    }
}

/// Strips `<b>` / `</b>` without allocating when neither tag is present.
pub(crate) fn strip_bold_tags(line: &str) -> Cow<'_, str> {
    if line.contains("<b>") || line.contains("</b>") {
        Cow::Owned(line.replace("<b>", "").replace("</b>", ""))
    } else {
        Cow::Borrowed(line)
    }
}

/// Returns whether `msg` has the shape of a public `/status` or billing card that others in the
/// group read, so emoji- or prefix-spoofed plan names never pass group in-place edit guards.
pub(crate) fn looks_like_public_plan_card(msg: &TelegramMessage) -> bool {
    let mut lines = msg.text.as_deref().unwrap_or_default().lines();
    let first = strip_bold_tags(lines.next().unwrap_or_default().trim());
    let first_no_status = first
        .strip_suffix(" [Paused]")
        .or_else(|| first.strip_suffix(" [Archived]"))
        .unwrap_or(&first);
    if [" · Monthly", " · Quarterly", " · Half-Yearly", " · Yearly"]
        .iter()
        .any(|suffix| first_no_status.ends_with(suffix))
    {
        return true;
    }
    let second = strip_bold_tags(lines.next().unwrap_or_default().trim());
    second.starts_with("Total: ") && second.contains("• PayNow:")
}

/// Returns whether a message in a group is one of these screens, and not one that others read.
pub(crate) fn is_manage_screen(msg: &TelegramMessage) -> bool {
    const PREFIXES: [&str; 12] = [
        "Manage Plan — ",
        "Manage › Cost & Split — ",
        "Manage › Schedule — ",
        "Manage › Plan & Group — ",
        "⚙️ Manage Plan",
        "🔁 How often is ",
        "👥 How many people share ",
        "⏭ Skip Next Bill?",
        "⚠️ Archive ",
        "💬 Use ",
        "📜 Recent Activity",
        "🔔 Reminders",
    ];
    if !msg.photo.is_empty() || looks_like_public_plan_card(msg) {
        return false;
    }
    let plain_first = strip_bold_tags(
        msg.text
            .as_deref()
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .trim(),
    );
    plain_first == "Manage Plan"
        || PREFIXES
            .iter()
            .any(|prefix| plain_first.starts_with(prefix))
        || ((plain_first.starts_with("⏸ ")
            || plain_first.starts_with("▶️ ")
            || plain_first.starts_with("🗄 "))
            && (plain_first.ends_with(" paused.")
                || plain_first.ends_with(" resumed.")
                || plain_first.ends_with(" archived.")))
}

pub(crate) const CHANGED_JUST_NOW: &str = "The plan changed just now. Please try again.";

/// Saves a change the host made, and notes `what` changed in the plan's activity. Returns `false`
/// if the patch was meant for another next bill date.
pub(crate) async fn save_edit<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
    what: &str,
    patch: PlanPatch,
) -> Result<bool, BotError> {
    let plan = &record.plan;
    if !ctx.repo.update_plan(&plan.id, &patch, ctx.now_iso).await? {
        return Ok(false);
    }
    let host = Some(plan.host_user_id.as_str());
    let new_price = patch.total_cents.and_then(|cents| cents.try_into().ok());
    let what = Some(what.to_owned());
    log_plan_activity(ctx, &plan.id, "plan_edited", host, None, new_price, what).await;
    Ok(true)
}

async fn save_status<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
    status: PlanStatus,
    next_bill_date: Option<ledger_core::CivilDate>,
) -> Result<(), BotError> {
    let plan = &record.plan;
    let patch = PlanPatch {
        status: Some(status),
        next_bill_date,
        ..PlanPatch::default()
    };
    ctx.repo.update_plan(&plan.id, &patch, ctx.now_iso).await?;
    let event = match status {
        PlanStatus::Active => "plan_resumed",
        PlanStatus::Paused => "plan_paused",
        PlanStatus::Archived => "plan_archived",
    };
    let host = Some(plan.host_user_id.as_str());
    log_plan_activity(ctx, &plan.id, event, host, None, None, None).await;
    Ok(())
}

/// Puts a Manage screen in place of another Manage screen, or sends a private reply if tapped on
/// a public group message (e.g. billing card).
async fn show_with_cq<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    msg: &TelegramMessage,
    callback_query_id: Option<&str>,
    text: String,
    keyboard: InlineKeyboardMarkup,
) -> Result<(), BotError> {
    edit_or_send_private(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        query.from.id,
        callback_query_id,
        manage_replace_id(msg),
        text,
        Some(keyboard),
    )
    .await?;
    Ok(())
}

async fn show<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    msg: &TelegramMessage,
    text: String,
    keyboard: InlineKeyboardMarkup,
) -> Result<(), BotError> {
    show_with_cq(ctx, query, msg, Some(&query.id), text, keyboard).await
}

/// Writes the Manage screen of one plan.
pub(crate) async fn render_menu<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
) -> Result<(String, InlineKeyboardMarkup), BotError> {
    let members = ctx.repo.list_plan_members(&record.plan.id).await?;
    let has_dm_members = plan_has_dm_members(ctx, &record.plan, &members).await?;
    let text = render_edit_plan_menu(record, &members, has_dm_members);
    Ok((
        text,
        build_single_plan_edit_keyboard(record, ctx.today_sgt()),
    ))
}

/// Shows the Manage screen with the values as they are now.
async fn show_menu<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    msg: &TelegramMessage,
    plan_id: &str,
    toast: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let cq_id = if !toast.is_empty() {
        // Show the toast first so an ephemeral group reply cannot consume `query.id` before it.
        answer_callback(ctx, &query.id, toast, false, answered).await?;
        None
    } else {
        Some(query.id.as_str())
    };
    if let Some(record) = ctx.repo.get_plan(plan_id).await? {
        let (text, keyboard) = render_menu(ctx, &record).await?;
        // The change is already saved. Reporting a failed redraw as an error would invite a second
        // tap.
        let _ = show_with_cq(ctx, query, msg, cq_id, text, keyboard).await;
    }
    if !*answered {
        answer_callback(ctx, &query.id, "", false, answered).await?;
    }
    Ok(())
}

pub(crate) fn manage_replace_id(msg: &TelegramMessage) -> i64 {
    let is_private = msg.chat.chat_type == "private";
    if dm_edit_message_id(msg).is_some() || (!is_private && is_manage_screen(msg)) {
        msg.message_id
    } else {
        0
    }
}

/// Shows the `Manage › Cost & Split` sub-screen with current values.
async fn show_cost_split<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    msg: &TelegramMessage,
    plan_id: &str,
    toast: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let cq_id = if !toast.is_empty() {
        answer_callback(ctx, &query.id, toast, false, answered).await?;
        None
    } else {
        Some(query.id.as_str())
    };
    if let Some(record) = ctx.repo.get_plan(plan_id).await? {
        let (text, keyboard) = render_cost_split_menu(&record);
        let _ = show_with_cq(ctx, query, msg, cq_id, text, keyboard).await;
    }
    if !*answered {
        answer_callback(ctx, &query.id, "", false, answered).await?;
    }
    Ok(())
}

/// Shows the `Manage › Schedule` sub-screen with current values.
async fn show_schedule<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    msg: &TelegramMessage,
    plan_id: &str,
    toast: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let cq_id = if !toast.is_empty() {
        answer_callback(ctx, &query.id, toast, false, answered).await?;
        None
    } else {
        Some(query.id.as_str())
    };
    if let Some(record) = ctx.repo.get_plan(plan_id).await? {
        let (text, keyboard) = render_schedule_menu(&record);
        let _ = show_with_cq(ctx, query, msg, cq_id, text, keyboard).await;
    }
    if !*answered {
        answer_callback(ctx, &query.id, "", false, answered).await?;
    }
    Ok(())
}

pub(crate) fn format_reminder_days_summary(days: &[u16]) -> String {
    if days.is_empty() {
        return "Off".to_string();
    }
    let mut out = String::new();
    for (i, day) in days.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{day}");
    }
    out.push_str(" days after the bill");
    out
}

/// Forgets a question about a plan that can't be changed any more.
async fn drop_question_about<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    user_id: i64,
    plan_id: &str,
) -> Result<(), BotError> {
    let key = setup_session_key(chat_id, user_id);
    if let Some(session) = ctx.repo.get_setup_session(&key, ctx.now_iso).await?
        && session.flow == FLOW_EDITPLAN
        && serde_json::from_str::<EditPlanSession>(&session.state_json)
            .is_ok_and(|s| s.plan_id == plan_id)
    {
        ctx.repo.delete_setup_session(&key).await?;
    }
    Ok(())
}

pub(crate) async fn save_editplan_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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
