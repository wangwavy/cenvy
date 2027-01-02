//! What happens when people or the bot itself join, leave or block.

use std::collections::BTreeMap;

use ledger_core::{MemberStatus, PlanStatus, compute_member_balances};
use storage::{PlanRecord, SqlExecutor};

use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::escape_html;
use crate::members::member_name;
use crate::outgoing::{has_dms, send_dm, send_to_chat};
use crate::setup_flow::callback_button;
use crate::telegram_api::{
    ChatMemberUpdated, InlineKeyboardMarkup, TelegramApi, TelegramChat, TelegramMessage,
    TelegramUser,
};

/// A host hears at most this often that the bot can't post in their group.
const CLOSED_GROUP_NOTICE_SECS: i64 = 7 * 24 * 60 * 60;

fn closed_group_key(chat_id: &str) -> String {
    format!("group_closed:{chat_id}")
}

/// Handles the bot being added, removed, blocked or unblocked.
pub(crate) async fn handle_my_chat_member<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    change: &ChatMemberUpdated,
) -> Result<(), BotError> {
    let Some(is_in) = change.new_chat_member.is_in_chat() else {
        return Ok(());
    };
    let chat_id = change.chat.id.to_string();
    match change.chat.chat_type.as_str() {
        "private" => {
            // Someone who never pressed Start gets no messages just because they unblocked the bot,
            // but blocking the bot always turns DMs off.
            let agreed = ctx
                .repo
                .get_user(&chat_id)
                .await?
                .is_some_and(|user| user.privacy_accepted_at.is_some());
            if !is_in || agreed {
                ctx.repo
                    .set_user_dm_enabled(&chat_id, is_in, ctx.now_iso)
                    .await?;
            }
        }
        "group" | "supergroup" if is_in => {
            ctx.repo
                .set_group_closed(&chat_id, false, ctx.now_iso)
                .await?;
            ctx.repo
                .release_idempotency_key(&closed_group_key(&chat_id))
                .await?;
        }
        "group" | "supergroup" => tell_hosts_group_is_closed(ctx, &chat_id).await?,
        _ => {}
    }
    Ok(())
}

/// Tells the hosts of a group's plans, once, that the bot can't post there any more.
pub(crate) async fn tell_hosts_group_is_closed<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
) -> Result<(), BotError> {
    let mut plans = ctx.repo.list_plans_by_chat(chat_id, false).await?;
    plans.retain(|p| p.plan.status != PlanStatus::Archived);
    if plans.is_empty() {
        return Ok(());
    }
    ctx.repo
        .set_group_closed(chat_id, true, ctx.now_iso)
        .await?;
    let is_new = ctx
        .repo
        .claim_idempotency_key(
            &closed_group_key(chat_id),
            &ctx.iso_plus_secs(CLOSED_GROUP_NOTICE_SECS),
            ctx.now_iso,
        )
        .await?;
    if !is_new {
        return Ok(());
    }
    for (host, plans) in by_host(&plans) {
        let text = format!(
            "⚠️ I can't post in {} any more, so bills for {} only go out by DM.\n\
             Add me back there, or check that I'm allowed to send messages.",
            group_name(&plans),
            plan_names(&plans),
        );
        if has_dms(ctx, host).await {
            let _ = send_dm(ctx, host, text, None).await;
        }
    }
    Ok(())
}

/// Handles the notice that people joined a group. Returns whether the message was one.
pub(crate) async fn handle_people_joined<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<bool, BotError> {
    if msg.new_chat_members.is_empty() {
        return Ok(false);
    }
    let chat_id = msg.chat.id.to_string();
    for person in &msg.new_chat_members {
        if is_this_bot(ctx, person) {
            ctx.repo
                .set_group_closed(&chat_id, false, ctx.now_iso)
                .await?;
            greet_group(ctx, &msg.chat).await?;
        } else {
            ctx.repo
                .save_group_presence(&chat_id, &person.id.to_string(), Some(true), ctx.now_iso)
                .await?;
        }
    }
    Ok(true)
}

fn is_this_bot<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    person: &TelegramUser,
) -> bool {
    let username = person.username.as_deref().unwrap_or_default();
    person.is_bot && username.eq_ignore_ascii_case(ctx.bot_username)
}

