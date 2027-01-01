use std::collections::BTreeSet;
use std::fmt::Write as _;

use ledger_core::{
    LedgerEntry, LedgerEntryKind, MemberStatus, Plan, PlanMember, PlanStatus,
    compute_member_balances, preview_member_share_cents,
};
use serde::{Deserialize, Serialize};
use storage::{PlanRecord, SetupSessionRecord, SqlExecutor};

use crate::callbacks::CallbackAction;
use crate::callbacks_handler::notify_member_dm_best_effort;
use crate::commands::{
    count_active_slots, format_balance_summary, invite_button_row, refresh_cycle_summary_card,
    send_private_reply, send_private_reply_for_callback,
};
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{
    escape_html, format_sgd, format_sgd_abs, format_sgd_u64, format_user_mention,
    format_user_mention_with_username, parse_sgd_to_cents, truncate_label,
};
use crate::router::upsert_sender;
use crate::setup_flow::{
    SETUP_SESSION_TTL_SECS, answer_callback, callback_button, dm_edit_message_id, edit_or_send,
    edit_or_send_private, matches_group_prompt, message_id_opt, send_force_reply_prompt,
    setup_session_key,
};
use crate::telegram_api::{
    InlineKeyboardMarkup, KeyboardButton, KeyboardButtonRequestUsers, LinkPreviewOptions,
    ReplyKeyboardMarkup, ReplyKeyboardRemove, ReplyMarkup, SendMessageRequest, TelegramApi,
    TelegramCallbackQuery, TelegramMessage, TelegramUser, UsersShared,
};

pub(crate) const FLOW_ADD_MEMBER: &str = "add_member";
pub(crate) const FLOW_MEMBER_CREDIT: &str = "member_credit";
pub(crate) const FLOW_MEMBER_CHARGE: &str = "member_charge";
pub(crate) const FLOW_MEMBER_NICKNAME: &str = "member_nickname";

