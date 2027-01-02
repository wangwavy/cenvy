//! The /credit command: the host logs money a member paid.

use ledger_core::{LedgerEntry, LedgerEntryKind, PlanStatus, compute_member_balances};
use storage::{PlanRecord, SqlExecutor};

use crate::billing::refresh_cycle_summary_card;
use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{
    balance_summary, escape_html, format_sgd, format_user_mention_with_username, parse_sgd_to_cents,
};
use crate::keyboard::label_with_name;
use crate::member_forms::CLAIM_CLOSED;
use crate::members::{is_member_associated_with_plan, member_name};
use crate::replies::{send_html, send_private_reply};
use crate::router::upsert_sender;
use crate::setup_flow::callback_button;
use crate::telegram_api::{InlineKeyboardMarkup, ReplyMarkup, TelegramApi, TelegramMessage};

const IN_DM: &str = "Here, open the plan from /status, tap 👥 Members, pick who paid and tap 💵 Log Payment.\n\nIn a group, reply to a member with <code>/credit 15.00</code>.";
const NO_TARGET: &str = "Reply to a member's message with <code>/credit &lt;amt&gt;</code> (e.g. <code>/credit 15.00</code> or <code>/credit 15.00 Family Plan</code>).";
const BAD_AMOUNT: &str = "Invalid amount. Reply to a member with <code>/credit 15.00</code> or <code>/credit 15.00 Family Plan</code>.";

pub(crate) async fn handle_credit<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    args: &str,
) -> Result<(), BotError> {
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let is_private = msg.chat.chat_type == "private";
    let reply = async |text: &str, keyboard: Option<ReplyMarkup>| -> Result<(), BotError> {
        send_private_reply(
            ctx,
            msg.chat.id,
            is_private,
            Some(caller.id),
            text,
            Some(msg.message_id),
            keyboard,
            true,
        )
        .await?;
        Ok(())
    };

    if is_private {
        return reply(IN_DM, None).await;
    }
    let Some(target) = msg.replied_user() else {
        return reply(NO_TARGET, None).await;
    };
    let (amount, plan_name) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let plan_name = plan_name.trim().to_lowercase();
    let amount_cents = parse_sgd_to_cents(amount.trim()).and_then(|cents| cents.try_into().ok());
    let Some(amount_cents) = amount_cents else {
        return reply(BAD_AMOUNT, None).await;
    };

    let chat_id = msg.chat.id.to_string();
    let caller_id = caller.id.to_string();
    let mut plans = ctx.repo.list_plans_by_chat(&chat_id, false).await?;
    if plans.is_empty() {
        return reply("No plans yet. Run /newplan first.", None).await;
    }
    plans.retain(|p| plan_name.is_empty() || p.plan.name.to_lowercase() == plan_name);
    let Some(first) = plans.first() else {
        let name = escape_html(&plan_name);
        return reply(&format!("No plan named <b>{name}</b> in this chat."), None).await;
    };
    let first = escape_html(&first.plan.name);
    plans.retain(|p| p.plan.host_user_id == caller_id);
    if plans.is_empty() && plan_name.is_empty() {
        return reply("Only the plan host can log credits.", None).await;
    }
    if plans.is_empty() {
        let text = format!("Only the host can log credits for <b>{first}</b>.");
        return reply(&text, None).await;
    }

    if target.is_bot {
        return reply("You can't credit a bot.", None).await;
    }
    if target.id == caller.id {
        return reply("You can't credit yourself.", None).await;
    }

    // Only a plan this person is in, or still owes for, can be meant.
    let target_id = target.id.to_string();
    let mut candidates = Vec::new();
    for record in plans {
        if is_member_associated_with_plan(ctx, &record.plan.id, &target_id).await? {
            candidates.push(record);
        }
    }
    if candidates
        .iter()
        .any(|p| p.plan.status == PlanStatus::Active)
    {
        candidates.retain(|p| p.plan.status == PlanStatus::Active);
    }
    match &candidates[..] {
        [] => {
            let name = escape_html(&target.display_name());
            let text = format!(
                "<b>{name}</b> isn't in a plan you host here. Reply to them with /addmember first."
            );
            reply(&text, None).await
        }
        [plan] => {
            upsert_sender(ctx, target).await?;
            log_credit(ctx, msg, plan, &target_id, amount_cents).await
        }
        several => {
            let name = escape_html(&target.display_name());
            let text = format!(
                "<b>{name}</b> is in more than one of your plans. Tap the right one, then 💵 Log Payment."
            );
            let rows = several
                .iter()
                .take(crate::commands::MAX_PLAN_BUTTONS)
                .filter_map(|record| {
                    let open = CallbackAction::MemberAction {
                        plan_id: record.plan.id.clone(),
                        action: "v".to_owned(),
                        user_id: target_id.clone(),
                    };
                    callback_button(label_with_name("📂 ", &record.plan.name, ""), &open)
                })
                .map(|button| vec![button])
                .collect();
            let keyboard = ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(rows));
            reply(&text, Some(keyboard)).await
        }
    }
}

async fn log_credit<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    plan_record: &PlanRecord,
    target_id: &str,
    amount_cents: i64,
) -> Result<(), BotError> {
    let plan = &plan_record.plan;
    let entry = LedgerEntry {
        id: ctx.ids.next_id("led"),
        plan_id: plan.id.clone(),
        cycle_id: None,
        member_user_id: target_id.to_owned(),
        kind: LedgerEntryKind::CreditPrepay,
        amount_cents,
        note: Some("Host credit/prepayment".to_owned()),
        actor_user_id: plan.host_user_id.clone(),
        created_at: ctx.now_iso.to_owned(),
    };
    let closed_claim = ctx.repo.log_payment(&entry).await?;
    log_plan_activity(
        ctx,
        &plan.id,
        "credited",
        Some(&plan.host_user_id),
        Some(target_id),
        Some(amount_cents),
        None,
    )
    .await;
    let _ = refresh_cycle_summary_card(ctx, plan_record).await;

    let balances = compute_member_balances(&ctx.repo.list_ledger_entries(&plan.id).await?)?;
    let balance = balance_summary(balances.get(target_id).copied().unwrap_or(0));
    let username = msg.replied_user().and_then(|user| user.username.as_deref());
    let mention = format_user_mention_with_username(
        target_id,
        &member_name(ctx, &plan.id, target_id).await,
        username,
    );
    // In the group, so that the member sees it too.
    let text = format!(
        "💳 Logged <b>{}</b> from {mention} for <b>{}</b> ({balance}).{}",
        format_sgd(amount_cents),
        escape_html(&plan.name),
        if closed_claim { CLAIM_CLOSED } else { "" },
    );
    let chat_id = msg.chat.id.to_string();
    send_html(ctx, &chat_id, &text, Some(msg.message_id), None).await?;
    Ok(())
}
