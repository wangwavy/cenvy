//! The /status screen: plans, balances, and the buttons of each plan.

use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{
    LedgerEntryKind, MemberStatus, PlanStatus, amount_due, compute_member_balances,
    preview_member_share_cents,
};
use storage::{PlanRecord, SqlExecutor};

use crate::access::{is_other_group, may_see_plan};
use crate::callbacks::CallbackAction;
use crate::commands::{MAX_PLAN_BUTTONS, count_active_slots, plan_location_label};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{
    MemberBalanceDisplay, PlanStatusSummary, counted, escape_html, format_sgd, format_status_text,
    member_labels, month_label, visible_len,
};
use crate::keyboard::label_with_name;
use crate::reach::{GroupRoll, Presence};
use crate::replies::{answer_callback, edit_or_send, send_private_reply_for_callback};
use crate::setup_flow::{back_to_plan_button, callback_button};
use crate::telegram_api::{
    InlineKeyboardButton, InlineKeyboardMarkup, ReplyMarkup, TelegramApi, TelegramCallbackQuery,
    TelegramMessage,
};

const MAX_STATUS_PLANS: usize = 8;
const MAX_STATUS_HTML_CHARS: usize = 4_000;

pub(crate) struct OwnedMemberDisplay {
    pub user_id: String,
    pub display_name: String,
    pub username: Option<String>,
    pub balance_cents: i64,
    pub said_paid_cents: u64,
    pub has_ledger_activity: bool,
    pub is_unreachable: bool,
    pub is_paused: bool,
}

impl OwnedMemberDisplay {
    pub(crate) fn as_row(&self) -> MemberBalanceDisplay<'_> {
        MemberBalanceDisplay {
            user_id: &self.user_id,
            display_name: &self.display_name,
            username: self.username.as_deref(),
            balance_cents: self.balance_cents,
            said_paid_cents: self.said_paid_cents,
            has_ledger_activity: self.has_ledger_activity,
            is_unreachable: self.is_unreachable,
            is_paused: self.is_paused,
        }
    }
}

struct PlanStatusInputs {
    user_ids: Vec<String>,
    non_host_member_ids: Vec<String>,
    nicknames: BTreeMap<String, String>,
    paused_users: BTreeSet<String>,
    balances: BTreeMap<String, i64>,
    active_ledger_users: BTreeSet<String>,
    said_paid: BTreeMap<String, u64>,
    anyone_owes: bool,
    caller_due_cents: i64,
    caller_pending_claim_id: Option<String>,
    per_person_cents: Option<u64>,
    active_slots: u64,
    latest_cycle_key: Option<String>,
    latest_cycle_billed_count: usize,
    sees_only_self: bool,
}

struct PlanKeyboardMeta {
    /// Someone in the group who is not in the plan and owes it nothing.
    caller_can_join: bool,
    /// Whether the caller is a member, host, or has ledger history/debt on the plan.
    caller_is_involved: bool,
    pending_count: usize,
    /// Someone has to pay, and hasn't said that they did.
    anyone_owes: bool,
    /// What the caller still has to pay, after what already waits for the host.
    caller_due_cents: i64,
    caller_pending_claim_id: Option<String>,
}

pub(crate) async fn handle_status<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    send_status_view(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        msg.chat.title.as_deref(),
        msg.from.as_ref().map(|u| u.id),
        Some(msg.message_id),
        None,
        None,
        None,
    )
    .await
}

