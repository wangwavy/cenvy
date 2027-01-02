//! Bringing a plan from a private chat to a group, to another group, or back.
//!
//! In a group everyone sees who owes what, so the host is asked first, and the group gets to see
//! nothing until its card is posted.

use std::collections::BTreeSet;

use futures_util::future::join_all;
use ledger_core::{MemberStatus, PlanStatus, compute_member_balances};
use storage::{PlanRecord, SqlExecutor};

use crate::access::plan_for_host;
use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{escape_html, member_labels};
use crate::members::member_name;
use crate::new_plan::post_plan_card;
use crate::outgoing::{CALLS_AT_ONCE, has_dms, send_dm, send_to_plan_chat, tell_host};
use crate::replies::{answer_callback, edit_or_send_private, send_private_reply};
use crate::setup_flow::{callback_button, reply_to_sender};
use crate::telegram_api::{
    InlineKeyboardMarkup, ReplyMarkup, TelegramApi, TelegramCallbackQuery, TelegramChat,
    TelegramMessage,
};

/// Handles the group a host chose with [`crate::new_plan::move_button`]. Asks first if people are
/// in the plan already.
pub(crate) async fn handle_move_to_group<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    plan_id: &str,
) -> Result<(), BotError> {
    let Some(from) = &msg.from else {
        return Ok(());
    };
    let record = ctx.repo.get_plan(plan_id).await?;
    let hosted = record.filter(|r| r.plan.host_user_id == from.id.to_string());
    let Some(record) = hosted else {
        let text = "Only the plan's host can bring it to a group.";
        return reply_to_sender(ctx, msg, from.id, text).await;
    };
    if record.plan.status == PlanStatus::Archived {
        return reply_to_sender(ctx, msg, from.id, "This plan is archived.").await;
    }
    if record.plan.chat_id == msg.chat.id.to_string() {
        post_plan_card(ctx, &record, "👥", "").await?;
        return Ok(());
    }
    if members_of(ctx, &record).await?.is_empty() {
        return match move_to_group(ctx, &msg.chat, &record).await? {
            Ok(moved) => tell_of_move(ctx, &record, &moved).await,
            Err(text) => reply_to_sender(ctx, msg, from.id, text).await,
        };
    }

    let text = format!(
        "👥 <b>Use {} in this group?</b>\nEveryone here will see who is in it and what they owe.\n\nIf you'd rather not, do nothing. The plan stays as it is.",
        escape_html(&record.plan.name)
    );
    let yes = CallbackAction::MoveHere {
        plan_id: plan_id.to_owned(),
    };
    let row = callback_button("✅ Yes, Use It Here", &yes)
        .into_iter()
        .collect();
    // The button only works in the group it is for, so this can't go to a private chat.
    send_private_reply(
        ctx,
        msg.chat.id,
        false,
        Some(from.id),
        &text,
        Some(msg.message_id),
        Some(ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(
            vec![row],
        ))),
        false,
    )
    .await?;
    Ok(())
}

/// Handles the host's yes to the question above.
pub(crate) async fn handle_move_here_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let chat = cq.message.as_ref().map(|msg| &msg.chat);
    let Some(chat) = chat.filter(|chat| chat.id < 0) else {
        let text = "Tap this in the group you want to use.";
        return answer_callback(ctx, &cq.id, text, true, answered).await;
    };
    let record = ctx.repo.get_plan(plan_id).await?;
    let hosted = record.filter(|r| r.plan.host_user_id == cq.from.id.to_string());
    let Some(record) = hosted else {
        let text = "Only the plan's host can bring it to a group.";
        return answer_callback(ctx, &cq.id, text, true, answered).await;
    };
    if record.plan.status == PlanStatus::Archived {
        return answer_callback(ctx, &cq.id, "This plan is archived.", true, answered).await;
    }
    if record.plan.chat_id == chat.id.to_string() {
        return answer_callback(ctx, &cq.id, "It's here already.", false, answered).await;
    }
    match move_to_group(ctx, chat, &record).await? {
        Ok(moved) => {
            answer_callback(ctx, &cq.id, "Done.", false, answered).await?;
            tell_of_move(ctx, &record, &moved).await
        }
        Err(text) => answer_callback(ctx, &cq.id, text, true, answered).await,
    }
}

