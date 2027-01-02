use std::collections::BTreeSet;
use std::fmt::Write as _;

use ledger_core::{
    CivilDate, LedgerEntry, LedgerEntryKind, MemberStatus, Plan, PlanMember, PlanStatus,
    compute_member_balances, preview_member_share_cents,
};
use storage::{PlanRecord, SqlExecutor, StorageError};

use crate::access::{is_other_group, plan_for_host};
use crate::add_member::ask_for_members;
use crate::billing::{
    charges_ahead, private_pay_keyboard, refresh_cycle_summary_card, tell_member_of_entry,
};
use crate::callbacks::CallbackAction;
use crate::commands::{count_active_slots, invite_button_row};
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::edit_flow::{looks_like_public_plan_card, strip_bold_tags};
use crate::formatting::{
    balance_label, clip_lines, escape_html, format_sgd, format_sgd_abs, format_sgd_u64,
    format_short_month_year, format_user_mention, format_user_mention_with_username, member_label,
    member_labels, month_label, people_sharing,
};
use crate::keyboard::label_with_name;
use crate::member_forms::{
    FLOW_MEMBER_CHARGE, FLOW_MEMBER_CREDIT, FLOW_MEMBER_NICKNAME, MAX_NICKNAME_CHARS,
    MemberFormSession, save_member_form,
};
use crate::outgoing::{has_dms, send_dm, tell_host};
use crate::reach::load_reach;
use crate::replies::{
    answer_callback, dm_edit_message_id, edit_or_send, edit_or_send_private, message_id_opt,
    send_force_reply_prompt, send_private_reply_for_callback,
};
use crate::setup_flow::{back_to_plan_button, callback_button, setup_session_key};
use crate::telegram_api::{
    InlineKeyboardButton, InlineKeyboardMarkup, ReplyMarkup, TelegramApi, TelegramCallbackQuery,
    TelegramMessage,
};