/// Shows the caller's plans, or just `only_plan` if it is one of them.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_status_view<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    chat_title: Option<&str>,
    caller_user_id: Option<i64>,
    reply_to_message_id: Option<i64>,
    callback_query_id: Option<&str>,
    edit_message_id: Option<i64>,
    only_plan: Option<&str>,
) -> Result<(), BotError> {
    let chat_id_str = chat_id.to_string();
    let caller_id_str = caller_user_id.map(|id| id.to_string());

    let mut plans = if is_private {
        let Some(ref caller_id) = caller_id_str else {
            return Ok(());
        };
        ctx.repo.list_plans_for_user(caller_id).await?
    } else {
        ctx.repo.list_plans_by_chat(&chat_id_str, false).await?
    };

    if !is_private && let Some(caller_id) = &caller_id_str {
        let closed = ctx.repo.list_plans_closed_to(caller_id).await?;
        if !closed.is_empty() {
            let mut kept = Vec::with_capacity(plans.len());
            for rec in plans {
                if !closed.contains(&rec.plan.id) {
                    kept.push(rec);
                    continue;
                }
                // A removed member who still owes money must still be able to view and settle it.
                let entries = ctx.repo.list_ledger_entries(&rec.plan.id).await?;
                let bal = compute_member_balances(&entries)?
                    .get(caller_id)
                    .copied()
                    .unwrap_or(0);
                if bal != 0 {
                    kept.push(rec);
                }
            }
            plans = kept;
        }
    }

    let has_other_plans = plans.len() > 1;
    if let Some(plan_id) = only_plan
        && plans.iter().any(|p| p.plan.id == plan_id)
    {
        plans.retain(|p| p.plan.id == plan_id);
    }

    if plans.is_empty() {
        let empty_text = "No plans yet. Tap <b>New Plan</b> to start one.\n\nJoining a friend's plan? Ask them for its invite link.";
        let empty_kb = callback_button(
            "➕ New Plan",
            &CallbackAction::Nav {
                target: "new".to_string(),
            },
        )
        .map(|btn| InlineKeyboardMarkup::new(vec![vec![btn]]));
        if let Some(mid) = edit_message_id.filter(|_| is_private) {
            edit_or_send(ctx, &chat_id_str, mid, empty_text.to_string(), empty_kb).await?;
        } else {
            send_private_reply_for_callback(
                ctx,
                chat_id,
                is_private,
                caller_user_id,
                callback_query_id,
                empty_text,
                reply_to_message_id,
                empty_kb.map(ReplyMarkup::InlineKeyboard),
                true,
            )
            .await?;
        }
        return Ok(());
    }

    // Lazily refresh stored group title in one bulk update when viewing a group chat.
    if !is_private && let Some(live_title) = chat_title.map(str::trim).filter(|s| !s.is_empty()) {
        let needs_backfill = plans
            .iter()
            .any(|p| p.plan.chat_id == chat_id_str && p.chat_title.as_deref() != Some(live_title));
        if needs_backfill
            && ctx
                .repo
                .backfill_chat_title(&chat_id_str, live_title, ctx.now_iso)
                .await
                .is_ok()
        {
            for plan_rec in &mut plans {
                if plan_rec.plan.chat_id == chat_id_str {
                    plan_rec.chat_title = Some(live_title.to_owned());
                }
            }
        }
    }

    let total_plans = plans.len();
    let visible_plans = &plans[..total_plans.min(MAX_STATUS_PLANS)];
    let mut per_plan_inputs = Vec::with_capacity(visible_plans.len());
    let mut all_user_ids: BTreeSet<String> = BTreeSet::new();

    for plan_rec in visible_plans {
        let members = ctx.repo.list_plan_members(&plan_rec.plan.id).await?;
        let nicknames = ctx
            .repo
            .list_plan_member_nicknames(&plan_rec.plan.id)
            .await?;
        let pending_claims = ctx.repo.list_pending_claims(&plan_rec.plan.id).await?;
        let entries = ctx.repo.list_ledger_entries(&plan_rec.plan.id).await?;
        let balances = compute_member_balances(&entries)?;

        let active_ledger_users: BTreeSet<String> =
            entries.iter().map(|e| e.member_user_id.clone()).collect();
        let plan = &plan_rec.plan;
        let anyone_owes = balances.iter().any(|(uid, &cents)| {
            *uid != plan.host_user_id && amount_due(&plan.id, uid, cents, &pending_claims) > 0
        });
        let caller_due_cents = caller_id_str.as_deref().map_or(0, |cid| {
            let balance = balances.get(cid).copied().unwrap_or(0);
            amount_due(&plan_rec.plan.id, cid, balance, &pending_claims)
        });
        let caller_pending_claim_id = caller_id_str.as_deref().and_then(|cid| {
            pending_claims
                .iter()
                .find(|c| c.member_user_id == cid)
                .map(|c| c.id.clone())
        });
        let said_paid: BTreeMap<String, u64> = pending_claims
            .into_iter()
            .map(|claim| (claim.member_user_id, claim.amount_cents))
            .collect();

        // In their own chat, a member sees their own balance. Not everyone with an invite link is
        // in the group, and what the others owe is for the group and the host.
        let sees_only_self =
            is_private && caller_id_str.as_deref() != Some(plan_rec.plan.host_user_id.as_str());

        let mut seen = BTreeSet::new();
        let mut paused_users = BTreeSet::new();
        let mut user_ids = Vec::new();
        let mut non_host_member_ids = Vec::new();
        for member in &members {
            if member.status != MemberStatus::Removed
                && member.user_id != plan_rec.plan.host_user_id
            {
                non_host_member_ids.push(member.user_id.clone());
            }
            if sees_only_self && Some(member.user_id.as_str()) != caller_id_str.as_deref() {
                continue;
            }
            if member.status == MemberStatus::Paused {
                paused_users.insert(member.user_id.clone());
            }
            if member.status != MemberStatus::Removed && seen.insert(member.user_id.clone()) {
                all_user_ids.insert(member.user_id.clone());
                user_ids.push(member.user_id.clone());
            }
        }
        for (uid, &bal) in &balances {
            if sees_only_self && Some(uid.as_str()) != caller_id_str.as_deref() {
                continue;
            }
            if bal != 0 && seen.insert(uid.clone()) {
                all_user_ids.insert(uid.clone());
                user_ids.push(uid.clone());
            }
        }

        let (latest_cycle_key, latest_cycle_billed_count) = if sees_only_self {
            (None, 0)
        } else if let Some(cycle) = ctx.repo.get_latest_cycle(&plan_rec.plan.id).await? {
            let billed_count: usize = entries
                .iter()
                .filter(|e| {
                    e.kind == LedgerEntryKind::Debit && e.cycle_id.as_deref() == Some(&cycle.id)
                })
                .map(|e| e.member_user_id.as_str())
                .collect::<BTreeSet<_>>()
                .len();
            (Some(cycle.cycle_key), billed_count)
        } else {
            (None, 0)
        };

        let active_slots = count_active_slots(&plan_rec.plan, &members);
        let per_person_cents = preview_member_share_cents(
            &plan_rec.plan,
            &members,
            caller_id_str.as_deref().unwrap_or_default(),
        );

        per_plan_inputs.push(PlanStatusInputs {
            user_ids,
            non_host_member_ids,
            nicknames,
            paused_users,
            balances,
            active_ledger_users,
            said_paid,
            anyone_owes,
            caller_due_cents,
            caller_pending_claim_id,
            per_person_cents,
            active_slots,
            latest_cycle_key,
            latest_cycle_billed_count,
            sees_only_self,
        });
    }

    let all_uid_refs: Vec<&str> = all_user_ids.iter().map(String::as_str).collect();
    let users_by_id = ctx.repo.get_users_by_ids(&all_uid_refs).await?;

    let mut owned_members_per_plan: Vec<Vec<OwnedMemberDisplay>> =
        Vec::with_capacity(per_plan_inputs.len());
    let mut location_labels: Vec<String> = Vec::with_capacity(per_plan_inputs.len());
    let mut cycle_summaries: Vec<Option<String>> = Vec::with_capacity(per_plan_inputs.len());
    let mut kb_meta: Vec<PlanKeyboardMeta> = Vec::with_capacity(per_plan_inputs.len());

    let mut rolls_by_chat: BTreeMap<String, Option<GroupRoll>> = BTreeMap::new();
    for (rec, inputs) in visible_plans.iter().zip(per_plan_inputs.iter()) {
        let has_dm_members = inputs
            .non_host_member_ids
            .iter()
            .any(|uid| users_by_id.get(uid).is_some_and(|u| u.dm_enabled));
        location_labels.push(plan_location_label(rec, has_dm_members));
        // Only the host sees this, and only from what is already known, so the screen stays quick.
        let is_hosted = caller_id_str.as_deref() == Some(rec.plan.host_user_id.as_str());
        let is_group_plan = rec.plan.chat_id.starts_with('-');
        if is_hosted && !rolls_by_chat.contains_key(&rec.plan.chat_id) {
            let loaded = GroupRoll::load(ctx, &rec.plan.chat_id).await?;
            rolls_by_chat.insert(rec.plan.chat_id.clone(), loaded);
        }
        let roll = if is_hosted {
            rolls_by_chat
                .get(&rec.plan.chat_id)
                .and_then(Option::as_ref)
        } else {
            None
        };
        let gets_group_posts = |uid: &str| match &roll {
            Some(roll) => roll.known(ctx, uid) != Some(Presence::Out),
            None => is_group_plan,
        };
        let user_ids: Vec<&str> = inputs.user_ids.iter().map(String::as_str).collect();
        let mut names = member_labels(&user_ids, &inputs.nicknames, &users_by_id);
        let rows: Vec<OwnedMemberDisplay> = inputs
            .user_ids
            .iter()
            .map(|uid| {
                let user_rec = users_by_id.get(uid);
                let display_name = names.remove(uid).unwrap_or_default();
                let username = user_rec.and_then(|u| u.username.clone());
                let dm_enabled = user_rec.is_some_and(|u| u.dm_enabled);
                let balance_cents = inputs.balances.get(uid).copied().unwrap_or(0);
                let said_paid_cents = inputs.said_paid.get(uid).copied().unwrap_or(0);
                let has_ledger_activity = inputs.active_ledger_users.contains(uid);
                let is_paused = inputs.paused_users.contains(uid);
                OwnedMemberDisplay {
                    user_id: uid.clone(),
                    display_name,
                    username,
                    balance_cents,
                    said_paid_cents,
                    has_ledger_activity,
                    is_unreachable: !dm_enabled && !gets_group_posts(uid),
                    is_paused,
                }
            })
            .collect();
        owned_members_per_plan.push(rows);

        let cycle_summary = if inputs.sees_only_self {
            None
        } else if let Some(cycle_key) = &inputs.latest_cycle_key {
            let total = inputs.latest_cycle_billed_count;
            if total > 0 {
                Some(format!("{} ({total} billed)", month_label(cycle_key)))
            } else {
                None
            }
        } else {
            None
        };
        cycle_summaries.push(cycle_summary);

        let is_caller = |uid: &String| caller_id_str.as_ref() == Some(uid);
        let caller_is_member = inputs.non_host_member_ids.iter().any(is_caller);
        let is_involved = caller_is_member || inputs.user_ids.iter().any(is_caller);
        kb_meta.push(PlanKeyboardMeta {
            caller_can_join: !is_private && !is_involved && rec.plan.status != PlanStatus::Archived,
            caller_is_involved: is_involved,
            pending_count: inputs.said_paid.len(),
            anyone_owes: inputs.anyone_owes,
            caller_due_cents: inputs.caller_due_cents,
            caller_pending_claim_id: inputs.caller_pending_claim_id.clone(),
        });
    }

    let borrowed_rows: Vec<Vec<MemberBalanceDisplay<'_>>> = owned_members_per_plan
        .iter()
        .map(|rows| rows.iter().map(OwnedMemberDisplay::as_row).collect())
        .collect();

    let summaries: Vec<PlanStatusSummary<'_>> = visible_plans
        .iter()
        .enumerate()
        .map(|(idx, rec)| {
            let is_host = caller_id_str.as_deref() == Some(rec.plan.host_user_id.as_str());
            PlanStatusSummary {
                plan_name: &rec.plan.name,
                status: rec.plan.status,
                cadence: rec.plan.cadence,
                total_cents: rec.plan.total_cents,
                next_bill_date: rec.plan.next_bill_date,
                proxy_mask: &rec.paynow_proxy_mask,
                location_label: &location_labels[idx],
                per_person_cents: per_plan_inputs[idx].per_person_cents,
                active_slots: per_plan_inputs[idx].active_slots,
                split_seats: rec.plan.split_seats,
                latest_cycle_summary: cycle_summaries[idx].as_deref(),
                host_user_id: &rec.plan.host_user_id,
                is_for_host: is_host,
                members: &borrowed_rows[idx],
            }
        })
        .collect();

    let mut render_count = visible_plans.len();
    let text = loop {
        let mut candidate = format_status_text(&summaries[..render_count]);
        if total_plans > render_count {
            let remaining = total_plans - render_count;
            let remaining = counted(remaining, "more plan");
            candidate.push_str(&format!("\n\n<i>…and {remaining}.</i>"));
        }
        if total_plans > 1 {
            candidate.push_str("\n\nTap a plan to open it.");
        }
        if render_count <= 1 || visible_len(&candidate) <= MAX_STATUS_HTML_CHARS {
            break candidate;
        }
        render_count -= 1;
    };

    let mut rows = match &plans[..] {
        [only] => plan_rows(only, &kb_meta[0], caller_id_str.as_deref(), is_private),
        _ => plan_picker_rows(&plans, &kb_meta, caller_id_str.as_deref()),
    };
    if has_other_plans && plans.len() == 1 {
        rows.extend(
            callback_button(
                "⬅️ All Plans",
                &CallbackAction::Nav {
                    target: "status".to_string(),
                },
            )
            .map(|btn| vec![btn]),
        );
    } else if plans.len() > 1 {
        rows.push(bottom_row(chat_id, is_private, ctx.bot_username));
    } else if !is_private
        && plans
            .first()
            .is_some_and(|p| caller_id_str.as_deref() != Some(p.plan.host_user_id.as_str()))
    {
        rows.push(vec![InlineKeyboardButton::url(
            "🔔 Get DMs",
            format!("https://t.me/{}?start=dm_{chat_id}", ctx.bot_username),
        )]);
    }
    let keyboard = InlineKeyboardMarkup::new(rows);

    if let Some(mid) = edit_message_id.filter(|_| is_private) {
        edit_or_send(ctx, &chat_id_str, mid, text, Some(keyboard)).await?;
    } else {
        send_private_reply_for_callback(
            ctx,
            chat_id,
            is_private,
            caller_user_id,
            callback_query_id,
            &text,
            reply_to_message_id,
            Some(ReplyMarkup::InlineKeyboard(keyboard)),
            true,
        )
        .await?;
    }
    Ok(())
}