/// Lists everyone a plan is about but its host: its members, and people who left and still have a
/// balance on it.
async fn members_of<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
) -> Result<BTreeSet<String>, BotError> {
    let plan = &record.plan;
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    let balances = compute_member_balances(&ctx.repo.list_ledger_entries(&plan.id).await?)?;
    let members = members
        .into_iter()
        .filter(|member| member.status != MemberStatus::Removed)
        .map(|member| member.user_id);
    let with_balance = balances
        .into_iter()
        .filter(|&(_, cents)| cents != 0)
        .map(|(user_id, _)| user_id);
    let mut people: BTreeSet<String> = members.chain(with_balance).collect();
    people.remove(&plan.host_user_id);
    Ok(people)
}

/// Posts a plan's card in a group, and moves the plan there if that worked. Returns the moved
/// plan, or what to tell the host if it didn't.
async fn move_to_group<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat: &TelegramChat,
    old: &PlanRecord,
) -> Result<Result<PlanRecord, &'static str>, BotError> {
    let title = chat.title.as_deref().map(str::trim);
    let title = title.filter(|title| !title.is_empty());
    let mut moved = old.clone();
    moved.plan.chat_id = chat.id.to_string();
    moved.chat_title = title.map(str::to_owned);
    moved.topic_id = ctx.topic.map(|topic| topic.id);

    let card = match post_plan_card(ctx, &moved, "👥", "").await {
        Ok(card) => card,
        Err(BotError::Telegram(_)) => {
            let text = format!(
                "⚠️ I can't write in {}, so <b>{}</b> stays where it was. Let me send messages there, then try again.",
                title.map_or_else(
                    || "that group".to_owned(),
                    |title| format!("<b>{}</b>", escape_html(title))
                ),
                escape_html(&old.plan.name),
            );
            tell_host(ctx, old, text).await;
            return Ok(Err("I can't write here, so the plan stays where it was."));
        }
        Err(err) => return Err(err),
    };
    let (plan_id, new_chat) = (&moved.plan.id, &moved.plan.chat_id);
    let is_moved = ctx
        .repo
        .move_plan(plan_id, &old.plan.chat_id, new_chat, title, ctx.now_iso)
        .await?;
    if !is_moved {
        let _ = ctx.api.delete_message(new_chat, card.message_id).await;
        return Ok(Err("The plan changed just now. Please try again."));
    }
    if moved.topic_id.is_some() {
        ctx.repo.set_plan_topic(plan_id, moved.topic_id).await?;
    }
    let host = &moved.plan.host_user_id;
    let detail = title.map(str::to_owned);
    log_plan_activity(ctx, plan_id, "moved", Some(host), None, None, detail).await;
    Ok(Ok(moved))
}

/// Tells a plan's old group, and everyone in the plan, that it is used in another group now.
async fn tell_of_move<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    old: &PlanRecord,
    moved: &PlanRecord,
) -> Result<(), BotError> {
    let plan = &moved.plan;
    let name = escape_html(&plan.name);
    if old.plan.chat_id.starts_with('-') {
        let text = format!("👥 <b>{name}</b> moved to another group.");
        let _ = send_to_plan_chat(ctx, old, text, None).await;
    }
    let text = format!(
        "👥 {} now uses <b>{name}</b> in {}. People there see who owes what. You still get your bills here.",
        escape_html(&member_name(ctx, &plan.id, &plan.host_user_id).await),
        moved.chat_title.as_deref().map_or_else(
            || "a group".to_owned(),
            |title| format!("<b>{}</b>", escape_html(title))
        ),
    );
    let member_ids = members_of(ctx, moved).await?;
    let id_refs: Vec<&str> = member_ids.iter().map(String::as_str).collect();
    let users = ctx.repo.get_users_by_ids(&id_refs).await?;
    let dm_ids: Vec<&str> = member_ids
        .iter()
        .filter(|uid| users.get(*uid).is_some_and(|u| u.dm_enabled))
        .map(String::as_str)
        .collect();
    for chunk in dm_ids.chunks(CALLS_AT_ONCE) {
        join_all(
            chunk
                .iter()
                .map(|uid| send_dm(ctx, uid, text.clone(), None)),
        )
        .await;
    }
    Ok(())
}