/// Telegram allows 100 buttons under a message, and the list needs a few for itself.
const MAX_MEMBER_LIST_BUTTONS: usize = 90;
/// Marks a charge the host added on top of the bill.
pub(crate) const EXTRA_CHARGE_NOTE: &str = "Extra charge by host";
/// Marks money that the host took back after recording a payment by mistake.
pub(crate) const UNDONE_PAYMENT_NOTE: &str = "Payment undone by host";
/// How long a recorded payment can be taken back with one tap.
const UNDO_PAYMENT_SECS: i64 = 24 * 60 * 60;
/// Handles all `CallbackAction::MemberAction` host member management callbacks.
pub async fn handle_member_action_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    action: &str,
    target_uid: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(msg) = &cq.message else {
        answer_callback(ctx, &cq.id, "Message no longer available.", true, answered).await?;
        return Ok(());
    };

    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = cq.from.id.to_string();

    let refusal = "Only the plan host can manage members.";
    let Some(plan_record) = plan_for_host(cq, ctx, plan_id, refusal, answered).await? else {
        return Ok(());
    };

    // Money that was still owed when a plan was archived can come in later.
    let undo = action.strip_prefix("un").map(str::parse::<usize>);
    let extra = action.strip_prefix("cx").map(str::parse::<usize>);
    let works_when_archived =
        matches!(action, "list" | "v" | "bal" | "mp" | "cr") || undo.is_some();
    if !works_when_archived && plan_record.plan.status == PlanStatus::Archived {
        return answer_callback(ctx, &cq.id, "Plan is archived.", true, answered).await;
    }

    match action {
        "list" => {
            // Looking up where people are can take a moment.
            answer_callback(ctx, &cq.id, "", false, answered).await?;
            let (text, kb) = render_members_list(ctx, &plan_record).await?;
            if let Some(mid) = dm_edit_message_id(msg) {
                edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
            } else {
                let replace_in_place = is_member_screen(msg)
                    || (msg.photo.is_empty() && crate::edit_flow::is_manage_screen(msg));
                if replace_in_place {
                    edit_or_send_private(
                        ctx,
                        chat_id,
                        is_private,
                        cq.from.id,
                        None,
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
                        Some(cq.from.id),
                        None,
                        &text,
                        None,
                        Some(ReplyMarkup::InlineKeyboard(kb)),
                        true,
                    )
                    .await?;
                }
            }
        }
        "v" => {
            if !show_member(ctx, cq, msg, &plan_record, target_uid, Some(&cq.id)).await? {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            }
            answer_callback(ctx, &cq.id, "", false, answered).await?;
        }
        "bal" => {
            if target_uid == plan_record.plan.host_user_id {
                let text = "To change your own share, use Manage → Cost & Split.";
                return answer_callback(ctx, &cq.id, text, true, answered).await;
            }
            let Some((text, kb)) =
                render_member_balance_view(ctx, &plan_record, target_uid).await?
            else {
                return answer_callback(ctx, &cq.id, "Member not found.", true, answered).await;
            };
            replace_member_screen(ctx, cq, msg, text, kb).await?;
            answer_callback(ctx, &cq.id, "", false, answered).await?;
        }
        "cfg" => {
            if target_uid == plan_record.plan.host_user_id {
                let text = "To change your own share, use Manage → Cost & Split.";
                return answer_callback(ctx, &cq.id, text, true, answered).await;
            }
            let Some((text, kb)) =
                render_member_settings_view(ctx, &plan_record, target_uid).await?
            else {
                return answer_callback(ctx, &cq.id, "Member not found.", true, answered).await;
            };
            replace_member_screen(ctx, cq, msg, text, kb).await?;
            answer_callback(ctx, &cq.id, "", false, answered).await?;
        }
        "mp" => {
            let entries = ctx.repo.list_ledger_entries(plan_id).await?;
            let balances = compute_member_balances(&entries)?;
            let bal = balances.get(target_uid).copied().unwrap_or(0);
            if bal <= 0 {
                answer_callback(ctx, &cq.id, "Already settled.", false, answered).await?;
                return Ok(());
            }
            // The screen may be older than the newest bill. Settle only what it showed.
            let shown = msg.text.as_deref().and_then(shown_debt);
            if shown.is_some_and(|shown| shown != format_sgd(bal)) {
                let text = format!(
                    "The balance is now {}. Check it and tap again.",
                    format_sgd(bal)
                );
                answer_callback(ctx, &cq.id, &text, true, answered).await?;
                let _ = show_member(ctx, cq, msg, &plan_record, target_uid, None).await;
                return Ok(());
            }

            let entry = LedgerEntry {
                id: ctx.ids.next_id("led"),
                plan_id: plan_id.to_owned(),
                cycle_id: None,
                member_user_id: target_uid.to_owned(),
                kind: LedgerEntryKind::PaymentConfirmed,
                amount_cents: bal,
                note: Some("Marked paid by host".to_string()),
                actor_user_id: caller_id.clone(),
                created_at: ctx.now_iso.to_owned(),
            };
            let settled = ctx
                .repo
                .mark_member_paid_atomic(&entry, &caller_id, ctx.now_iso)
                .await?;
            if !settled {
                answer_callback(ctx, &cq.id, "Already settled.", false, answered).await?;
                return Ok(());
            }

            log_plan_activity(
                ctx,
                plan_id,
                "marked_paid",
                Some(&caller_id),
                Some(target_uid),
                Some(bal),
                None,
            )
            .await;
            let text = format!("Marked {} paid!", format_sgd(bal));
            answer_callback(ctx, &cq.id, &text, false, answered).await?;
            let _ = show_member(ctx, cq, msg, &plan_record, target_uid, None).await;

            if target_uid != plan_record.plan.host_user_id && has_dms(ctx, target_uid).await {
                let dm_text = format!(
                    "✅ Marked paid: <b>{}</b> for <b>{}</b>.",
                    format_sgd(bal),
                    escape_html(&plan_record.plan.name),
                );
                let _ = send_dm(ctx, target_uid, dm_text, None).await;
            }
            let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
        }
        // The number is how many entries the member had when the button was made, so an old button
        // or a double tap takes nothing back.
        _ if let Some(known_entries) = undo => {
            let entries = ctx.repo.list_ledger_entries(plan_id).await?;
            let payment = undoable_payment(ctx, &plan_record.plan, &entries, target_uid)
                .filter(|(_, count)| known_entries.as_ref() == Ok(count));
            let undone = match payment {
                Some((payment, count)) => {
                    let entry = LedgerEntry {
                        id: ctx.ids.next_id("led"),
                        kind: LedgerEntryKind::Adjustment,
                        note: Some(UNDONE_PAYMENT_NOTE.to_owned()),
                        actor_user_id: caller_id.clone(),
                        created_at: ctx.now_iso.to_owned(),
                        ..payment.clone()
                    };
                    let saved = ctx.repo.append_entry_if_unchanged(&entry, count).await?;
                    saved.then_some(entry)
                }
                None => None,
            };
            let Some(entry) = undone else {
                let text = "Something changed since, so nothing was undone.";
                answer_callback(ctx, &cq.id, text, true, answered).await?;
                let _ = show_member(ctx, cq, msg, &plan_record, target_uid, None).await;
                return Ok(());
            };
            log_plan_activity(
                ctx,
                plan_id,
                "payment_undone",
                Some(&caller_id),
                Some(target_uid),
                Some(entry.amount_cents),
                None,
            )
            .await;
            let told = tell_member_of_entry(ctx, &plan_record, &entry).await?;
            let text = format!("Took back {}. {told}", format_sgd(entry.amount_cents));
            answer_callback(ctx, &cq.id, &text, false, answered).await?;
            let _ = show_member(ctx, cq, msg, &plan_record, target_uid, None).await;
            let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
        }
        // "cs" is the Charge button, which asks what the charge is for. "cx4" charges a share on
        // top of the bill, if the member still has 4 entries, so that a second tap on a slow day
        // charges nothing. "b2027-01" charges the share of that month's bill ahead of time.
        _ if action == "cs" || extra.is_some() || action.starts_with("b20") => {
            if target_uid == plan_record.plan.host_user_id {
                answer_callback(ctx, &cq.id, "You can't charge yourself.", true, answered).await?;
                return Ok(());
            }
            let members = ctx.repo.list_plan_members(plan_id).await?;
            let is_active_or_paused = members
                .iter()
                .any(|m| m.user_id == target_uid && m.status != MemberStatus::Removed);
            let entries = if action == "cs" || !is_active_or_paused {
                Some(ctx.repo.list_ledger_entries(plan_id).await?)
            } else {
                None
            };
            if !is_active_or_paused {
                let balances = compute_member_balances(entries.as_deref().unwrap_or_default())?;
                if balances.get(target_uid).copied().unwrap_or(0) == 0 {
                    answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                    return Ok(());
                }
            }
            let share = preview_member_share_cents(&plan_record.plan, &members, target_uid);
            let upcoming = bill_to_charge_ahead(ctx, &plan_record);
            if action == "cs" {
                let entries = entries.as_deref().unwrap_or_default();
                let is_charged = upcoming.is_some()
                    && charges_ahead(&plan_record.plan, entries)
                        .iter()
                        .any(|charge| charge.member_user_id == target_uid);
                let (text, kb) = render_charge_choice(
                    plan_id,
                    target_uid,
                    &member_name_with_members(ctx, plan_id, &members, target_uid).await,
                    share.filter(|&cents| cents > 0),
                    upcoming.filter(|_| !is_charged),
                    upcoming.filter(|_| is_charged),
                    entries_of(entries, target_uid).count(),
                );
                replace_member_screen(ctx, cq, msg, text, kb).await?;
                return answer_callback(ctx, &cq.id, "", false, answered).await;
            }

            let Some(share_cents) = share.filter(|&cents| cents > 0) else {
                answer_callback(ctx, &cq.id, "Cannot compute share amount.", true, answered)
                    .await?;
                return Ok(());
            };
            let Ok(share_i64) = i64::try_from(share_cents) else {
                answer_callback(ctx, &cq.id, "Cannot compute share amount.", true, answered)
                    .await?;
                return Ok(());
            };

            let month = action.strip_prefix('b');
            let (kind, note, label) = match month {
                Some(key) => (
                    LedgerEntryKind::Debit,
                    key,
                    format!(
                        "Charged {} for {}.",
                        format_sgd_u64(share_cents),
                        month_label(key)
                    ),
                ),
                None => (
                    LedgerEntryKind::Adjustment,
                    EXTRA_CHARGE_NOTE,
                    format!("Charged {}.", format_sgd_u64(share_cents)),
                ),
            };
            let entry = LedgerEntry {
                id: ctx.ids.next_id("led"),
                plan_id: plan_id.to_owned(),
                cycle_id: None,
                member_user_id: target_uid.to_owned(),
                kind,
                amount_cents: share_i64,
                note: Some(note.to_owned()),
                actor_user_id: caller_id.clone(),
                created_at: ctx.now_iso.to_owned(),
            };
            if month.is_some() {
                let bill = upcoming.filter(|bill| Some(bill.cycle_key().as_str()) == month);
                let charged = match bill {
                    Some(bill) => {
                        let same_bill = plan_record.plan.cadence.same_bill_keys(bill);
                        ctx.repo.charge_ahead_of_cycle(&entry, &same_bill).await?
                    }
                    None => false,
                };
                if !charged {
                    let month = month_label(note);
                    let text = if bill.is_some() {
                        format!("Already charged for {month}. Nothing was added.")
                    } else {
                        format!("{month} can't be billed early any more. Nothing was added.")
                    };
                    answer_callback(ctx, &cq.id, &text, true, answered).await?;
                    let _ = show_member(ctx, cq, msg, &plan_record, target_uid, None).await;
                    return Ok(());
                }
            } else {
                let known = extra.and_then(Result::ok);
                let charged = match known {
                    Some(known) => ctx.repo.append_entry_if_unchanged(&entry, known).await?,
                    None => false,
                };
                if !charged {
                    let text = "Something changed since, so nothing was charged. Tap Charge again if you still need to.";
                    answer_callback(ctx, &cq.id, text, true, answered).await?;
                    let _ = show_member(ctx, cq, msg, &plan_record, target_uid, None).await;
                    return Ok(());
                }
            }
            log_plan_activity(
                ctx,
                plan_id,
                "charged",
                Some(&caller_id),
                Some(target_uid),
                Some(share_i64),
                month.map(str::to_owned),
            )
            .await;

            let told = tell_member_of_entry(ctx, &plan_record, &entry).await?;
            answer_callback(ctx, &cq.id, &format!("{label} {told}"), false, answered).await?;
            let _ = show_member(ctx, cq, msg, &plan_record, target_uid, None).await;
            let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
        }
        "cc" | "cr" | "nn" => {
            let (flow, not_self, toast) = match action {
                "cc" => (
                    FLOW_MEMBER_CHARGE,
                    "You can't charge yourself.",
                    "Reply with the amount to charge.",
                ),
                "cr" => (
                    FLOW_MEMBER_CREDIT,
                    "You can't credit yourself.",
                    "Reply with the amount they paid.",
                ),
                _ => (
                    FLOW_MEMBER_NICKNAME,
                    "You can't set a nickname for yourself.",
                    "Reply with a nickname.",
                ),
            };
            if target_uid == plan_record.plan.host_user_id {
                return answer_callback(ctx, &cq.id, not_self, true, answered).await;
            }
            if !is_member_associated_with_plan(ctx, plan_id, target_uid).await? {
                return answer_callback(ctx, &cq.id, "Member not found.", true, answered).await;
            }
            answer_callback(ctx, &cq.id, toast, false, answered).await?;

            let name = escape_html(&member_name(ctx, plan_id, target_uid).await);
            let question = match action {
                "cc" => format!(
                    "How much to charge <b>{name}</b>? Reply with the amount, e.g. <code>3.50</code> (or /cancel)."
                ),
                "cr" => format!(
                    "How much did <b>{name}</b> pay you? Reply with the amount, e.g. <code>15.00</code> (or /cancel)."
                ),
                _ => format!(
                    "Reply with a nickname for <b>{name}</b> (max {MAX_NICKNAME_CHARS} chars, <code>clear</code> to reset, or /cancel)."
                ),
            };
            let question = if is_private {
                question
            } else {
                let mention = format_user_mention(&caller_id, &cq.from.display_name());
                format!("{mention} — {question}")
            };
            let sent = send_force_reply_prompt(ctx, chat_id, &question, None).await?;
            save_member_form(
                ctx,
                &setup_session_key(chat_id, cq.from.id),
                flow,
                &MemberFormSession {
                    plan_id: plan_id.to_owned(),
                    target_user_id: target_uid.to_owned(),
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "p" | "r" | "rm" | "rmok" => {
            if target_uid == plan_record.plan.host_user_id {
                let text = "To change your own share, use Manage → Cost & Split.";
                return answer_callback(ctx, &cq.id, text, true, answered).await;
            }
            // An old screen can still offer these for someone who has since been removed, and
            // pausing or resuming them would quietly add them back.
            let members = ctx.repo.list_plan_members(plan_id).await?;
            let Some(current) = members
                .iter()
                .find(|m| m.user_id == target_uid)
                .map(|m| m.status)
                .filter(|&status| status != MemberStatus::Removed)
            else {
                return answer_callback(ctx, &cq.id, "Member not found.", true, answered).await;
            };
            if action == "rm" {
                let name = escape_html(
                    &member_name_with_members(ctx, plan_id, &members, target_uid).await,
                );
                let text = format!(
                    "👤 <b>Remove {name}?</b>\nThey won't be billed from now on, and only you can add them again. Anything they still owe stays."
                );
                let button = |label: &str, action: &str| {
                    callback_button(
                        label,
                        &CallbackAction::MemberAction {
                            plan_id: plan_id.to_owned(),
                            action: action.to_owned(),
                            user_id: target_uid.to_owned(),
                        },
                    )
                };
                let rows = vec![
                    button("❌ Yes, Remove", "rmok").into_iter().collect(),
                    button("⬅️ Back", "cfg").into_iter().collect(),
                ];
                let kb = InlineKeyboardMarkup::new(rows);
                replace_member_screen(ctx, cq, msg, text, kb).await?;
                return answer_callback(ctx, &cq.id, "", false, answered).await;
            }
            let (wanted, event, toast) = match action {
                "p" => (MemberStatus::Paused, "member_paused", "Member paused."),
                "r" => (MemberStatus::Active, "member_resumed", "Member resumed."),
                _ => (MemberStatus::Removed, "member_removed", "Member removed."),
            };
            if current != wanted {
                if wanted == MemberStatus::Removed {
                    ctx.repo
                        .remove_member_by_host(plan_id, target_uid, ctx.now_iso)
                        .await?;
                } else {
                    ctx.repo
                        .upsert_plan_member(plan_id, target_uid, wanted, ctx.now_iso)
                        .await?;
                }
                log_plan_activity(
                    ctx,
                    plan_id,
                    event,
                    Some(&caller_id),
                    Some(target_uid),
                    None,
                    None,
                )
                .await;
            }
            answer_callback(ctx, &cq.id, toast, false, answered).await?;
            if let Ok((text, kb)) = render_members_list(ctx, &plan_record).await {
                let _ = replace_member_screen_with_cq(ctx, cq, msg, None, text, kb).await;
            }
        }
        "add" => {
            ask_for_members(ctx, chat_id, is_private, &cq.from, &plan_record, None).await?;
            let text = if is_private {
                "Pick friends or reply with @username."
            } else {
                "Reply with @username."
            };
            answer_callback(ctx, &cq.id, text, false, answered).await?;
        }
        _ => {
            answer_callback(ctx, &cq.id, "Unknown action.", true, answered).await?;
        }
    }

    Ok(())
}

fn entries_of<'e>(
    entries: &'e [LedgerEntry],
    user_id: &str,
) -> impl DoubleEndedIterator<Item = &'e LedgerEntry> {
    entries.iter().filter(move |e| e.member_user_id == user_id)
}