async fn greet_group<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat: &TelegramChat,
) -> Result<(), BotError> {
    let chat_id = chat.id.to_string();
    let has_plans = !ctx
        .repo
        .list_plans_by_chat(&chat_id, false)
        .await?
        .is_empty();
    let nav = |label: &str, target: &str| {
        let action = CallbackAction::Nav {
            target: target.to_owned(),
        };
        callback_button(label, &action)
    };
    let (text, button) = if has_plans {
        (
            "👋 I'm back, and your plans are still here.",
            nav("📊 Balances", "status"),
        )
    } else {
        (
            "👋 I split shared bills, like a family plan, and friends pay by PayNow.\nWhoever pays the bill starts a plan, then everyone joins with one tap.",
            nav("➕ New Plan", "new"),
        )
    };
    let keyboard = InlineKeyboardMarkup::new(vec![button.into_iter().collect()]);
    // Not being allowed to write here is for the group to change.
    let _ = send_to_chat(ctx, &chat_id, text.to_owned(), Some(keyboard)).await;
    Ok(())
}

/// Handles the notice that someone left a group: saves it, and tells the host of a plan they are
/// still in. Returns whether the message was one.
pub(crate) async fn handle_person_left<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<bool, BotError> {
    let Some(person) = &msg.left_chat_member else {
        return Ok(false);
    };
    if person.is_bot {
        return Ok(true);
    }
    let chat_id = msg.chat.id.to_string();
    let user_id = person.id.to_string();
    ctx.repo
        .save_group_presence(&chat_id, &user_id, Some(false), ctx.now_iso)
        .await?;

    let mut plans = Vec::new();
    for record in ctx.repo.list_plans_by_chat(&chat_id, false).await? {
        let is_host = record.plan.host_user_id == user_id;
        if is_host {
            continue;
        }
        if record.plan.status == PlanStatus::Archived {
            let entries = ctx.repo.list_ledger_entries(&record.plan.id).await?;
            let bal = compute_member_balances(&entries)?
                .get(&user_id)
                .copied()
                .unwrap_or(0);
            if bal <= 0 {
                continue;
            }
        } else if !is_still_involved(ctx, &record.plan.id, &user_id).await? {
            continue;
        }
        plans.push(record);
    }
    let gets_dms = has_dms(ctx, &user_id).await;
    for (host, plans) in by_host(&plans) {
        if !has_dms(ctx, host).await {
            continue;
        }
        let first = &plans[0].plan;
        let name = escape_html(&member_name(ctx, &first.id, &user_id).await);
        let outcome = if gets_dms {
            "They still get their bills by DM."
        } else {
            "They have no DMs, so they get no bills now. Send them your invite, or remove them."
        };
        let text = format!(
            "🚪 <b>{name}</b> left {}, but not {}. {outcome}",
            group_name(&plans),
            plan_names(&plans),
        );
        let open = CallbackAction::MemberAction {
            plan_id: first.id.clone(),
            action: "v".to_owned(),
            user_id: user_id.clone(),
        };
        let row = callback_button("👤 Open Member", &open)
            .into_iter()
            .collect();
        let keyboard = Some(InlineKeyboardMarkup::new(vec![row]));
        let _ = send_dm(ctx, host, text, keyboard).await;
    }
    Ok(true)
}

/// Returns whether someone is in a plan or still has a balance on it.
pub(crate) async fn is_still_involved<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    user_id: &str,
) -> Result<bool, BotError> {
    let members = ctx.repo.list_plan_members(plan_id).await?;
    if members
        .iter()
        .any(|m| m.user_id == user_id && m.status != MemberStatus::Removed)
    {
        return Ok(true);
    }
    let balances = compute_member_balances(&ctx.repo.list_ledger_entries(plan_id).await?)?;
    Ok(balances.get(user_id).is_some_and(|&cents| cents != 0))
}

fn by_host(plans: &[PlanRecord]) -> BTreeMap<&str, Vec<&PlanRecord>> {
    let mut by_host: BTreeMap<&str, Vec<&PlanRecord>> = BTreeMap::new();
    for record in plans {
        by_host
            .entry(record.plan.host_user_id.as_str())
            .or_default()
            .push(record);
    }
    by_host
}

fn plan_names(plans: &[&PlanRecord]) -> String {
    const MAX_SHOWN: usize = 10;
    let shown: Vec<String> = plans
        .iter()
        .take(MAX_SHOWN)
        .map(|record| format!("<b>{}</b>", escape_html(&record.plan.name)))
        .collect();
    let extra = plans.len().saturating_sub(MAX_SHOWN);
    if extra > 0 {
        format!("{}, and {extra} more", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

/// Names the group the plans are in, as the host knows it.
fn group_name(plans: &[&PlanRecord]) -> String {
    plans
        .iter()
        .find_map(|record| record.chat_title.as_deref())
        .map_or_else(
            || "the group".to_owned(),
            |title| format!("<b>{}</b>", escape_html(title)),
        )
}