/// Handles the Manage button that takes a plan out of its group: asks first, and with `confirmed`
/// does it.
pub(crate) async fn handle_leave_group_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    confirmed: bool,
    answered: &mut bool,
) -> Result<(), BotError> {
    let refusal = "Only the plan host can edit this plan.";
    let Some(record) = plan_for_host(cq, ctx, plan_id, refusal, answered).await? else {
        return Ok(());
    };
    let (plan, Some(msg)) = (&record.plan, &cq.message) else {
        return answer_callback(ctx, &cq.id, "Message no longer available.", true, answered).await;
    };
    let host = &plan.host_user_id;
    if !plan.chat_id.starts_with('-') {
        return answer_callback(ctx, &cq.id, "It's in DMs already.", false, answered).await;
    }
    if !has_dms(ctx, host).await {
        let text = "Open a private chat with me and tap Start first.";
        return answer_callback(ctx, &cq.id, text, true, answered).await;
    }

    let name = escape_html(&plan.name);
    let is_private = msg.chat.chat_type == "private";
    let edit = |label: &str, field: &str| {
        let action = CallbackAction::Edit {
            plan_id: plan_id.to_owned(),
            field: field.to_owned(),
        };
        callback_button(label, &action)
    };
    let (text, row) = if confirmed {
        let is_moved = ctx
            .repo
            .move_plan(plan_id, &plan.chat_id, host, None, ctx.now_iso)
            .await?;
        if !is_moved {
            let text = "The plan changed just now. Please try again.";
            return answer_callback(ctx, &cq.id, text, true, answered).await;
        }
        log_plan_activity(ctx, plan_id, "moved", Some(host), None, None, None).await;
        let text = format!("💬 <b>{name}</b> goes on in DMs, and no longer here.");
        let _ = send_to_plan_chat(ctx, &record, text, None).await;
        let text = format!("💬 <b>{name}</b> is in DMs only now.");
        // Its buttons no longer work in the group.
        let back = edit("⬅️ Back", "menu").filter(|_| is_private);
        (text, vec![back])
    } else {
        let member_ids = members_of(ctx, &record).await?;
        let id_refs: Vec<&str> = member_ids.iter().map(String::as_str).collect();
        let users = ctx.repo.get_users_by_ids(&id_refs).await?;
        let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;
        let labels = member_labels(&id_refs, &nicknames, &users);
        let unreachable: Vec<String> = member_ids
            .iter()
            .filter(|uid| !users.get(*uid).is_some_and(|u| u.dm_enabled))
            .map(|uid| {
                escape_html(
                    labels
                        .get(uid.as_str())
                        .map_or(uid.as_str(), String::as_str),
                )
            })
            .collect();
        const MAX_SHOWN_UNREACHABLE: usize = 20;
        let warning = if unreachable.is_empty() {
            String::new()
        } else {
            let shown = &unreachable[..unreachable.len().min(MAX_SHOWN_UNREACHABLE)];
            let extra = unreachable.len().saturating_sub(MAX_SHOWN_UNREACHABLE);
            let suffix = if extra > 0 {
                format!(", and {extra} more")
            } else {
                String::new()
            };
            format!(
                "\n\n⚠️ No DMs yet, so no bills until they open your invite: {}{suffix}",
                shown.join(", ")
            )
        };
        let text = format!(
            "💬 <b>Use {name} in DMs only?</b>\nThe group won't see its bills or balances any more.{warning}"
        );
        let yes = edit("✅ Yes, DMs Only", "dmsok");
        (text, vec![yes, edit("⬅️ Back", "menu")])
    };
    let keyboard = InlineKeyboardMarkup::new(vec![row.into_iter().flatten().collect()]);
    edit_or_send_private(
        ctx,
        msg.chat.id,
        is_private,
        cq.from.id,
        Some(&cq.id),
        msg.message_id,
        text,
        Some(keyboard),
    )
    .await?;
    answer_callback(ctx, &cq.id, "", false, answered).await
}