/// Returns the payment the host recorded last for a member, if nothing came after it and it is
/// recent, with the number of entries the member has.
fn undoable_payment<'e, E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan: &Plan,
    entries: &'e [LedgerEntry],
    user_id: &str,
) -> Option<(&'e LedgerEntry, usize)> {
    let theirs = || entries_of(entries, user_id);
    let is_payment = |entry: &&LedgerEntry| {
        let kind = entry.kind;
        matches!(
            kind,
            LedgerEntryKind::PaymentConfirmed | LedgerEntryKind::CreditPrepay
        ) && entry.actor_user_id == plan.host_user_id
            && entry.created_at > ctx.iso_plus_secs(-UNDO_PAYMENT_SECS)
    };
    let last = theirs().next_back().filter(is_payment)?;
    Some((last, theirs().count()))
}

/// Returns the next bill if a member can be charged for it early: when it is due this month, or
/// when it is the plan's first. Anything else the host charges is an extra.
fn bill_to_charge_ahead<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
) -> Option<CivilDate> {
    let bill = record.plan.next_bill_date;
    let is_near =
        record.last_billed_date.is_none() || bill.cycle_key() <= ctx.today_sgt().cycle_key();
    (record.plan.status == PlanStatus::Active && is_near).then_some(bill)
}