const MAX_MEMBER_LIST_BUTTONS: usize = 12;
const MAX_NICKNAME_CHARS: usize = 40;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AddMemberSession {
    pub plan_id: String,
    pub request_id: i32,
    #[serde(default)]
    pub prompt_message_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MemberCreditSession {
    pub plan_id: String,
    pub target_user_id: String,
    #[serde(default)]
    pub prompt_message_id: Option<i64>,
}

struct ResolvedTarget {
    user_id: String,
    display_name: String,
    username: Option<String>,
    upsert_needed: bool,
}

struct ExtractedTargets {
    targets: Vec<ResolvedTarget>,
    had_explicit_target_input: bool,
    skipped_bot: bool,
    skipped_host: bool,
    unresolved_usernames: Vec<String>,
    plan_filter: String,
}

/// Handles the `/addmember` slash command in both group chats and DMs.
pub async fn handle_addmember_command<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    args: &str,
) -> Result<(), BotError> {
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = caller.id.to_string();

    let plans = if is_private {
        ctx.repo.list_plans_for_user(&caller_id).await?
    } else {
        ctx.repo.list_plans_by_chat(&chat_id_str, false).await?
    };
    let hosted: Vec<PlanRecord> = plans
        .into_iter()
        .filter(|p| p.plan.host_user_id == caller_id && p.plan.status != PlanStatus::Archived)
        .collect();

    if hosted.is_empty() {
        let text = if is_private {
            "No plans you host yet. Run /newplan first."
        } else {
            "No active plans you host here. Run /newplan first."
        };
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(caller.id),
            text,
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    let extracted = extract_targets_from_message(ctx, msg, args, &caller_id, !is_private).await?;

    let selected = if !extracted.plan_filter.is_empty() {
        let matched = hosted
            .iter()
            .find(|p| p.plan.name.eq_ignore_ascii_case(&extracted.plan_filter));
        if let Some(plan_rec) = matched {
            plan_rec
        } else if hosted.len() == 1 {
            &hosted[0]
        } else {
            send_private_reply(
                ctx,
                chat_id,
                is_private,
                Some(caller.id),
                &format!(
                    "No plan named <b>{}</b> that you host here.",
                    escape_html(&extracted.plan_filter)
                ),
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
            return Ok(());
        }
    } else if hosted.len() == 1 {
        &hosted[0]
    } else {
        let text = if is_private {
            "You host multiple plans. Pick one via /status → 👥 Members.".to_string()
        } else {
            let names: Vec<String> = hosted
                .iter()
                .map(|p| format!("• <b>{}</b>", escape_html(&p.plan.name)))
                .collect();
            format!(
                "Multiple plans found. Use /status → 👥 Members, or reply with <code>/addmember &lt;plan name&gt;</code>:\n{}",
                names.join("\n")
            )
        };
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(caller.id),
            &text,
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    };

    if extracted.had_explicit_target_input {
        let reply_text =
            enroll_targets_and_format_summary(ctx, selected, &caller_id, extracted).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(caller.id),
            &reply_text,
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    if is_private {
        start_add_member_picker(ctx, chat_id, true, caller, selected, Some(msg.message_id)).await?;
    } else {
        let mut row = Vec::new();
        if let Some(btn) = callback_button(
            "👥 Members",
            &CallbackAction::MemberAction {
                plan_id: selected.plan.id.clone(),
                action: "list".to_string(),
                user_id: "0".to_string(),
            },
        ) {
            row.push(btn);
        }
        if let Some(btn) = callback_button(
            "➕ Add Member",
            &CallbackAction::MemberAction {
                plan_id: selected.plan.id.clone(),
                action: "add".to_string(),
                user_id: "0".to_string(),
            },
        ) {
            row.push(btn);
        }
        let kb = (!row.is_empty()).then(|| {
            ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup {
                inline_keyboard: vec![row],
            })
        });
        send_private_reply(
            ctx,
            chat_id,
            false,
            Some(caller.id),
            "Reply to a friend's message with /addmember, or tap 👥 Members → ➕ Add Member.",
            Some(msg.message_id),
            kb,
            true,
        )
        .await?;
    }

    Ok(())
}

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

    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        answer_callback(
            ctx,
            &cq.id,
            "Only the plan host can manage members.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let is_mutating = !matches!(action, "list" | "v");
    if is_mutating && plan_record.plan.status == PlanStatus::Archived {
        answer_callback(ctx, &cq.id, "Plan is archived.", true, answered).await?;
        return Ok(());
    }

    match action {
        "list" => {
            let (text, kb) = render_members_list(ctx, &plan_record).await?;
            if let Some(mid) = dm_edit_message_id(msg) {
                edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
            } else {
                let replace_in_place = msg.text.as_deref().is_some_and(|t| {
                    t.contains("👥 Members")
                        || t.contains("Manage Plan")
                        || t.contains("Edit Plan")
                        || t.starts_with("👤 ")
                });
                if replace_in_place {
                    edit_or_send_private(
                        ctx,
                        chat_id,
                        is_private,
                        cq.from.id,
                        Some(&cq.id),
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
                        Some(&cq.id),
                        &text,
                        None,
                        Some(ReplyMarkup::InlineKeyboard(kb)),
                        true,
                    )
                    .await?;
                }
            }
            answer_callback(ctx, &cq.id, "Members", false, answered).await?;
        }
        "v" => {
            let Some((text, kb)) = render_single_member_view(ctx, &plan_record, target_uid).await?
            else {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            };
            if let Some(mid) = dm_edit_message_id(msg) {
                edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
            } else {
                let edit_mid = if msg.photo.is_empty() {
                    msg.message_id
                } else {
                    0
                };
                edit_or_send_private(
                    ctx,
                    chat_id,
                    is_private,
                    cq.from.id,
                    Some(&cq.id),
                    edit_mid,
                    text,
                    Some(kb),
                )
                .await?;
            }
            answer_callback(ctx, &cq.id, "Member details", false, answered).await?;
        }
        "mp" => {
            let entries = ctx.repo.list_ledger_entries(plan_id).await?;
            let balances = compute_member_balances(&entries)?;
            let bal = balances.get(target_uid).copied().unwrap_or(0);
            if bal <= 0 {
                answer_callback(ctx, &cq.id, "Already settled.", false, answered).await?;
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

            let _ = refresh_cycle_summary_card(ctx, &plan_record).await;

            // Best-effort DM notification to member when dm_enabled (auto-disabling on 403).
            if target_uid != plan_record.plan.host_user_id
                && matches!(ctx.repo.get_user(target_uid).await, Ok(Some(u)) if u.dm_enabled)
            {
                let dm_text = format!(
                    "✅ Marked paid: <b>{}</b> for <b>{}</b>.",
                    format_sgd(bal),
                    escape_html(&plan_record.plan.name),
                );
                notify_member_dm_best_effort(ctx, target_uid, dm_text).await;
            }

            if let Some((text, kb)) =
                render_single_member_view(ctx, &plan_record, target_uid).await?
            {
                if let Some(mid) = dm_edit_message_id(msg) {
                    edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
                } else {
                    edit_or_send_private(
                        ctx,
                        chat_id,
                        is_private,
                        cq.from.id,
                        Some(&cq.id),
                        msg.message_id,
                        text,
                        Some(kb),
                    )
                    .await?;
                }
            }
            answer_callback(
                ctx,
                &cq.id,
                &format!("Marked {} paid!", format_sgd(bal)),
                false,
                answered,
            )
            .await?;
        }
        "cs" => {
            if target_uid == plan_record.plan.host_user_id {
                answer_callback(ctx, &cq.id, "You can't charge yourself.", true, answered).await?;
                return Ok(());
            }
            if !is_member_associated_with_plan(ctx, plan_id, target_uid).await? {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            }
            let members = ctx.repo.list_plan_members(plan_id).await?;
            let Some(share_cents) = preview_member_share_cents(&plan_record.plan, &members) else {
                answer_callback(ctx, &cq.id, "Cannot compute share amount.", true, answered)
                    .await?;
                return Ok(());
            };
            let Ok(share_i64) = i64::try_from(share_cents) else {
                answer_callback(ctx, &cq.id, "Cannot compute share amount.", true, answered)
                    .await?;
                return Ok(());
            };

            let entry = LedgerEntry {
                id: ctx.ids.next_id("led"),
                plan_id: plan_id.to_owned(),
                cycle_id: None,
                member_user_id: target_uid.to_owned(),
                kind: LedgerEntryKind::Adjustment,
                amount_cents: share_i64,
                note: Some("Charged 1 share by host".to_string()),
                actor_user_id: caller_id.clone(),
                created_at: ctx.now_iso.to_owned(),
            };
            ctx.repo.append_ledger_entry(&entry).await?;
            log_plan_activity(
                ctx,
                plan_id,
                "charged",
                Some(&caller_id),
                Some(target_uid),
                Some(share_i64),
                None,
            )
            .await;
            let _ = refresh_cycle_summary_card(ctx, &plan_record).await;

            if let Some((text, kb)) =
                render_single_member_view(ctx, &plan_record, target_uid).await?
            {
                if let Some(mid) = dm_edit_message_id(msg) {
                    edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
                } else {
                    edit_or_send_private(
                        ctx,
                        chat_id,
                        is_private,
                        cq.from.id,
                        Some(&cq.id),
                        msg.message_id,
                        text,
                        Some(kb),
                    )
                    .await?;
                }
            }
            answer_callback(
                ctx,
                &cq.id,
                &format!("Charged {}.", format_sgd_u64(share_cents)),
                false,
                answered,
            )
            .await?;
        }
        "cc" => {
            if target_uid == plan_record.plan.host_user_id {
                answer_callback(ctx, &cq.id, "You can't charge yourself.", true, answered).await?;
                return Ok(());
            }
            if !is_member_associated_with_plan(ctx, plan_id, target_uid).await? {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            }
            let member_name = ctx
                .repo
                .get_user(target_uid)
                .await?
                .map(|u| u.display_name)
                .unwrap_or_else(|| format!("User {target_uid}"));
            answer_callback(
                ctx,
                &cq.id,
                "Reply with SGD charge amount.",
                false,
                answered,
            )
            .await?;

            let prompt = if is_private {
                format!(
                    "Reply with SGD amount to charge <b>{}</b> (e.g. <code>3.50</code>).",
                    escape_html(&member_name)
                )
            } else {
                let mention = format_user_mention(&caller_id, &cq.from.display_name());
                format!(
                    "{mention}, reply with SGD amount to charge <b>{}</b> (e.g. <code>3.50</code>).",
                    escape_html(&member_name)
                )
            };

            let sent = send_force_reply_prompt(ctx, chat_id, &prompt, None).await?;
            let sess_key = setup_session_key(chat_id, cq.from.id);
            save_member_charge_session(
                ctx,
                &sess_key,
                &MemberCreditSession {
                    plan_id: plan_id.to_owned(),
                    target_user_id: target_uid.to_owned(),
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "cr" => {
            if target_uid == plan_record.plan.host_user_id {
                answer_callback(ctx, &cq.id, "You can't credit yourself.", true, answered).await?;
                return Ok(());
            }
            if !is_member_associated_with_plan(ctx, plan_id, target_uid).await? {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            }
            let member_name = ctx
                .repo
                .get_user(target_uid)
                .await?
                .map(|u| u.display_name)
                .unwrap_or_else(|| format!("User {target_uid}"));
            answer_callback(
                ctx,
                &cq.id,
                "Reply with SGD credit amount.",
                false,
                answered,
            )
            .await?;

            let prompt = if is_private {
                format!(
                    "Reply with SGD credit amount for <b>{}</b> (e.g. <code>15.00</code>).",
                    escape_html(&member_name)
                )
            } else {
                let mention = format_user_mention(&caller_id, &cq.from.display_name());
                format!(
                    "{mention}, reply with SGD credit amount for <b>{}</b> (e.g. <code>15.00</code>).",
                    escape_html(&member_name)
                )
            };

            let sent = send_force_reply_prompt(ctx, chat_id, &prompt, None).await?;
            let sess_key = setup_session_key(chat_id, cq.from.id);
            save_member_credit_session(
                ctx,
                &sess_key,
                &MemberCreditSession {
                    plan_id: plan_id.to_owned(),
                    target_user_id: target_uid.to_owned(),
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "nn" => {
            if target_uid == plan_record.plan.host_user_id {
                answer_callback(
                    ctx,
                    &cq.id,
                    "You can't set a nickname for yourself.",
                    true,
                    answered,
                )
                .await?;
                return Ok(());
            }
            if !is_member_associated_with_plan(ctx, plan_id, target_uid).await? {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            }
            let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;
            let member_name = match nicknames.get(target_uid) {
                Some(nick) => nick.clone(),
                None => ctx
                    .repo
                    .get_user(target_uid)
                    .await?
                    .map(|u| u.display_name)
                    .unwrap_or_else(|| format!("User {target_uid}")),
            };
            answer_callback(ctx, &cq.id, "Reply with a nickname.", false, answered).await?;

            let prompt = if is_private {
                format!(
                    "Reply with a nickname for <b>{}</b> (max {MAX_NICKNAME_CHARS} chars, or <code>clear</code> to reset).",
                    escape_html(&member_name)
                )
            } else {
                let mention = format_user_mention(&caller_id, &cq.from.display_name());
                format!(
                    "{mention}, reply with a nickname for <b>{}</b> (max {MAX_NICKNAME_CHARS} chars, or <code>clear</code> to reset).",
                    escape_html(&member_name)
                )
            };

            let sent = send_force_reply_prompt(ctx, chat_id, &prompt, None).await?;
            let sess_key = setup_session_key(chat_id, cq.from.id);
            save_member_nickname_session(
                ctx,
                &sess_key,
                &MemberCreditSession {
                    plan_id: plan_id.to_owned(),
                    target_user_id: target_uid.to_owned(),
                    prompt_message_id: message_id_opt(&sent),
                },
            )
            .await?;
        }
        "p" => {
            if target_uid == plan_record.plan.host_user_id {
                answer_callback(
                    ctx,
                    &cq.id,
                    "Use Edit → Host Split to toggle your own seat.",
                    true,
                    answered,
                )
                .await?;
                return Ok(());
            }
            let existing = ctx.repo.list_plan_members(plan_id).await?;
            if !existing.iter().any(|m| m.user_id == target_uid) {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            }
            ctx.repo
                .upsert_plan_member(plan_id, target_uid, MemberStatus::Paused, ctx.now_iso)
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "member_paused",
                Some(&caller_id),
                Some(target_uid),
                None,
                None,
            )
            .await;
            let (text, kb) = render_members_list(ctx, &plan_record).await?;
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                cq.from.id,
                Some(&cq.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &cq.id, "Member paused.", false, answered).await?;
        }
        "r" => {
            if target_uid == plan_record.plan.host_user_id {
                answer_callback(
                    ctx,
                    &cq.id,
                    "Use Edit → Host Split to toggle your own seat.",
                    true,
                    answered,
                )
                .await?;
                return Ok(());
            }
            let existing = ctx.repo.list_plan_members(plan_id).await?;
            if !existing.iter().any(|m| m.user_id == target_uid) {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            }
            ctx.repo
                .upsert_plan_member(plan_id, target_uid, MemberStatus::Active, ctx.now_iso)
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "member_resumed",
                Some(&caller_id),
                Some(target_uid),
                None,
                None,
            )
            .await;
            let (text, kb) = render_members_list(ctx, &plan_record).await?;
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                cq.from.id,
                Some(&cq.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &cq.id, "Member resumed.", false, answered).await?;
        }
        "rm" => {
            if target_uid == plan_record.plan.host_user_id {
                answer_callback(
                    ctx,
                    &cq.id,
                    "Use Edit → Host Split to toggle your own seat.",
                    true,
                    answered,
                )
                .await?;
                return Ok(());
            }
            let existing = ctx.repo.list_plan_members(plan_id).await?;
            if !existing.iter().any(|m| m.user_id == target_uid) {
                answer_callback(ctx, &cq.id, "Member not found.", true, answered).await?;
                return Ok(());
            }
            ctx.repo
                .upsert_plan_member(plan_id, target_uid, MemberStatus::Removed, ctx.now_iso)
                .await?;
            log_plan_activity(
                ctx,
                plan_id,
                "member_removed",
                Some(&caller_id),
                Some(target_uid),
                None,
                None,
            )
            .await;
            let (text, kb) = render_members_list(ctx, &plan_record).await?;
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                cq.from.id,
                Some(&cq.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &cq.id, "Member removed.", false, answered).await?;
        }
        "add" => {
            answer_callback(
                ctx,
                &cq.id,
                "Pick friends or reply with @username.",
                false,
                answered,
            )
            .await?;
            start_add_member_picker(ctx, chat_id, is_private, &cq.from, &plan_record, None).await?;
        }
        _ => {
            answer_callback(ctx, &cq.id, "Unknown action.", true, answered).await?;
        }
    }

    Ok(())
}

/// Handles `CallbackAction::LeavePlan` when a non-host member leaves a plan.
pub async fn handle_leave_plan_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    let cross_group = cq.message.as_ref().is_some_and(|m| {
        m.chat.chat_type != "private" && m.chat.id.to_string() != plan_record.plan.chat_id
    });
    if cross_group {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(());
    }

    let caller_id = cq.from.id.to_string();
    if caller_id == plan_record.plan.host_user_id {
        answer_callback(
            ctx,
            &cq.id,
            "You host this plan. Use Edit → Host Split or Archive.",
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

    let (toast, html_text) = if bal > 0 {
        let amt = format_sgd(bal);
        (
            format!(
                "Left {}. Note: you still owe {amt} from earlier cycles.",
                plan_record.plan.name
            ),
            format!(
                "🚪 Left <b>{}</b>. Note: you still owe <b>{amt}</b> from earlier cycles.",
                escape_html(&plan_record.plan.name)
            ),
        )
    } else {
        (
            format!("Left {}.", plan_record.plan.name),
            format!("🚪 Left <b>{}</b>.", escape_html(&plan_record.plan.name)),
        )
    };

    let (tap_chat_id, tap_is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };
    let _ = send_private_reply_for_callback(
        ctx,
        tap_chat_id,
        tap_is_private,
        Some(cq.from.id),
        Some(&cq.id),
        &html_text,
        None,
        None,
        true,
    )
    .await;

    answer_callback(ctx, &cq.id, &toast, false, answered).await
}

/// Handles Telegram's native `users_shared` contact picker response for an active `add_member` session.
pub async fn handle_users_shared<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    shared: &UsersShared,
) -> Result<bool, BotError> {
    let Some(from) = &msg.from else {
        return Ok(false);
    };

    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();
    let sess_key = setup_session_key(chat_id, from.id);

    let Some(record) = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await? else {
        return Ok(false);
    };
    if record.flow != FLOW_ADD_MEMBER {
        return Ok(false);
    }

    let session: AddMemberSession = serde_json::from_str(&record.state_json)?;
    if session.request_id != shared.request_id {
        return Ok(false);
    }

    let remove_kb = Some(ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
        remove_keyboard: true,
        selective: Some(true),
    }));

    let Some(plan_record) = ctx.repo.get_plan(&session.plan_id).await? else {
        ctx.repo.delete_setup_session(&sess_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Plan not found.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(&sess_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Only the plan host can add members.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    }

    if plan_record.plan.status == PlanStatus::Archived {
        ctx.repo.delete_setup_session(&sess_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Plan is archived.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    }

    upsert_sender(ctx, from).await?;

    let mut seen_ids = BTreeSet::new();
    let mut added_names = Vec::new();
    let mut skipped_host = false;

    for shared_user in &shared.users {
        if shared_user.user_id <= 0 {
            continue;
        }
        let uid_str = shared_user.user_id.to_string();
        if uid_str == plan_record.plan.host_user_id {
            skipped_host = true;
            continue;
        }
        if !seen_ids.insert(uid_str.clone()) {
            continue;
        }
        let display_name = shared_user.display_name();
        ctx.repo
            .upsert_user(
                &uid_str,
                &display_name,
                shared_user.username.as_deref(),
                None,
                None,
                ctx.now_iso,
            )
            .await?;
        ctx.repo
            .upsert_plan_member(
                &plan_record.plan.id,
                &uid_str,
                MemberStatus::Active,
                ctx.now_iso,
            )
            .await?;
        log_plan_activity(
            ctx,
            &plan_record.plan.id,
            "member_added",
            Some(&caller_id),
            Some(&uid_str),
            None,
            None,
        )
        .await;
        added_names.push(display_name);
    }

    ctx.repo.delete_setup_session(&sess_key).await?;

    let seat_line = format_seat_progress_line(ctx, &plan_record.plan).await?;
    let escaped_plan = escape_html(&plan_record.plan.name);
    let text = if added_names.is_empty() {
        if skipped_host {
            format!(
                "Skipped host seat — no new members added to <b>{escaped_plan}</b>.\n{seat_line}"
            )
        } else {
            format!("No new members added to <b>{escaped_plan}</b>.\n{seat_line}")
        }
    } else {
        let escaped_list: Vec<String> = added_names
            .iter()
            .map(|n| format!("<b>{}</b>", escape_html(n)))
            .collect();
        let noun = if added_names.len() == 1 {
            "member"
        } else {
            "members"
        };
        format!(
            "✅ Added {} {noun} to <b>{escaped_plan}</b>: {}\n{seat_line}",
            added_names.len(),
            escaped_list.join(", "),
        )
    };

    send_remove_keyboard_message(ctx, &chat_id_str, &text, Some(msg.message_id), remove_kb).await?;
    Ok(true)
}

/// Handles non-command text replies for active `add_member` or `member_credit` sessions.
pub async fn handle_member_text_reply<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<bool, BotError> {
    let (Some(from), Some(raw_text)) = (&msg.from, msg.text.as_deref()) else {
        return Ok(false);
    };
    let text = raw_text.trim();
    if text.starts_with('/') {
        return Ok(false);
    }

    let key = setup_session_key(msg.chat.id, from.id);
    let Some(record) = ctx.repo.get_setup_session(&key, ctx.now_iso).await? else {
        return Ok(false);
    };

    handle_member_text_reply_with_record(ctx, msg, from, &key, &record, text).await
}

pub(crate) async fn handle_member_text_reply_with_record<
    E: SqlExecutor,
    A: TelegramApi,
    I: IdGenerator,
>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    session_key: &str,
    record: &SetupSessionRecord,
    text: &str,
) -> Result<bool, BotError> {
    match record.flow.as_str() {
        FLOW_ADD_MEMBER => {
            let session: AddMemberSession = serde_json::from_str(&record.state_json)?;
            if !matches_group_prompt(msg, session.prompt_message_id) {
                return Ok(false);
            }
            upsert_sender(ctx, from).await?;
            handle_add_member_text_step(ctx, msg, from, session_key, session, text).await
        }
        FLOW_MEMBER_CREDIT => {
            let session: MemberCreditSession = serde_json::from_str(&record.state_json)?;
            if !matches_group_prompt(msg, session.prompt_message_id) {
                return Ok(false);
            }
            upsert_sender(ctx, from).await?;
            handle_member_credit_text_step(ctx, msg, from, session_key, session, text).await
        }
        FLOW_MEMBER_CHARGE => {
            let session: MemberCreditSession = serde_json::from_str(&record.state_json)?;
            if !matches_group_prompt(msg, session.prompt_message_id) {
                return Ok(false);
            }
            upsert_sender(ctx, from).await?;
            handle_member_charge_text_step(ctx, msg, from, session_key, session, text).await
        }
        FLOW_MEMBER_NICKNAME => {
            let session: MemberCreditSession = serde_json::from_str(&record.state_json)?;
            if !matches_group_prompt(msg, session.prompt_message_id) {
                return Ok(false);
            }
            upsert_sender(ctx, from).await?;
            handle_member_nickname_text_step(ctx, msg, from, session_key, session, text).await
        }
        _ => Ok(false),
    }
}

async fn handle_add_member_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    session_key: &str,
    mut session: AddMemberSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();
    let remove_kb = Some(ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
        remove_keyboard: true,
        selective: Some(true),
    }));

    let Some(plan_record) = ctx.repo.get_plan(&session.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Plan not found.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Only the plan host can add members.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    }

    if plan_record.plan.status == PlanStatus::Archived {
        ctx.repo.delete_setup_session(session_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Plan is archived.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    }

    let extracted = extract_targets_from_message(ctx, msg, text, &caller_id, false).await?;
    if extracted.targets.is_empty() {
        let hint = if !extracted.unresolved_usernames.is_empty() {
            let missing = extracted
                .unresolved_usernames
                .iter()
                .map(|u| format!("<code>@{}</code>", escape_html(u)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Couldn't find {missing}. Tap <b>👥 Pick Friends</b> below, ask them to join via invite link, or send /cancel."
            )
        } else {
            "Tap <b>👥 Pick Friends</b> below, reply with a known <code>@username</code>, or send /cancel."
                .to_string()
        };
        let sent = ctx
            .api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id_str),
                text: hint,
                parse_mode: Some("HTML"),
                reply_to_message_id: Some(msg.message_id),
                reply_markup: Some(add_member_picker_keyboard(session.request_id)),
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_add_member_session(ctx, session_key, &session).await?;
        return Ok(true);
    }

    ctx.repo.delete_setup_session(session_key).await?;
    let summary =
        enroll_targets_and_format_summary(ctx, &plan_record, &caller_id, extracted).await?;
    send_remove_keyboard_message(ctx, &chat_id_str, &summary, Some(msg.message_id), remove_kb)
        .await?;
    Ok(true)
}

async fn handle_member_credit_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    session_key: &str,
    mut session: MemberCreditSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();

    let Some(plan_record) = ctx.repo.get_plan(&session.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Plan not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Only the plan host can log credits.",
            Some(msg.message_id),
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
            Some(from.id),
            "Plan is archived.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    if session.target_user_id == plan_record.plan.host_user_id
        || !is_member_associated_with_plan(ctx, &plan_record.plan.id, &session.target_user_id)
            .await?
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Member not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    let Some(amount_cents) = parse_sgd_to_cents(text) else {
        let sent = send_force_reply_prompt(
            ctx,
            chat_id,
            "Invalid SGD amount. Reply with a number like <code>15.00</code> (or /cancel).",
            Some(msg.message_id),
        )
        .await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_member_credit_session(ctx, session_key, &session).await?;
        return Ok(true);
    };

    let Ok(amount_i64) = i64::try_from(amount_cents) else {
        let sent = send_force_reply_prompt(
            ctx,
            chat_id,
            "Amount is too large. Reply with a valid SGD amount (or /cancel).",
            Some(msg.message_id),
        )
        .await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_member_credit_session(ctx, session_key, &session).await?;
        return Ok(true);
    };

    let entry = LedgerEntry {
        id: ctx.ids.next_id("led"),
        plan_id: plan_record.plan.id.clone(),
        cycle_id: None,
        member_user_id: session.target_user_id.clone(),
        kind: LedgerEntryKind::CreditPrepay,
        amount_cents: amount_i64,
        note: Some("Host credit/prepayment".to_string()),
        actor_user_id: caller_id.clone(),
        created_at: ctx.now_iso.to_owned(),
    };
    ctx.repo.append_ledger_entry(&entry).await?;
    ctx.repo.delete_setup_session(session_key).await?;
    log_plan_activity(
        ctx,
        &plan_record.plan.id,
        "credited",
        Some(&caller_id),
        Some(&session.target_user_id),
        Some(amount_i64),
        None,
    )
    .await;

    let _ = refresh_cycle_summary_card(ctx, &plan_record).await;

    let entries = ctx.repo.list_ledger_entries(&plan_record.plan.id).await?;
    let balances = compute_member_balances(&entries)?;
    let new_balance = balances.get(&session.target_user_id).copied().unwrap_or(0);
    let balance_summary = format_balance_summary(new_balance);
    let target_user = ctx.repo.get_user(&session.target_user_id).await?;
    let target_name = target_user
        .as_ref()
        .map(|u| u.display_name.clone())
        .unwrap_or_else(|| format!("User {}", session.target_user_id));
    let mention = format_user_mention_with_username(
        &session.target_user_id,
        &target_name,
        target_user.as_ref().and_then(|u| u.username.as_deref()),
    );

    send_private_reply(
        ctx,
        chat_id,
        is_private,
        Some(from.id),
        &format!(
            "💳 Credited <b>{}</b> to {mention} on <b>{}</b> ({balance_summary}).",
            format_sgd(amount_i64),
            escape_html(&plan_record.plan.name),
        ),
        Some(msg.message_id),
        None,
        true,
    )
    .await?;

    Ok(true)
}

async fn handle_member_charge_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    session_key: &str,
    mut session: MemberCreditSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();

    let Some(plan_record) = ctx.repo.get_plan(&session.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Plan not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Only the plan host can charge members.",
            Some(msg.message_id),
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
            Some(from.id),
            "Plan is archived.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    if session.target_user_id == plan_record.plan.host_user_id
        || !is_member_associated_with_plan(ctx, &plan_record.plan.id, &session.target_user_id)
            .await?
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Member not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    let Some(amount_cents) = parse_sgd_to_cents(text) else {
        let sent = send_force_reply_prompt(
            ctx,
            chat_id,
            "Invalid SGD amount. Reply with a number like <code>3.50</code> (or /cancel).",
            Some(msg.message_id),
        )
        .await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_member_charge_session(ctx, session_key, &session).await?;
        return Ok(true);
    };

    let Ok(amount_i64) = i64::try_from(amount_cents) else {
        let sent = send_force_reply_prompt(
            ctx,
            chat_id,
            "Amount is too large. Reply with a valid SGD amount (or /cancel).",
            Some(msg.message_id),
        )
        .await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_member_charge_session(ctx, session_key, &session).await?;
        return Ok(true);
    };

    let entry = LedgerEntry {
        id: ctx.ids.next_id("led"),
        plan_id: plan_record.plan.id.clone(),
        cycle_id: None,
        member_user_id: session.target_user_id.clone(),
        kind: LedgerEntryKind::Adjustment,
        amount_cents: amount_i64,
        note: Some("Charged by host".to_string()),
        actor_user_id: caller_id.clone(),
        created_at: ctx.now_iso.to_owned(),
    };
    ctx.repo.append_ledger_entry(&entry).await?;
    ctx.repo.delete_setup_session(session_key).await?;
    log_plan_activity(
        ctx,
        &plan_record.plan.id,
        "charged",
        Some(&caller_id),
        Some(&session.target_user_id),
        Some(amount_i64),
        None,
    )
    .await;

    let _ = refresh_cycle_summary_card(ctx, &plan_record).await;

    let entries = ctx.repo.list_ledger_entries(&plan_record.plan.id).await?;
    let balances = compute_member_balances(&entries)?;
    let new_balance = balances.get(&session.target_user_id).copied().unwrap_or(0);
    let balance_summary = format_balance_summary(new_balance);
    let target_user = ctx.repo.get_user(&session.target_user_id).await?;
    let target_name = target_user
        .as_ref()
        .map(|u| u.display_name.clone())
        .unwrap_or_else(|| format!("User {}", session.target_user_id));
    let mention = format_user_mention_with_username(
        &session.target_user_id,
        &target_name,
        target_user.as_ref().and_then(|u| u.username.as_deref()),
    );

    send_private_reply(
        ctx,
        chat_id,
        is_private,
        Some(from.id),
        &format!(
            "➕ Charged <b>{}</b> to {mention} on <b>{}</b> ({balance_summary}).",
            format_sgd(amount_i64),
            escape_html(&plan_record.plan.name),
        ),
        Some(msg.message_id),
        None,
        true,
    )
    .await?;

    Ok(true)
}

async fn handle_member_nickname_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    session_key: &str,
    mut session: MemberCreditSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();

    let Some(plan_record) = ctx.repo.get_plan(&session.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Plan not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Only the plan host can manage members.",
            Some(msg.message_id),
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
            Some(from.id),
            "Plan is archived.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    if session.target_user_id == plan_record.plan.host_user_id
        || !is_member_associated_with_plan(ctx, &plan_record.plan.id, &session.target_user_id)
            .await?
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Member not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("clear") || trimmed == "-" {
        let updated = ctx
            .repo
            .set_member_nickname(
                &plan_record.plan.id,
                &session.target_user_id,
                None,
                ctx.now_iso,
            )
            .await?;
        ctx.repo.delete_setup_session(session_key).await?;
        if updated {
            log_plan_activity(
                ctx,
                &plan_record.plan.id,
                "nickname_set",
                Some(&caller_id),
                Some(&session.target_user_id),
                None,
                Some("cleared".to_string()),
            )
            .await;
            let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
            send_private_reply(
                ctx,
                chat_id,
                is_private,
                Some(from.id),
                "🏷 Nickname cleared.",
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
        } else {
            send_private_reply(
                ctx,
                chat_id,
                is_private,
                Some(from.id),
                "Member not found.",
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
        }
        return Ok(true);
    }

    let char_count = trimmed.chars().count();
    if char_count == 0 || char_count > MAX_NICKNAME_CHARS {
        let sent = send_force_reply_prompt(
            ctx,
            chat_id,
            &format!(
                "Nickname must be 1–{MAX_NICKNAME_CHARS} chars (or reply <code>clear</code> to reset, /cancel to stop)."
            ),
            Some(msg.message_id),
        )
        .await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_member_nickname_session(ctx, session_key, &session).await?;
        return Ok(true);
    }

    let updated = ctx
        .repo
        .set_member_nickname(
            &plan_record.plan.id,
            &session.target_user_id,
            Some(trimmed),
            ctx.now_iso,
        )
        .await?;
    ctx.repo.delete_setup_session(session_key).await?;
    if updated {
        log_plan_activity(
            ctx,
            &plan_record.plan.id,
            "nickname_set",
            Some(&caller_id),
            Some(&session.target_user_id),
            None,
            Some("set".to_string()),
        )
        .await;
        let _ = refresh_cycle_summary_card(ctx, &plan_record).await;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            &format!("🏷 Nickname updated to <b>{}</b>.", escape_html(trimmed)),
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
    } else {
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(from.id),
            "Member not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
    }

    Ok(true)
}

async fn is_member_associated_with_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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

fn add_member_picker_keyboard(request_id: i32) -> ReplyMarkup {
    ReplyMarkup::ReplyKeyboard(ReplyKeyboardMarkup {
        keyboard: vec![vec![KeyboardButton {
            text: "👥 Pick Friends".to_string(),
            request_users: Some(KeyboardButtonRequestUsers {
                request_id,
                user_is_bot: Some(false),
                max_quantity: Some(10),
                request_name: Some(true),
                request_username: Some(true),
            }),
        }]],
        resize_keyboard: Some(true),
        one_time_keyboard: Some(true),
        selective: Some(true),
    })
}

async fn start_add_member_picker<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller: &TelegramUser,
    plan_record: &PlanRecord,
    reply_to_message_id: Option<i64>,
) -> Result<(), BotError> {
    let request_id = next_request_id(ctx);
    let kb = add_member_picker_keyboard(request_id);

    let base_text = "Tap <b>👥 Pick Friends</b> below to assign members, or reply with <code>@username</code> (in groups, you can also reply to a friend with /addmember). /cancel to stop.";
    let text = if !is_private && reply_to_message_id.is_none() {
        let mention = format_user_mention(&caller.id.to_string(), &caller.display_name());
        format!("{mention} — {base_text}")
    } else {
        base_text.to_string()
    };

    let sent = ctx
        .api
        .send_message(SendMessageRequest {
            chat_id: Some(chat_id.to_string()),
            text,
            parse_mode: Some("HTML"),
            reply_to_message_id,
            reply_markup: Some(kb),
            ephemeral: None,
            link_preview_options: Some(LinkPreviewOptions::disabled()),
        })
        .await?;

    let sess_key = setup_session_key(chat_id, caller.id);
    save_add_member_session(
        ctx,
        &sess_key,
        &AddMemberSession {
            plan_id: plan_record.plan.id.clone(),
            request_id,
            prompt_message_id: message_id_opt(&sent),
        },
    )
    .await?;

    Ok(())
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

    let non_removed: Vec<&PlanMember> = members
        .iter()
        .filter(|m| m.status != MemberStatus::Removed)
        .collect();

    let uid_refs: Vec<&str> = non_removed.iter().map(|m| m.user_id.as_str()).collect();
    let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;

    let seat_line = format_seat_progress_from_members(plan, &members);
    let mut text = format!(
        "<b>👥 Members — {}</b>\n{seat_line}\n",
        escape_html(&plan.name)
    );

    let mut rows = Vec::new();
    let mut has_non_host = false;

    if non_removed.is_empty() {
        text.push_str("\n• No members yet.");
    } else {
        text.push('\n');
        for (idx, member) in non_removed.iter().enumerate() {
            let user_rec = users_by_id.get(&member.user_id);
            let display_name = nicknames
                .get(&member.user_id)
                .cloned()
                .or_else(|| user_rec.map(|u| u.display_name.clone()))
                .unwrap_or_else(|| format!("User {}", member.user_id));
            let username = user_rec.and_then(|u| u.username.as_deref());
            let dm_enabled = user_rec.is_some_and(|u| u.dm_enabled);
            let bal = balances.get(&member.user_id).copied().unwrap_or(0);
            let has_ledger_activity = active_ledger_users.contains(member.user_id.as_str());
            let is_paused = member.status == MemberStatus::Paused;
            let is_host = member.user_id == plan.host_user_id;

            let mention =
                format_user_mention_with_username(&member.user_id, &display_name, username);
            let paused_tag = if is_paused { " ⏸" } else { "" };
            if is_host {
                let _ = writeln!(text, "• {mention} — Host{paused_tag}");
            } else {
                has_non_host = true;
                let reg_badge = if dm_enabled { " ✅" } else { " ⚠️" };
                let bal_text = format_member_compact_status(bal, has_ledger_activity);
                let _ = writeln!(text, "• {mention} — {bal_text}{paused_tag}{reg_badge}");
            }

            if idx < MAX_MEMBER_LIST_BUTTONS {
                let short_name = truncate_label(&display_name, 16);
                let bal_or_status = if is_host {
                    "Host".to_string()
                } else if is_paused {
                    "⏸ Paused".to_string()
                } else if bal > 0 {
                    format_sgd(bal)
                } else if bal < 0 {
                    format!("+{}", format_sgd_abs(bal))
                } else if !has_ledger_activity {
                    "Unbilled".to_string()
                } else {
                    "Paid".to_string()
                };
                if let Some(btn) = callback_button(
                    format!("👤 {short_name} ({bal_or_status})"),
                    &CallbackAction::MemberAction {
                        plan_id: plan.id.clone(),
                        action: "v".to_string(),
                        user_id: member.user_id.clone(),
                    },
                ) {
                    rows.push(vec![btn]);
                }
            }
        }
    }

    if plan.status != PlanStatus::Archived {
        if let Some(btn) = callback_button(
            "➕ Add Member",
            &CallbackAction::MemberAction {
                plan_id: plan.id.clone(),
                action: "add".to_string(),
                user_id: "0".to_string(),
            },
        ) {
            rows.push(vec![btn]);
        }

        rows.push(invite_button_row(
            ctx.bot_username,
            &plan.id,
            &plan.name,
            "📋 Copy Invite",
            "📤 Share",
        ));
    }

    if let Some(btn) = callback_button(
        "⬅️ Back",
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }

    let mut rendered = text.trim_end().to_string();
    if has_non_host {
        rendered.push_str("\n\n<i>✅ Bot DM on · ⚠️ Not registered</i>");
    }

    Ok((
        rendered,
        InlineKeyboardMarkup {
            inline_keyboard: rows,
        },
    ))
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
    let orig_name = user_rec
        .as_ref()
        .map(|u| u.display_name.clone())
        .unwrap_or_else(|| format!("User {target_uid}"));
    let nickname = nicknames.get(target_uid);
    let display_name = nickname.cloned().unwrap_or_else(|| orig_name.clone());
    let username = user_rec.as_ref().and_then(|u| u.username.as_deref());
    let dm_enabled = user_rec.as_ref().is_some_and(|u| u.dm_enabled);
    let has_ledger_activity = entries.iter().any(|e| e.member_user_id == target_uid);

    let is_archived = plan.status == PlanStatus::Archived;
    let is_host = target_uid == plan.host_user_id;

    let status_label = match member.map(|m| m.status) {
        Some(MemberStatus::Active) => "Active",
        Some(MemberStatus::Paused) => "Paused ⏸",
        Some(MemberStatus::Removed) => "Removed",
        None => "Not enrolled",
    };
    let dm_label = if dm_enabled {
        "✅ Registered"
    } else {
        "⚠️ Not registered (share invite link)"
    };
    let bal_summary = format_member_balance_label(bal, is_host, has_ledger_activity);
    let mention = format_user_mention_with_username(target_uid, &display_name, username);
    let telegram_line = if nickname.is_some() {
        format!("\nTelegram: {}", escape_html(&orig_name))
    } else {
        String::new()
    };

    let text = format!(
        "👤 <b>{mention}</b> — <b>{}</b>{telegram_line}\n\
         Status: {status_label}\n\
         Balance: {bal_summary}\n\
         Bot DM: {dm_label}",
        escape_html(&plan.name),
    );

    let mut rows = Vec::new();

    if !is_archived {
        // Row 1: Mark Paid (when bal > 0) + Charge (share) (when !is_host and share known)
        let mut row1 = Vec::new();
        if bal > 0
            && let Some(btn) = callback_button(
                format!("✅ Mark Paid ({})", format_sgd(bal)),
                &CallbackAction::MemberAction {
                    plan_id: plan.id.clone(),
                    action: "mp".to_string(),
                    user_id: target_uid.to_owned(),
                },
            )
        {
            row1.push(btn);
        }

        if !is_host
            && let Some(share) = preview_member_share_cents(plan, &members)
            && let Some(btn) = callback_button(
                format!("➕ Charge ({})", format_sgd_u64(share)),
                &CallbackAction::MemberAction {
                    plan_id: plan.id.clone(),
                    action: "cs".to_string(),
                    user_id: target_uid.to_owned(),
                },
            )
        {
            row1.push(btn);
        }
        if !row1.is_empty() {
            rows.push(row1);
        }

        if !is_host {
            // Row 2: Credit + Custom Charge
            let mut row2 = Vec::new();
            if let Some(btn) = callback_button(
                "💳 Credit",
                &CallbackAction::MemberAction {
                    plan_id: plan.id.clone(),
                    action: "cr".to_string(),
                    user_id: target_uid.to_owned(),
                },
            ) {
                row2.push(btn);
            }
            if let Some(btn) = callback_button(
                "➕ Custom Charge",
                &CallbackAction::MemberAction {
                    plan_id: plan.id.clone(),
                    action: "cc".to_string(),
                    user_id: target_uid.to_owned(),
                },
            ) {
                row2.push(btn);
            }
            if !row2.is_empty() {
                rows.push(row2);
            }

            // Row 3: Nickname + Pause/Resume
            let mut row3 = Vec::new();
            if let Some(btn) = callback_button(
                "🏷 Nickname",
                &CallbackAction::MemberAction {
                    plan_id: plan.id.clone(),
                    action: "nn".to_string(),
                    user_id: target_uid.to_owned(),
                },
            ) {
                row3.push(btn);
            }
            match member.map(|m| m.status) {
                Some(MemberStatus::Active) => {
                    if let Some(btn) = callback_button(
                        "⏸ Pause",
                        &CallbackAction::MemberAction {
                            plan_id: plan.id.clone(),
                            action: "p".to_string(),
                            user_id: target_uid.to_owned(),
                        },
                    ) {
                        row3.push(btn);
                    }
                }
                Some(MemberStatus::Paused) => {
                    if let Some(btn) = callback_button(
                        "▶️ Resume",
                        &CallbackAction::MemberAction {
                            plan_id: plan.id.clone(),
                            action: "r".to_string(),
                            user_id: target_uid.to_owned(),
                        },
                    ) {
                        row3.push(btn);
                    }
                }
                _ => {}
            }
            if !row3.is_empty() {
                rows.push(row3);
            }
        }
    }

    // Row 4: Remove (when !is_archived && !is_host && not removed) + Members
    let mut row4 = Vec::new();
    if !is_archived
        && !is_host
        && member.is_some_and(|m| m.status != MemberStatus::Removed)
        && let Some(btn) = callback_button(
            "❌ Remove",
            &CallbackAction::MemberAction {
                plan_id: plan.id.clone(),
                action: "rm".to_string(),
                user_id: target_uid.to_owned(),
            },
        )
    {
        row4.push(btn);
    }
    if let Some(btn) = callback_button(
        "⬅️ Members",
        &CallbackAction::MemberAction {
            plan_id: plan.id.clone(),
            action: "list".to_string(),
            user_id: "0".to_string(),
        },
    ) {
        row4.push(btn);
    }
    if !row4.is_empty() {
        rows.push(row4);
    }

    Ok(Some((
        text,
        InlineKeyboardMarkup {
            inline_keyboard: rows,
        },
    )))
}

async fn extract_targets_from_message<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    args: &str,
    caller_id: &str,
    allow_reply_target: bool,
) -> Result<ExtractedTargets, BotError> {
    let mut targets: Vec<ResolvedTarget> = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut had_explicit_target_input = false;
    let mut skipped_bot = false;
    let mut skipped_host = false;
    let mut unresolved_usernames = Vec::new();

    if allow_reply_target
        && let Some(replied_user) = msg
            .reply_to_message
            .as_deref()
            .and_then(|r| r.from.as_ref())
    {
        had_explicit_target_input = true;
        if replied_user.is_bot {
            skipped_bot = true;
        } else if replied_user.id.to_string() == caller_id {
            skipped_host = true;
        } else {
            let uid = replied_user.id.to_string();
            if seen_ids.insert(uid.clone()) {
                targets.push(ResolvedTarget {
                    user_id: uid,
                    display_name: replied_user.display_name(),
                    username: replied_user.username.clone(),
                    upsert_needed: true,
                });
            }
        }
    }

    // Extract `text_mention` entities (users without usernames or direct tap mentions).
    let mut text_mention_names: BTreeSet<String> = BTreeSet::new();
    for entity in &msg.entities {
        if entity.entity_type == "text_mention"
            && let Some(u) = &entity.user
        {
            had_explicit_target_input = true;
            for part in u.display_name().split_whitespace() {
                text_mention_names.insert(part.to_ascii_lowercase());
            }
            for part in u.first_name.split_whitespace() {
                text_mention_names.insert(part.to_ascii_lowercase());
            }
            if u.is_bot {
                skipped_bot = true;
            } else if u.id.to_string() == caller_id {
                skipped_host = true;
            } else {
                let uid = u.id.to_string();
                if seen_ids.insert(uid.clone()) {
                    targets.push(ResolvedTarget {
                        user_id: uid,
                        display_name: u.display_name(),
                        username: u.username.clone(),
                        upsert_needed: true,
                    });
                }
            }
        }
    }

    // Extract `@username` tokens and collect remaining tokens as optional plan filter.
    let mut filter_tokens = Vec::new();
    for token in args.split_whitespace() {
        if let Some(raw_handle) = token.strip_prefix('@') {
            let cleaned = raw_handle.trim_end_matches([',', '.', ';', ':']);
            if !cleaned.is_empty() {
                had_explicit_target_input = true;
                if let Some(user_rec) = ctx.repo.get_user_by_username(cleaned).await? {
                    if user_rec.telegram_user_id == caller_id {
                        skipped_host = true;
                    } else if seen_ids.insert(user_rec.telegram_user_id.clone()) {
                        targets.push(ResolvedTarget {
                            user_id: user_rec.telegram_user_id,
                            display_name: user_rec.display_name,
                            username: user_rec.username,
                            upsert_needed: false,
                        });
                    }
                } else {
                    unresolved_usernames.push(cleaned.to_owned());
                }
                continue;
            }
        }
        if !text_mention_names.contains(&token.to_ascii_lowercase()) {
            filter_tokens.push(token);
        }
    }

    Ok(ExtractedTargets {
        targets,
        had_explicit_target_input,
        skipped_bot,
        skipped_host,
        unresolved_usernames,
        plan_filter: filter_tokens.join(" "),
    })
}

async fn enroll_targets_and_format_summary<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    actor_user_id: &str,
    extracted: ExtractedTargets,
) -> Result<String, BotError> {
    let mut added_names = Vec::new();
    for target in extracted.targets {
        if target.user_id == plan_record.plan.host_user_id {
            continue;
        }
        if target.upsert_needed {
            ctx.repo
                .upsert_user(
                    &target.user_id,
                    &target.display_name,
                    target.username.as_deref(),
                    None,
                    None,
                    ctx.now_iso,
                )
                .await?;
        }
        ctx.repo
            .upsert_plan_member(
                &plan_record.plan.id,
                &target.user_id,
                MemberStatus::Active,
                ctx.now_iso,
            )
            .await?;
        log_plan_activity(
            ctx,
            &plan_record.plan.id,
            "member_added",
            Some(actor_user_id),
            Some(&target.user_id),
            None,
            None,
        )
        .await;
        added_names.push(target.display_name);
    }

    let escaped_plan = escape_html(&plan_record.plan.name);
    let mut parts = Vec::new();
    if !added_names.is_empty() {
        let escaped: Vec<String> = added_names
            .iter()
            .map(|n| format!("<b>{}</b>", escape_html(n)))
            .collect();
        let noun = if added_names.len() == 1 {
            "member"
        } else {
            "members"
        };
        parts.push(format!(
            "✅ Added {} {noun} to <b>{escaped_plan}</b>: {}",
            added_names.len(),
            escaped.join(", ")
        ));
        parts.push(format_seat_progress_line(ctx, &plan_record.plan).await?);
    } else if extracted.skipped_bot {
        parts.push("You can't add a bot to a plan.".to_string());
    } else if extracted.skipped_host {
        parts.push("You already host this plan.".to_string());
    }

    if !extracted.unresolved_usernames.is_empty() {
        let missing = extracted
            .unresolved_usernames
            .iter()
            .map(|u| format!("<code>@{}</code>", escape_html(u)))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!(
            "Couldn't find {missing} — ask them to tap the invite link or use 👥 Members → ➕ Add Member."
        ));
    }

    if parts.is_empty() {
        parts.push("No new members added.".to_string());
    }

    Ok(parts.join("\n"))
}

async fn format_seat_progress_line<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan: &Plan,
) -> Result<String, BotError> {
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    Ok(format_seat_progress_from_members(plan, &members))
}

fn format_seat_progress_from_members(plan: &Plan, members: &[PlanMember]) -> String {
    let active_slots = count_active_slots(plan, members);
    match (preview_member_share_cents(plan, members), plan.split_seats) {
        (Some(share), Some(target)) => format!(
            "Seats: <b>{active_slots}/{target}</b> · <b>{}</b>/person",
            format_sgd_u64(share)
        ),
        (Some(share), None) => {
            let unit = if active_slots == 1 { "seat" } else { "seats" };
            format!(
                "Seats: <b>{active_slots}</b> {unit} (Auto) · <b>{}</b>/person",
                format_sgd_u64(share)
            )
        }
        (None, Some(target)) => format!("Seats: <b>{active_slots}/{target}</b>"),
        (None, None) => format!("Seats: <b>{active_slots}</b> (Auto)"),
    }
}

fn next_request_id<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
) -> i32 {
    let raw_id = ctx.ids.next_id("req");
    let mut h: u32 = (ctx.now_unix_secs as u32).wrapping_mul(2_654_435_761);
    for b in raw_id.bytes() {
        h = h.wrapping_mul(31).wrapping_add(u32::from(b));
    }
    let positive = (h & 0x7FFF_FFFF) as i32;
    if positive == 0 { 1 } else { positive }
}

async fn send_remove_keyboard_message<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
) -> Result<(), BotError> {
    ctx.api
        .send_message(SendMessageRequest {
            chat_id: Some(chat_id.to_owned()),
            text: text.to_owned(),
            parse_mode: Some("HTML"),
            reply_to_message_id,
            reply_markup,
            ephemeral: None,
            link_preview_options: Some(LinkPreviewOptions::disabled()),
        })
        .await?;
    Ok(())
}

