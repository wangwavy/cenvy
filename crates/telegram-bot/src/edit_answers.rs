//! Typed answers while changing a plan.

use std::collections::BTreeSet;

use ledger_core::PlanStatus;
use paynow_qr::PayNowProxy;
use storage::{PlanPatch, PlanRecord, SqlExecutor};

use crate::context::{BotContext, BotError, IdGenerator};
use crate::edit_flow::{
    CHANGED_JUST_NOW, EditPlanSession, EditTextField, format_reminder_days_summary, render_menu,
    save_edit, save_editplan_session,
};
use crate::formatting::{
    escape_html, format_sgd_u64, format_short_date, format_short_month_year, format_user_mention,
    parse_bill_day, parse_sgd_to_cents,
};
use crate::prompts::clean_name;
use crate::replies::{message_id_opt, send_force_reply_prompt, send_private_reply};
use crate::schedule::next_bill_date_for_new_day;
use crate::scheduler::catch_up;
use crate::setup_flow::{MAX_SPLIT_SEATS, MIN_SPLIT_SEATS, plan_name_problem};
use crate::telegram_api::{ReplyMarkup, TelegramApi, TelegramMessage};

const MIN_REMINDER_DAY: u16 = 1;
const MAX_REMINDER_DAY: u16 = 60;
const MAX_REMINDER_DAYS_COUNT: usize = 5;

/// Handles the typed answer to a question of the Manage screens.
pub(crate) async fn handle_editplan_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    user_id: i64,
    session_key: &str,
    mut session: EditPlanSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let is_paynow = session.field == EditTextField::PayNow;

    // A PayNow number is taken out of the chat before anything else happens.
    let mut note = "";
    if is_paynow {
        let deleted = ctx.api.delete_message(&chat_id, msg.message_id).await;
        if deleted.is_err() && !is_private {
            note = "\n⚠️ Couldn't auto-delete — please delete your message.";
        }
    }
    let reply_to = (!is_paynow).then_some(msg.message_id);
    let reply = async |text: &str, keyboard: Option<ReplyMarkup>| -> Result<bool, BotError> {
        send_private_reply(
            ctx,
            msg.chat.id,
            is_private,
            Some(user_id),
            text,
            reply_to,
            keyboard,
            true,
        )
        .await?;
        Ok(true)
    };

    let record = ctx.repo.get_plan(&session.plan_id).await?;
    let problem = match &record {
        None => Some("Plan not found.".to_owned()),
        Some(PlanRecord { plan, .. })
            if plan.host_user_id != user_id.to_string()
                || (!is_private && plan.chat_id != chat_id) =>
        {
            Some("Only the plan host can edit this plan.".to_owned())
        }
        Some(PlanRecord { plan, .. }) if plan.status == PlanStatus::Archived => {
            let name = escape_html(&plan.name);
            Some(format!("<b>{name}</b> is archived and can't be edited."))
        }
        Some(_) => None,
    };
    let (Some(record), None) = (record, &problem) else {
        ctx.repo.delete_setup_session(session_key).await?;
        let problem = problem.unwrap_or_default();
        return reply(&format!("{problem}{note}"), None).await;
    };

    let record = catch_up(ctx, record).await?;
    let change = match read_answer(ctx, &record, session.field, text)? {
        Ok(change) => change,
        Err(problem) => {
            // With the number gone there is no message to reply to, so the name says who is asked.
            let question = match &msg.from {
                Some(from) if is_paynow => {
                    let who = format_user_mention(&from.id.to_string(), &from.display_name());
                    format!("{who}: {problem}{note}")
                }
                _ => problem,
            };
            let sent = send_force_reply_prompt(ctx, msg.chat.id, &question, reply_to).await?;
            session.prompt_message_id = message_id_opt(&sent);
            save_editplan_session(ctx, session_key, &session).await?;
            return Ok(true);
        }
    };
    let is_saved = save_edit(ctx, &record, change.what, change.patch).await?;
    ctx.repo.delete_setup_session(session_key).await?;
    if !is_saved {
        return reply(&format!("{CHANGED_JUST_NOW}{note}"), None).await;
    }

    let text = format!("{}{note}", change.confirmation);
    let Some(updated) = ctx.repo.get_plan(&session.plan_id).await? else {
        return reply(&text, None).await;
    };
    let (menu, keyboard) = render_menu(ctx, &updated).await?;
    let keyboard = ReplyMarkup::InlineKeyboard(keyboard);
    reply(&format!("{text}\n\n{menu}"), Some(keyboard)).await
}

/// What a typed answer changes.
struct Change {
    what: &'static str,
    patch: PlanPatch,
    confirmation: String,
}