/// Asks what a hand charge is for, because a month's share must not be billed again later.
/// `upcoming` is a bill they can be charged for early, `charged` one they already are.
fn render_charge_choice(
    plan_id: &str,
    target_uid: &str,
    name: &str,
    share_cents: Option<u64>,
    upcoming: Option<CivilDate>,
    charged: Option<CivilDate>,
    known_entries: usize,
) -> (String, InlineKeyboardMarkup) {
    let button = |label: String, action: String| {
        callback_button(
            label,
            &CallbackAction::MemberAction {
                plan_id: plan_id.to_owned(),
                action,
                user_id: target_uid.to_owned(),
            },
        )
    };
    let mut rows = Vec::new();
    let mut text = format!("👤 <b>Charge {}</b>\n", escape_html(name));
    let month = upcoming.or(charged).map(format_short_month_year);
    match month {
        Some(month) if charged.is_some() => text.push_str(&format!(
            "Already charged for the <b>{month}</b> bill. Anything more is added on top."
        )),
        Some(month) => text.push_str(&format!(
            "<b>{month} bill</b> bills them early, and the real bill then leaves them out.\n<b>Extra</b> is added on top of the bill."
        )),
        None => text.push_str("This is added to what they owe."),
    }
    if let Some(amount) = share_cents.map(format_sgd_u64) {
        if let Some(month) = upcoming {
            rows.extend(button(
                format!("📅 {} bill ({amount})", format_short_month_year(month)),
                format!("b{}", month.cycle_key()),
            ));
        }
        rows.extend(button(
            format!("➕ Extra {amount}"),
            format!("cx{known_entries}"),
        ));
    }
    rows.extend(button("✏️ Other Amount".to_owned(), "cc".to_owned()));
    rows.extend(button("⬅️ Back".to_owned(), "bal".to_owned()));
    let keyboard = InlineKeyboardMarkup::new(rows.into_iter().map(|btn| vec![btn]).collect());
    (text, keyboard)
}

/// Shows one member's screen in place of the tapped message. Returns `false` if there is no such
/// member. After a ledger change callers ignore the result, because the change stands either way.
async fn show_member<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    cq: &TelegramCallbackQuery,
    msg: &TelegramMessage,
    plan_record: &PlanRecord,
    target_uid: &str,
    callback_query_id: Option<&str>,
) -> Result<bool, BotError> {
    let Some((text, kb)) = render_single_member_view(ctx, plan_record, target_uid).await? else {
        return Ok(false);
    };
    replace_member_screen_with_cq(ctx, cq, msg, callback_query_id, text, kb).await?;
    Ok(true)
}