async fn save_add_member_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &AddMemberSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_ADD_MEMBER, &state_json, &expires_at)
        .await?;
    Ok(())
}

fn format_member_compact_status(bal: i64, has_ledger_activity: bool) -> String {
    if bal > 0 {
        format!("Owes <b>{}</b>", format_sgd(bal))
    } else if bal < 0 {
        format!("Credit <b>{}</b>", format_sgd_abs(bal))
    } else if !has_ledger_activity {
        "Unbilled".to_string()
    } else {
        "Paid".to_string()
    }
}

fn format_member_balance_label(bal: i64, is_host: bool, has_ledger_activity: bool) -> String {
    if is_host {
        "Host".to_string()
    } else if bal > 0 {
        format!("Owes <b>{}</b>", format_sgd(bal))
    } else if bal < 0 {
        format!("Credit <b>{}</b>", format_sgd_abs(bal))
    } else if !has_ledger_activity {
        "Unbilled".to_string()
    } else {
        "Paid".to_string()
    }
}

async fn save_member_credit_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &MemberCreditSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_MEMBER_CREDIT, &state_json, &expires_at)
        .await?;
    Ok(())
}

async fn save_member_charge_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &MemberCreditSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_MEMBER_CHARGE, &state_json, &expires_at)
        .await?;
    Ok(())
}

async fn save_member_nickname_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &MemberCreditSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_MEMBER_NICKNAME, &state_json, &expires_at)
        .await?;
    Ok(())
}