/// Reads an answer. The inner error says what is wrong with it, and asks again.
fn read_answer<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
    field: EditTextField,
    text: &str,
) -> Result<Result<Change, String>, BotError> {
    let patch = PlanPatch::default();
    let (what, patch, confirmation) = match field {
        EditTextField::Name => {
            let name = clean_name(text);
            if let Some(problem) = plan_name_problem(&name) {
                return Ok(Err(problem));
            }
            let confirmation = format!("✅ Renamed to <b>{}</b>.", escape_html(&name));
            let name = Some(name);
            ("Name", PlanPatch { name, ..patch }, confirmation)
        }
        EditTextField::Price => {
            let Some(cents) = parse_sgd_to_cents(text) else {
                let problem =
                    "Invalid SGD amount. Reply with a number like <code>20.00</code> (or /cancel).";
                return Ok(Err(problem.to_owned()));
            };
            let confirmation = format!(
                "✅ <b>{}</b> is now <b>{}</b>.{} I don't tell your friends, so let them know.",
                escape_html(&record.plan.name),
                format_sgd_u64(cents),
                if record.last_billed_date.is_some() {
                    " It counts from the next bill. Bills already sent stay as they are."
                } else {
                    ""
                }
            );
            let total_cents = Some(cents);
            let patch = PlanPatch {
                total_cents,
                ..patch
            };
            ("Price", patch, confirmation)
        }
        EditTextField::AnchorDay => {
            let Some((day, _)) = parse_bill_day(text) else {
                let problem =
                    "Reply with a day from <code>1</code> to <code>31</code> (or /cancel).";
                return Ok(Err(problem.to_owned()));
            };
            let (old_date, today) = (record.plan.next_bill_date, ctx.today_sgt());
            let new_date = next_bill_date_for_new_day(record, today, day)?;
            let was_billed = record.last_billed_date.is_some_and(|last| last >= old_date);
            let note = if new_date == today {
                " It goes out today.".to_string()
            } else if new_date.cycle_key() > old_date.cycle_key() && !was_billed {
                // The new day is over already, so the bill that was coming up falls away.
                format!(
                    "\n⚠️ That day has passed, so there is no bill for <b>{}</b>. Pick a later day to still send it.",
                    format_short_month_year(old_date)
                )
            } else {
                String::new()
            };
            let confirmation = format!(
                "✅ Bill day set to <b>Day {day}</b> (next bill {}).{note}",
                format_short_date(new_date)
            );
            let patch = PlanPatch {
                anchor_day: Some(day),
                next_bill_date: Some(new_date),
                only_if_next_bill_is: Some(old_date),
                ..patch
            };
            ("Bill day", patch, confirmation)
        }
        EditTextField::SplitSeats => {
            let seats = text.parse::<u32>().ok();
            let seats = seats.filter(|n| (MIN_SPLIT_SEATS..=MAX_SPLIT_SEATS).contains(n));
            let confirmation = match seats {
                Some(n) => format!("✅ The bill is split between <b>{n}</b>."),
                None if text.eq_ignore_ascii_case("auto") => {
                    "✅ The bill is split between <b>whoever joins</b>.".to_owned()
                }
                None => {
                    return Ok(Err(format!(
                        "Reply with a number from <code>{MIN_SPLIT_SEATS}</code> to <code>{MAX_SPLIT_SEATS}</code>, or <code>auto</code> (or /cancel)."
                    )));
                }
            };
            let split_seats = Some(seats);
            let patch = PlanPatch {
                split_seats,
                ..patch
            };
            ("Seats", patch, confirmation)
        }
        EditTextField::PayNow => {
            let Ok(proxy) = PayNowProxy::parse(text) else {
                let problem =
                    "Enter a valid SG mobile (8 digits starting with 8 or 9) or UEN (or /cancel).";
                return Ok(Err(problem.to_owned()));
            };
            let masked = escape_html(&proxy.mask());
            let confirmation = format!("✅ PayNow updated to <code>{masked}</code>.");
            let proxy = Some(proxy);
            ("PayNow", PlanPatch { proxy, ..patch }, confirmation)
        }
        EditTextField::Reminders => {
            let Some(days) = parse_reminder_days(text) else {
                return Ok(Err(format!(
                    "Reply with 1–{MAX_REMINDER_DAYS_COUNT} days ({MIN_REMINDER_DAY}–{MAX_REMINDER_DAY}, e.g. <code>3, 7, 14</code>) or <code>off</code> (or /cancel)."
                )));
            };
            let summary = format_reminder_days_summary(&days);
            let confirmation = format!("✅ Reminders updated to <b>{summary}</b>.");
            let reminder_days = Some(days);
            let patch = PlanPatch {
                reminder_days,
                ..patch
            };
            ("Reminders", patch, confirmation)
        }
    };
    Ok(Ok(Change {
        what,
        patch,
        confirmation,
    }))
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