/// Returns whether a group message is a Members or single-member screen (never a public status or
/// billing card).
fn is_member_screen(msg: &TelegramMessage) -> bool {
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
    plain_first == "👥 Members"
        || plain_first.starts_with("👥 Members — ")
        || (plain_first.starts_with("👤 ")
            && (plain_first.contains(" — ")
                || plain_first.starts_with("👤 Charge ")
                || (plain_first.starts_with("👤 Remove ") && plain_first.ends_with('?'))))
}

async fn replace_member_screen<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    cq: &TelegramCallbackQuery,
    msg: &TelegramMessage,
    text: String,
    kb: InlineKeyboardMarkup,
) -> Result<(), BotError> {
    replace_member_screen_with_cq(ctx, cq, msg, Some(&cq.id), text, kb).await
}

async fn replace_member_screen_with_cq<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    cq: &TelegramCallbackQuery,
    msg: &TelegramMessage,
    callback_query_id: Option<&str>,
    text: String,
    kb: InlineKeyboardMarkup,
) -> Result<(), BotError> {
    if let Some(mid) = dm_edit_message_id(msg) {
        edit_or_send(ctx, &msg.chat.id.to_string(), mid, text, Some(kb)).await?;
        return Ok(());
    }
    // Never overwrite a photo or a public group message (e.g. billing card or status fallback).
    let edit_mid = if is_member_screen(msg) {
        msg.message_id
    } else {
        0
    };
    edit_or_send_private(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        cq.from.id,
        callback_query_id,
        edit_mid,
        text,
        Some(kb),
    )
    .await?;
    Ok(())
}

/// Leads from a confirmation message back to the member it is about.
pub(crate) fn member_result_keyboard(plan_id: &str, target_uid: &str) -> Option<ReplyMarkup> {
    let button = |label: &str, action: &str| {
        callback_button(
            label,
            &CallbackAction::MemberAction {
                plan_id: plan_id.to_owned(),
                action: action.to_owned(),
                user_id: target_uid.to_owned(),
            },
        )
    };
    let row: Vec<InlineKeyboardButton> =
        [button("👤 Open Member", "v"), button("👥 Members", "list")]
            .into_iter()
            .flatten()
            .collect();
    (!row.is_empty()).then(|| ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(vec![row])))
}

/// Reads the debt printed on a member's screen, e.g. `S$5.00` from "Balance: Owes S$5.00".
fn shown_debt(screen: &str) -> Option<&str> {
    screen
        .lines()
        .find_map(|line| line.strip_prefix("Balance: Owes "))
        .map(str::trim)
}

/// What came of adding someone to a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Enrolled {
    Joined,
    Already,
    /// The host removed them, so they can't come back by themselves.
    NotAllowed,
}

/// Tells someone the host removed that only the host can add them again.
pub(crate) fn not_allowed_back(plan_name: &str) -> String {
    format!("The host took you out of {plan_name}, so only they can add you again.")
}

/// Makes someone an active member and logs it.
pub(crate) async fn enroll_member<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    user_id: &str,
    actor_user_id: &str,
) -> Result<Enrolled, BotError> {
    let joined_by_self = user_id == actor_user_id;
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let status = members
        .iter()
        .find(|m| m.user_id == user_id)
        .map(|m| m.status);
    match status {
        Some(MemberStatus::Active) => return Ok(Enrolled::Already),
        // Only the host can undo a pause.
        Some(MemberStatus::Paused) if joined_by_self => return Ok(Enrolled::Already),
        Some(MemberStatus::Removed) if joined_by_self => {
            let closed = ctx.repo.list_plans_closed_to(user_id).await?;
            if closed.contains(plan_id) {
                return Ok(Enrolled::NotAllowed);
            }
        }
        _ => {}
    }

    ctx.repo
        .upsert_plan_member(plan_id, user_id, MemberStatus::Active, ctx.now_iso)
        .await?;
    log_plan_activity(
        ctx,
        plan_id,
        if joined_by_self {
            "member_joined"
        } else {
            "member_added"
        },
        Some(actor_user_id),
        Some(user_id),
        None,
        None,
    )
    .await;
    Ok(Enrolled::Joined)
}