/// Lists one button per plan, so each plan's controls stay on its own screen.
fn plan_picker_rows(
    plans: &[PlanRecord],
    meta: &[PlanKeyboardMeta],
    caller_user_id: Option<&str>,
) -> Vec<Vec<InlineKeyboardButton>> {
    plans
        .iter()
        .take(MAX_PLAN_BUTTONS)
        .enumerate()
        .filter_map(|(idx, rec)| {
            let name = &rec.plan.name;
            let is_host = caller_user_id == Some(rec.plan.host_user_id.as_str());
            // Plans past the ones shown in the text still get a button, only without the detail.
            let label = match meta.get(idx) {
                Some(info) if is_host && info.pending_count > 0 => label_with_name(
                    "⏳ ",
                    name,
                    &format!(" ({} to confirm)", info.pending_count),
                ),
                Some(info) if !is_host && info.caller_due_cents > 0 => label_with_name(
                    "💳 ",
                    name,
                    &format!(" (owe {})", format_sgd(info.caller_due_cents)),
                ),
                _ => label_with_name("📂 ", name, ""),
            };
            let open = CallbackAction::OpenPlan {
                plan_id: rec.plan.id.clone(),
            };
            callback_button(label, &open).map(|btn| vec![btn])
        })
        .collect()
}

