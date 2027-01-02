//! The /export and /forget commands.

use ledger_core::{PlanStatus, compute_member_balances};
use storage::{ForgetResult, SqlExecutor};

use crate::billing::refresh_cycle_summary_card;
use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{balance_summary, clip_lines, escape_html};
use crate::group_events::is_still_involved;
use crate::members::member_name;
use crate::outgoing::{has_dms, note_if_blocked, tell_host};
use crate::replies::{send_html, send_private_reply};
use crate::setup_flow::callback_button;
use crate::telegram_api::{
    EphemeralMessageParameters, InlineKeyboardMarkup, ReplyMarkup, SendDocumentRequest,
    TelegramApi, TelegramMessage,
};

pub(crate) async fn handle_export<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let chat_id = msg.chat.id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = msg.from.as_ref().map(|u| u.id);

    if is_private
        && ctx
            .repo
            .list_plans_by_chat(&chat_id, true)
            .await?
            .is_empty()
    {
        let text = "You don't host any plans here. For a group's plans, run /export in that group.";
        send_html(ctx, &chat_id, text, Some(msg.message_id), None).await?;
        return Ok(());
    }

    let mut export = ctx.repo.export_chat_ledger(&chat_id).await?;
    if let Some(caller_id) = caller_id.filter(|_| !is_private) {
        let closed = ctx
            .repo
            .list_plans_closed_to(&caller_id.to_string())
            .await?;
        export.rows.retain(|row| !closed.contains(&row.plan_id));
    }
    let file = SendDocumentRequest {
        chat_id,
        bytes: export.to_csv().into_bytes(),
        filename: "cenvy-ledger.csv".to_owned(),
        mime_type: "text/csv".to_owned(),
        caption: Some(format!(
            "📄 Ledger CSV ({} entries · PayNow masked).",
            export.rows.len()
        )),
        parse_mode: Some("HTML"),
        ..SendDocumentRequest::default()
    };

    if let Some(caller_id) = caller_id.filter(|_| !is_private) {
        let for_them_alone = SendDocumentRequest {
            ephemeral: Some(EphemeralMessageParameters {
                receiver_user_id: Some(caller_id),
                ..EphemeralMessageParameters::default()
            }),
            ..file.clone()
        };
        if ctx.send_document(for_them_alone).await.is_ok() {
            return Ok(());
        }
        let caller_id = caller_id.to_string();
        if has_dms(ctx, &caller_id).await {
            let dm = SendDocumentRequest {
                chat_id: caller_id.clone(),
                ..file.clone()
            };
            let sent = ctx.send_document(dm).await;
            note_if_blocked(ctx, &caller_id, sent.as_ref().err()).await;
            if sent.is_ok() {
                return Ok(());
            }
        }
    }
    ctx.send_document(file).await?;
    Ok(())
}

/// Asks before erasing anything, because /forget is a link people can tap by accident.
pub(crate) async fn handle_forget<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let user_id = caller.id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let raw_plans = ctx.repo.list_plans_for_user(&user_id).await?;
    let hosted: Vec<String> = raw_plans
        .iter()
        .filter(|rec| rec.plan.host_user_id == user_id && rec.plan.status != PlanStatus::Archived)
        .filter(|rec| is_private || rec.plan.chat_id == msg.chat.id.to_string())
        .map(|rec| format!("• <b>{}</b>", escape_html(&rec.plan.name)))
        .collect();
    let hosts_any = raw_plans
        .iter()
        .any(|rec| rec.plan.host_user_id == user_id && rec.plan.status != PlanStatus::Archived);
    if hosts_any {
        // Erasing would be refused, so there is no point in asking.
        let list = if hosted.is_empty() {
            "• a plan in another chat".to_owned()
        } else {
            clip_lines(&hosted.join("\n"))
        };
        let text = format!(
            "Your friends still get bills from you. Archive these plans first, then send /forget again:\n{list}"
        );
        let manage = CallbackAction::Nav {
            target: "edit".to_owned(),
        };
        let row = callback_button("⚙️ Manage", &manage).into_iter().collect();
        let keyboard = ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(vec![row]));
        send_private_reply(
            ctx,
            msg.chat.id,
            is_private,
            Some(caller.id),
            &text,
            Some(msg.message_id),
            Some(keyboard),
            true,
        )
        .await?;
        return Ok(());
    }
    let mut plans = Vec::new();
    let mut balances_by_plan = std::collections::BTreeMap::new();
    for rec in raw_plans {
        let is_host = rec.plan.host_user_id == user_id;
        let members = ctx.repo.list_plan_members(&rec.plan.id).await?;
        let entries = ctx.repo.list_ledger_entries(&rec.plan.id).await?;
        let owed = compute_member_balances(&entries)?
            .get(&user_id)
            .copied()
            .unwrap_or(0);
        let active_member = members
            .iter()
            .any(|m| m.user_id == user_id && m.status != ledger_core::MemberStatus::Removed);
        if is_host || active_member || owed != 0 {
            balances_by_plan.insert(rec.plan.id.clone(), owed);
            plans.push(rec);
        }
    }
    let all_plans = plans.len();
    if !is_private {
        // The whole group may end up reading this.
        plans.retain(|rec| rec.plan.chat_id == msg.chat.id.to_string());
    }
    let has_others = plans.len() < all_plans;
    let mut lines = Vec::new();
    for rec in &plans {
        let name = escape_html(&rec.plan.name);
        let owed = balances_by_plan.get(&rec.plan.id).copied().unwrap_or(0);
        if rec.plan.host_user_id != user_id && owed > 0 {
            lines.push(format!(
                "• <b>{name}</b>: you {}",
                balance_summary(owed).replacen("owes", "owe", 1)
            ));
        } else {
            lines.push(format!("• <b>{name}</b>"));
        }
    }
    if has_others {
        lines.push("• your plans in other chats".to_owned());
    }
    let plan_list = if lines.is_empty() {
        String::new()
    } else {
        format!(
            "\n\nYou will leave these plans. Anything you owe stays owed:\n{}",
            clip_lines(&lines.join("\n"))
        )
    };
    let text = format!(
        "🧹 <b>Erase your data?</b>\nThis removes your name, turns DMs off and deletes saved PayNow details. It can't be undone.{plan_list}"
    );
    let nav = |label: &str, target: String| callback_button(label, &CallbackAction::Nav { target });
    let erase_target = format!("forget_{}", caller.id);
    let row = [
        nav("🧹 Yes, Erase", erase_target),
        nav("⬅️ Keep It", "status".to_owned()),
    ];
    let keyboard = InlineKeyboardMarkup::new(vec![row.into_iter().flatten().collect()]);
    send_private_reply(
        ctx,
        msg.chat.id,
        is_private,
        Some(caller.id),
        &text,
        Some(msg.message_id),
        Some(ReplyMarkup::InlineKeyboard(keyboard)),
        true,
    )
    .await?;
    Ok(())
}