/// Handles `CallbackAction::LeavePlan` when a non-host member leaves a plan.
pub async fn handle_leave_plan_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    confirmed: bool,
    answered: &mut bool,
) -> Result<(), BotError> {
    let plan_record = ctx.repo.get_plan(plan_id).await?;
    let Some(plan_record) = plan_record.filter(|rec| !is_other_group(cq, &rec.plan)) else {
        return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
    };

    let caller_id = cq.from.id.to_string();
    if caller_id == plan_record.plan.host_user_id {
        answer_callback(
            ctx,
            &cq.id,
            "You host this plan. To stop it, use Manage → Plan & Group → Archive.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let members = ctx.repo.list_plan_members(plan_id).await?;
    let is_member = members.iter().any(|m| {
        m.user_id == caller_id && matches!(m.status, MemberStatus::Active | MemberStatus::Paused)
    });
    if !is_member {
        answer_callback(
            ctx,
            &cq.id,
            "You are not a member of this plan.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    if !confirmed {
        let Some(msg) = &cq.message else {
            return answer_callback(ctx, &cq.id, "Message no longer available.", true, answered)
                .await;
        };
        let text = format!(
            "🚪 <b>Leave {}?</b>\nYou won't be billed from now on. Anything you still owe stays.",
            escape_html(&plan_record.plan.name)
        );
        let leave = CallbackAction::LeavePlanConfirm {
            plan_id: plan_id.to_owned(),
        };
        let back_to_more = callback_button(
            "⬅️ Back",
            &CallbackAction::Nav {
                target: format!("more_{plan_id}"),
            },
        );
        let rows = vec![
            callback_button("🚪 Yes, Leave", &leave)
                .into_iter()
                .collect(),
            back_to_more.into_iter().collect(),
        ];
        let kb = InlineKeyboardMarkup::new(rows);
        edit_or_send_private(
            ctx,
            msg.chat.id,
            msg.chat.chat_type == "private",
            cq.from.id,
            Some(&cq.id),
            // In a group this could be a message that everyone reads.
            dm_edit_message_id(msg).unwrap_or(0),
            text,
            Some(kb),
        )
        .await?;
        return answer_callback(ctx, &cq.id, "", false, answered).await;
    }

    ctx.repo
        .upsert_plan_member(plan_id, &caller_id, MemberStatus::Removed, ctx.now_iso)
        .await?;
    log_plan_activity(
        ctx,
        plan_id,
        "member_left",
        Some(&caller_id),
        Some(&caller_id),
        None,
        None,
    )
    .await;

    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let bal = balances.get(&caller_id).copied().unwrap_or(0);

    let name = member_name_with_members(ctx, plan_id, &members, &caller_id).await;
    let owes = if bal > 0 {
        format!(" They still owe <b>{}</b>.", format_sgd(bal))
    } else {
        String::new()
    };
    let host_text = format!(
        "🚪 <b>{}</b> left <b>{}</b>.{owes}",
        escape_html(&name),
        escape_html(&plan_record.plan.name)
    );

    // Leaving does not settle a debt, so the ways to pay it come along.
    let keyboard = if bal > 0 {
        private_pay_keyboard(plan_id, bal, bal)
    } else {
        my_plans_keyboard()
    };
    let (toast, html_text) = if bal > 0 {
        let amt = format_sgd(bal);
        (
            format!(
                "Left {}. You still owe {amt} from earlier bills.",
                plan_record.plan.name
            ),
            format!(
                "🚪 Left <b>{}</b>. You still owe <b>{amt}</b> from earlier bills.",
                escape_html(&plan_record.plan.name)
            ),
        )
    } else {
        (
            format!("Left {}.", plan_record.plan.name),
            format!("🚪 Left <b>{}</b>.", escape_html(&plan_record.plan.name)),
        )
    };

    answer_callback(ctx, &cq.id, &toast, false, answered).await?;
    let (tap_chat_id, tap_is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };
    let _ = send_private_reply_for_callback(
        ctx,
        tap_chat_id,
        tap_is_private,
        Some(cq.from.id),
        None,
        &html_text,
        None,
        Some(ReplyMarkup::InlineKeyboard(keyboard)),
        true,
    )
    .await;
    tell_host(ctx, &plan_record, host_text).await;
    let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
    Ok(())
}

/// Loads the name shown for one member, told apart from others with the same name. A lookup failure
/// falls back to the user ID, because this often runs after money was recorded and must not stop
/// the confirmation.
pub(crate) async fn member_name<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    user_id: &str,
) -> String {
    let Ok(members) = ctx.repo.list_plan_members(plan_id).await else {
        return format!("User {user_id}");
    };
    member_name_with_members(ctx, plan_id, &members, user_id).await
}

/// Same as [`member_name`], reusing an already-loaded member slice.
pub(crate) async fn member_name_with_members<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    members: &[PlanMember],
    user_id: &str,
) -> String {
    let names = async {
        let mut user_ids: Vec<&str> = members
            .iter()
            .filter(|m| m.status != MemberStatus::Removed)
            .map(|m| m.user_id.as_str())
            .collect();
        if !user_ids.contains(&user_id) {
            user_ids.push(user_id);
        }
        let users = ctx.repo.get_users_by_ids(&user_ids).await?;
        let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;
        Ok::<_, StorageError>(member_labels(&user_ids, &nicknames, &users))
    };
    names
        .await
        .ok()
        .and_then(|mut names| names.remove(user_id))
        .unwrap_or_else(|| format!("User {user_id}"))
}

pub(crate) async fn is_member_associated_with_plan<
    E: SqlExecutor,
    A: TelegramApi,
    I: IdGenerator,
>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    target_uid: &str,
) -> Result<bool, BotError> {
    let members = ctx.repo.list_plan_members(plan_id).await?;
    if members
        .iter()
        .any(|m| m.user_id == target_uid && m.status != MemberStatus::Removed)
    {
        return Ok(true);
    }
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    Ok(balances.get(target_uid).copied().unwrap_or(0) != 0)
}