/// The controls of one plan, for its host or for a member.
fn plan_rows(
    rec: &PlanRecord,
    info: &PlanKeyboardMeta,
    caller_user_id: Option<&str>,
    is_private: bool,
) -> Vec<Vec<InlineKeyboardButton>> {
    let plan_id = rec.plan.id.clone();
    let is_host = caller_user_id == Some(rec.plan.host_user_id.as_str());
    let mut rows = Vec::new();
    let mut add_row = |buttons: Vec<(String, CallbackAction)>| {
        let row: Vec<InlineKeyboardButton> = buttons
            .into_iter()
            .filter_map(|(label, action)| callback_button(label, &action))
            .collect();
        if !row.is_empty() {
            rows.push(row);
        }
    };
    let qr = CallbackAction::Qr {
        plan_id: plan_id.clone(),
    };

    let members = CallbackAction::MemberAction {
        plan_id: plan_id.clone(),
        action: "list".to_string(),
        user_id: "0".to_string(),
    };

    if info.caller_can_join && !is_host {
        let join = CallbackAction::Join { plan_id };
        add_row(vec![("🙋 Join Plan".to_string(), join)]);
    } else if is_host && rec.plan.status == PlanStatus::Archived {
        // An archived plan is only shown while someone still owes.
        if info.pending_count > 0 {
            add_row(vec![(
                format!("⏳ Confirm Payments ({})", info.pending_count),
                CallbackAction::PendingClaims {
                    plan_id: plan_id.clone(),
                },
            )]);
        }
        add_row(vec![
            ("👥 Members".to_string(), members),
            ("💳 PayNow QR".to_string(), qr),
        ]);
    } else if is_host {
        // Payments waiting for the host come first, because friends are waiting on them.
        if info.pending_count > 0 {
            add_row(vec![(
                format!("⏳ Confirm Payments ({})", info.pending_count),
                CallbackAction::PendingClaims {
                    plan_id: plan_id.clone(),
                },
            )]);
        }
        let mut row = vec![("👥 Members".to_string(), members)];
        if info.anyone_owes {
            let remind = CallbackAction::RemindNow {
                plan_id: plan_id.clone(),
            };
            row.push(("🔔 Remind".to_string(), remind));
        }
        add_row(row);
        let manage = CallbackAction::Edit {
            plan_id,
            field: "menu".to_string(),
        };
        add_row(vec![
            ("💳 PayNow QR".to_string(), qr),
            ("⚙️ Manage".to_string(), manage),
        ]);
    } else {
        let waiting_claim = info.caller_pending_claim_id.clone();
        let owes = info.caller_due_cents > 0;
        let can_pay = info.caller_is_involved || rec.plan.status != PlanStatus::Archived;
        if can_pay && (waiting_claim.is_none() || owes) {
            let mut row = vec![("💳 PayNow QR".to_string(), qr)];
            if owes {
                let plan_id = plan_id.clone();
                row.push(("✅ I Paid".to_string(), CallbackAction::Paid { plan_id }));
            }
            add_row(row);
        }
        if let Some(claim_id) = waiting_claim {
            let proof = CallbackAction::AttachProof {
                claim_id: claim_id.clone(),
            };
            let undo = CallbackAction::CancelClaim { claim_id };
            let mut row = vec![("↩️ Undo I Paid".to_string(), undo)];
            // In a group, everyone would see the screenshot.
            if is_private {
                row.insert(0, ("📸 Screenshot".to_string(), proof));
            }
            add_row(row);
        }

        let mut utility_row = Vec::new();
        if owes && rec.plan.status != PlanStatus::Archived {
            utility_row.push((
                "😴 Snooze 48h".to_string(),
                CallbackAction::Snooze {
                    plan_id: plan_id.clone(),
                },
            ));
        }
        utility_row.push((
            "⋯ More".to_string(),
            CallbackAction::Nav {
                target: format!("more_{plan_id}"),
            },
        ));
        add_row(utility_row);
    }
    rows
}