/// Deferred host notifications and group card refreshes to run after answering the user's tap.
pub(crate) struct EraseFollowUp {
    host_notices: Vec<(storage::PlanRecord, String)>,
    card_refresh_plans: Vec<storage::PlanRecord>,
}

impl EraseFollowUp {
    /// Sends host notices and refreshes live/archived group billing cards in bounded parallel
    /// batches (best-effort; never fails the already-committed erasure).
    pub(crate) async fn run<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        self,
        ctx: &BotContext<'_, E, A, I>,
    ) {
        use crate::outgoing::CALLS_AT_ONCE;
        use futures_util::future::join_all;

        for chunk in self.host_notices.chunks(CALLS_AT_ONCE) {
            join_all(
                chunk
                    .iter()
                    .map(|(rec, text)| tell_host(ctx, rec, text.clone())),
            )
            .await;
        }
        for chunk in self.card_refresh_plans.chunks(CALLS_AT_ONCE) {
            join_all(chunk.iter().map(|rec| refresh_cycle_summary_card(ctx, rec))).await;
        }
    }
}

/// Erases the person who tapped in the database and returns the confirmation text plus best-effort
/// host notices and group billing card refreshes to execute after replying to the user.
pub(crate) async fn erase_user<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    user_id: i64,
    is_private: bool,
) -> Result<(String, Option<EraseFollowUp>), BotError> {
    let user_id = user_id.to_string();
    let already_erased = ctx
        .repo
        .get_user(&user_id)
        .await?
        .is_some_and(|u| crate::formatting::is_erased(&u.display_name));
    let plans = ctx.repo.list_plans_for_user(&user_id).await?;
    // Capture names before erasure; hosts of plans they already left with 0 owed have heard.
    let mut host_notices = Vec::new();
    for rec in &plans {
        if rec.plan.host_user_id == user_id || already_erased {
            continue;
        }
        if is_still_involved(ctx, &rec.plan.id, &user_id).await? {
            let name = member_name(ctx, &rec.plan.id, &user_id).await;
            let text = format!(
                "🚪 <b>{}</b> erased their data and left <b>{}</b>.",
                escape_html(&name),
                escape_html(&rec.plan.name)
            );
            host_notices.push((rec.clone(), text));
        }
    }
    if let ForgetResult::BlockedByActivePlans { plan_names } =
        ctx.repo.forget_user(&user_id, ctx.now_iso).await?
    {
        if !is_private {
            return Ok((
                "⚠️ You still host a plan. Archive it first with /editplan.".to_owned(),
                None,
            ));
        }
        let list: Vec<String> = plan_names
            .iter()
            .map(|name| format!("• <b>{}</b>", escape_html(name)))
            .collect();
        return Ok((
            format!(
                "⚠️ Archive your hosted plans via /editplan first:\n{}",
                clip_lines(&list.join("\n")).trim_end()
            ),
            None,
        ));
    }
    // Reload every group plan (active, paused, archived, credit-balance) that has a posted card
    // so both erased names and redacted host proxy masks are scrubbed on Telegram.
    let card_refresh_plans = ctx.repo.list_group_plans_for_card_refresh(&user_id).await?;
    Ok((
        "🧹 Done — your profile is erased, DMs off, and saved PayNow details removed.".to_owned(),
        Some(EraseFollowUp {
            host_notices,
            card_refresh_plans,
        }),
    ))
}