async fn render_members_list<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
) -> Result<(String, InlineKeyboardMarkup), BotError> {
    let plan = &plan_record.plan;
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    let nicknames = ctx.repo.list_plan_member_nicknames(&plan.id).await?;
    let entries = ctx.repo.list_ledger_entries(&plan.id).await?;
    let balances = compute_member_balances(&entries)?;
    let active_ledger_users: BTreeSet<&str> =
        entries.iter().map(|e| e.member_user_id.as_str()).collect();

    // Someone who left can still owe money, and the host has to be able to settle it.
    let in_list = |uid: &str, status: MemberStatus| {
        status != MemberStatus::Removed || balances.get(uid).is_some_and(|&cents| cents != 0)
    };
    let mut listed: Vec<(&str, MemberStatus)> = members
        .iter()
        .map(|m| (m.user_id.as_str(), m.status))
        .filter(|&(uid, status)| in_list(uid, status))
        .collect();
    let others = balances
        .keys()
        .map(|uid| (uid.as_str(), MemberStatus::Removed));
    for (uid, status) in others {
        if in_list(uid, status) && !listed.iter().any(|&(known, _)| known == uid) {
            listed.push((uid, status));
        }
    }

    let uid_refs: Vec<&str> = listed.iter().map(|&(uid, _)| uid).collect();
    let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;

    let friends: Vec<&str> = uid_refs
        .iter()
        .copied()
        .filter(|&uid| uid != plan.host_user_id)
        .collect();
    let reach = load_reach(ctx, plan, &friends, &users_by_id).await?;

    let seat_line = format_seat_progress_from_members(plan, &members);
    let mut text = format!(
        "<b>👥 Members — {}</b>\n{seat_line}\n",
        escape_html(&plan.name)
    );

    if reach.values().any(|reach| reach.is_closed) {
        text.push_str(
            "⚠️ I can't post in the group. Add me back there, or let me send messages.\n",
        );
    }

    let mut names = member_labels(&uid_refs, &nicknames, &users_by_id);
    let mut member_buttons = Vec::new();
    let mut has_non_host = false;

    if listed.is_empty() {
        text.push_str("\n• No members yet.");
    } else {
        text.push('\n');
    }
    for (idx, &(uid, status)) in listed.iter().enumerate() {
        let user = users_by_id.get(uid);
        let name = names.remove(uid).unwrap_or_default();
        let username = user.and_then(|u| u.username.as_deref());
        let mention = format_user_mention_with_username(uid, &name, username);
        let bal = balances.get(uid).copied().unwrap_or(0);
        let was_billed = active_ledger_users.contains(uid);
        let is_host = uid == plan.host_user_id;
        let tag = match status {
            MemberStatus::Active => "",
            MemberStatus::Paused => " ⏸",
            MemberStatus::Removed => " (left)",
        };
        if is_host {
            let _ = writeln!(text, "• {mention} — Host{tag}");
        } else {
            has_non_host = true;
            let balance = balance_label(bal, was_billed);
            let reach = reach.get(uid).map_or("", |reach| reach.label());
            let _ = writeln!(text, "• {mention} — {balance}{tag}\n   {reach}");
        }

        if idx < MAX_MEMBER_LIST_BUTTONS {
            let detail = if is_host {
                "Host".to_string()
            } else if status == MemberStatus::Paused {
                "Paused ⏸".to_string()
            } else if bal > 0 {
                format_sgd(bal)
            } else if bal < 0 {
                format!("+{}", format_sgd_abs(bal))
            } else if was_billed {
                "Paid ✅".to_string()
            } else {
                "Not billed".to_string()
            };
            let open = CallbackAction::MemberAction {
                plan_id: plan.id.clone(),
                action: "v".to_string(),
                user_id: uid.to_owned(),
            };
            let label = label_with_name("👤 ", &name, &format!(" ({detail})"));
            member_buttons.extend(callback_button(label, &open));
        }
    }
    let mut rows: Vec<Vec<InlineKeyboardButton>> =
        member_buttons.into_iter().map(|btn| vec![btn]).collect();

    if plan.status != PlanStatus::Archived {
        rows.extend(
            callback_button(
                "➕ Add Member",
                &CallbackAction::MemberAction {
                    plan_id: plan.id.clone(),
                    action: "add".to_string(),
                    user_id: "0".to_string(),
                },
            )
            .map(|button| vec![button]),
        );

        rows.push(invite_button_row(
            ctx.bot_username,
            &plan.id,
            &plan.name,
            "📋 Copy Invite",
            "📤 Share",
        ));
    }

    rows.extend(back_to_plan_button(&plan.id).map(|btn| vec![btn]));

    let mut rendered = clip_lines(&text).trim_end().to_string();
    if has_non_host {
        rendered.push_str("\n\nTap someone to mark them paid, charge or edit them.");
    }

    Ok((rendered, InlineKeyboardMarkup::new(rows)))
}

async fn render_single_member_view<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    target_uid: &str,
) -> Result<Option<(String, InlineKeyboardMarkup)>, BotError> {
    let plan = &plan_record.plan;
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    let nicknames = ctx.repo.list_plan_member_nicknames(&plan.id).await?;
    let entries = ctx.repo.list_ledger_entries(&plan.id).await?;
    let balances = compute_member_balances(&entries)?;

    let member = members.iter().find(|m| m.user_id == target_uid);
    let bal = balances.get(target_uid).copied().unwrap_or(0);
    if member.is_none() && bal == 0 {
        return Ok(None);
    }

    let user_rec = ctx.repo.get_user(target_uid).await?;
    let nickname = nicknames.get(target_uid).map(String::as_str);
    let orig_name = member_label(target_uid, None, user_rec.as_ref());
    let display_name = member_label(target_uid, nickname, user_rec.as_ref());
    let username = user_rec.as_ref().and_then(|u| u.username.as_deref());
    let has_ledger_activity = entries.iter().any(|e| e.member_user_id == target_uid);

    let is_archived = plan.status == PlanStatus::Archived;
    let is_host = target_uid == plan.host_user_id;

    let status_label = match member.map(|m| m.status) {
        Some(MemberStatus::Active) => "Active",
        Some(MemberStatus::Paused) => "Paused ⏸",
        Some(MemberStatus::Removed) => "Left",
        None => "Not enrolled",
    };
    let users = user_rec
        .clone()
        .map(|user| (target_uid.to_owned(), user))
        .into_iter()
        .collect();
    let reach = load_reach(ctx, plan, &[target_uid], &users).await?;
    let reach = reach.get(target_uid).filter(|_| !is_host);
    let reach_lines = reach.map_or_else(String::new, |reach| {
        format!(
            "\nReach: <b>{}</b>\n<i>{}</i>",
            reach.label(),
            reach.advice(ctx.bot_username)
        )
    });
    let bal_summary = if is_host {
        "Host".to_string()
    } else {
        balance_label(bal, has_ledger_activity)
    };
    let mention = format_user_mention_with_username(target_uid, &display_name, username);
    let telegram_line = if nickname.is_some() {
        format!("\nTelegram: {}", escape_html(&orig_name))
    } else {
        String::new()
    };

    let text = format!(
        "👤 <b>{mention}</b> — <b>{}</b>{telegram_line}\n\
         Status: {status_label}\n\
         Balance: {bal_summary}{reach_lines}",
        escape_html(&plan.name),
    );

    let button = |label: &str, action: &str| {
        callback_button(
            label,
            &CallbackAction::MemberAction {
                plan_id: plan.id.clone(),
                action: action.to_string(),
                user_id: target_uid.to_owned(),
            },
        )
    };
    let can_edit = !is_archived && !is_host;
    let is_member = member.is_some_and(|m| m.status != MemberStatus::Removed);
    let has_undo = undoable_payment(ctx, plan, &entries, target_uid).is_some();
    let show_balance = !is_host && ((can_edit && is_member) || bal != 0 || has_undo);
    let mut rows = Vec::new();
    if bal > 0 {
        let label = format!("✅ Mark Paid ({})", format_sgd(bal));
        rows.push(vec![button(&label, "mp")]);
    }
    if show_balance {
        let mut hub_row = vec![button("💵 Balance", "bal")];
        if can_edit && is_member {
            hub_row.push(button("👤 Settings", "cfg"));
        }
        rows.push(hub_row);
    }
    if !is_archived && is_member && reach.is_some_and(|reach| !reach.dm) {
        let invite = invite_button_row(
            ctx.bot_username,
            &plan.id,
            &plan.name,
            "📋 Copy Invite",
            "📤 Send Invite",
        );
        rows.push(invite.into_iter().map(Some).collect());
    }
    let back = callback_button(
        "⬅️ Back",
        &CallbackAction::MemberAction {
            plan_id: plan.id.clone(),
            action: "list".to_string(),
            user_id: "0".to_string(),
        },
    );
    rows.push(vec![back]);
    let rows = rows
        .into_iter()
        .map(|row| row.into_iter().flatten().collect::<Vec<_>>())
        .filter(|row| !row.is_empty())
        .collect();

    Ok(Some((text, InlineKeyboardMarkup::new(rows))))
}