/// Renders the member `⋯ More` sub-screen (`Activity` and `Leave Plan`, away from payment buttons).
pub(crate) async fn send_member_more_view<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    edit_message_id: Option<i64>,
    answered: &mut bool,
) -> Result<(), BotError> {
    let plan_record = ctx.repo.get_plan(plan_id).await?;
    let Some(plan_record) = plan_record.filter(|rec| !is_other_group(cq, &rec.plan)) else {
        return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
    };
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let user_id = cq.from.id.to_string();
    if !may_see_plan(cq, &plan_record.plan, &members, 0) {
        let entries = ctx.repo.list_ledger_entries(plan_id).await?;
        let balances = compute_member_balances(&entries)?;
        let balance = balances.get(&user_id).copied().unwrap_or(0);
        if !may_see_plan(cq, &plan_record.plan, &members, balance) {
            return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
        }
    }

    let is_host = user_id == plan_record.plan.host_user_id;
    let is_member = members
        .iter()
        .any(|m| m.user_id == user_id && m.status != MemberStatus::Removed);
    let can_leave = !is_host && is_member && plan_record.plan.status != PlanStatus::Archived;
    let mut row0 = Vec::new();
    row0.extend(callback_button(
        "📜 Activity",
        &CallbackAction::History {
            plan_id: plan_id.to_owned(),
        },
    ));
    if can_leave {
        row0.extend(callback_button(
            "🚪 Leave Plan",
            &CallbackAction::LeavePlan {
                plan_id: plan_id.to_owned(),
            },
        ));
    }
    let mut rows = vec![row0];
    if let Some(back) = back_to_plan_button(plan_id) {
        rows.push(vec![back]);
    }
    let kb = InlineKeyboardMarkup::new(rows);
    let subtitle = if can_leave {
        "View history or leave this plan."
    } else {
        "View recent activity for this plan."
    };
    let text = format!(
        "<b>{} › More</b>\n<i>{subtitle}</i>",
        escape_html(&plan_record.plan.name)
    );

    let (tap_chat_id, tap_is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };
    if let Some(mid) = edit_message_id.filter(|_| tap_is_private) {
        edit_or_send(ctx, &tap_chat_id.to_string(), mid, text, Some(kb)).await?;
    } else {
        send_private_reply_for_callback(
            ctx,
            tap_chat_id,
            tap_is_private,
            Some(cq.from.id),
            Some(&cq.id),
            &text,
            None,
            Some(ReplyMarkup::InlineKeyboard(kb)),
            true,
        )
        .await?;
    }
    answer_callback(ctx, &cq.id, "", false, answered).await
}

fn bottom_row(chat_id: i64, is_private: bool, bot_username: &str) -> Vec<InlineKeyboardButton> {
    let nav = |label: &str, target: &str| {
        callback_button(
            label,
            &CallbackAction::Nav {
                target: target.to_string(),
            },
        )
    };
    let mut row: Vec<InlineKeyboardButton> = nav("➕ New Plan", "new").into_iter().collect();
    if is_private {
        row.extend(nav("❓ Help", "help"));
    } else {
        row.push(InlineKeyboardButton::url(
            "🔔 Get DMs",
            format!("https://t.me/{bot_username}?start=dm_{chat_id}"),
        ));
    }
    row
}