async fn render_member_balance_view<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    target_uid: &str,
) -> Result<Option<(String, InlineKeyboardMarkup)>, BotError> {
    let plan = &plan_record.plan;
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    let entries = ctx.repo.list_ledger_entries(&plan.id).await?;
    let balances = compute_member_balances(&entries)?;
    let member = members.iter().find(|m| m.user_id == target_uid);
    let is_member = member.is_some_and(|m| m.status != MemberStatus::Removed);
    let bal = balances.get(target_uid).copied().unwrap_or(0);
    let undo = undoable_payment(ctx, plan, &entries, target_uid);
    let can_log = (plan.status != PlanStatus::Archived && is_member) || bal != 0;
    if !can_log && undo.is_none() {
        return Ok(None);
    }

    let name = escape_html(&member_name_with_members(ctx, &plan.id, &members, target_uid).await);
    let has_ledger_activity = entries.iter().any(|e| e.member_user_id == target_uid);
    let bal_summary = balance_label(bal, has_ledger_activity);
    let text = format!(
        "👤 <b>{name} › Balance</b> — <b>{}</b>\nBalance: {bal_summary}",
        escape_html(&plan.name),
    );

    let button = |label: &str, action: &str| {
        callback_button(
            label,
            &CallbackAction::MemberAction {
                plan_id: plan.id.clone(),
                action: action.to_string(),
                user_id: target_uid.to_owned(),
            },
        )
    };
    let mut rows = Vec::new();
    if can_log {
        let mut primary = vec![button("💵 Log Payment", "cr")];
        if plan.status != PlanStatus::Archived {
            primary.push(button("➕ Charge", "cs"));
        }
        rows.push(primary);
    }
    if let Some((payment, count)) = undo {
        let label = format!("↩️ Undo Payment ({})", format_sgd(payment.amount_cents));
        rows.push(vec![button(&label, &format!("un{count}"))]);
    }
    rows.push(vec![button("⬅️ Back", "v")]);
    let rows = rows
        .into_iter()
        .map(|row| row.into_iter().flatten().collect::<Vec<_>>())
        .filter(|row| !row.is_empty())
        .collect();
    Ok(Some((text, InlineKeyboardMarkup::new(rows))))
}

async fn render_member_settings_view<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    target_uid: &str,
) -> Result<Option<(String, InlineKeyboardMarkup)>, BotError> {
    let plan = &plan_record.plan;
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    let Some(status) = members
        .iter()
        .find(|m| m.user_id == target_uid)
        .map(|m| m.status)
        .filter(|&s| s != MemberStatus::Removed)
    else {
        return Ok(None);
    };

    let name = escape_html(&member_name_with_members(ctx, &plan.id, &members, target_uid).await);
    let status_label = match status {
        MemberStatus::Active => "Active",
        MemberStatus::Paused => "Paused ⏸",
        MemberStatus::Removed => "Left",
    };
    let text = format!(
        "👤 <b>{name} › Settings</b> — <b>{}</b>\nStatus: {status_label}",
        escape_html(&plan.name),
    );

    let button = |label: &str, action: &str| {
        callback_button(
            label,
            &CallbackAction::MemberAction {
                plan_id: plan.id.clone(),
                action: action.to_string(),
                user_id: target_uid.to_owned(),
            },
        )
    };
    let toggle = match status {
        MemberStatus::Active => button("⏸ Pause", "p"),
        MemberStatus::Paused => button("▶️ Resume", "r"),
        MemberStatus::Removed => None,
    };
    let rows = vec![
        vec![button("🏷 Nickname", "nn"), toggle],
        vec![button("❌ Remove Member", "rm")],
        vec![button("⬅️ Back", "v")],
    ]
    .into_iter()
    .map(|row| row.into_iter().flatten().collect::<Vec<_>>())
    .filter(|row| !row.is_empty())
    .collect();
    Ok(Some((text, InlineKeyboardMarkup::new(rows))))
}

pub(crate) fn format_seat_progress_from_members(plan: &Plan, members: &[PlanMember]) -> String {
    let people = people_sharing(count_active_slots(plan, members), plan.split_seats);
    match preview_member_share_cents(plan, members, "") {
        Some(share) => format!("{people} · <b>{}</b> each", format_sgd_u64(share)),
        None => people,
    }
}

/// A single button that leads back to the list of plans, for messages that end a flow.
pub(crate) fn my_plans_keyboard() -> InlineKeyboardMarkup {
    let status = CallbackAction::Nav {
        target: "status".to_string(),
    };
    let row = callback_button("📊 My Plans", &status);
    InlineKeyboardMarkup::new(vec![row.into_iter().collect()])
}
