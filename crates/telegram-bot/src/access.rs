//! Who may use a button, checked the same way everywhere.

use ledger_core::{MemberStatus, PaymentClaim, Plan, PlanMember};
use storage::{PlanRecord, SqlExecutor};

use crate::context::{BotContext, BotError, IdGenerator};
use crate::replies::answer_callback;
use crate::telegram_api::{TelegramApi, TelegramCallbackQuery, TelegramMessage};

/// Returns whether a button was tapped in a group other than the plan's own.
pub(crate) fn is_other_group(cq: &TelegramCallbackQuery, plan: &Plan) -> bool {
    cq.message
        .as_ref()
        .is_some_and(|m| m.chat.chat_type != "private" && m.chat.id.to_string() != plan.chat_id)
}

/// Returns whether someone has a part in a plan: its host, its members, and anyone who still has a
/// balance on it.
pub(crate) fn is_in_plan(
    user_id: &str,
    plan: &Plan,
    members: &[PlanMember],
    balance_cents: i64,
) -> bool {
    let mut members = members.iter();
    user_id == plan.host_user_id
        || balance_cents != 0
        || members.any(|m| m.user_id == user_id && m.status != MemberStatus::Removed)
}

/// Returns why the person who tapped can't pay for a plan, or `None` if they can.
pub(crate) fn why_not_a_payer(
    cq: &TelegramCallbackQuery,
    plan: &Plan,
    members: &[PlanMember],
    balance_cents: i64,
) -> Option<String> {
    if is_in_plan(&cq.from.id.to_string(), plan, members, balance_cents) {
        return None;
    }
    Some(if may_see_plan(cq, plan, members, balance_cents) {
        format!("You're not in {}. Tap Join Plan first.", plan.name)
    } else {
        "Plan not found.".to_owned()
    })
}

/// Returns whether the person who tapped may see the plan's history: everyone who has a part in it,
/// and everyone in its group except people who were removed.
pub(crate) fn may_see_plan(
    cq: &TelegramCallbackQuery,
    plan: &Plan,
    members: &[PlanMember],
    balance_cents: i64,
) -> bool {
    let user_id = cq.from.id.to_string();
    let was_removed = || members.iter().any(|m| m.user_id == user_id);
    let in_its_group = |m: &TelegramMessage| m.chat.id < 0 && m.chat.id.to_string() == plan.chat_id;
    is_in_plan(&user_id, plan, members, balance_cents)
        || (cq.message.as_ref().is_some_and(in_its_group) && !was_removed())
}

/// Loads a plan for a button that only its host may use. Otherwise answers the tap, with
/// `refusal` if the plan exists, and returns `None`.
pub(crate) async fn plan_for_host<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    refusal: &str,
    answered: &mut bool,
) -> Result<Option<PlanRecord>, BotError> {
    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await?;
        return Ok(None);
    };
    let plan = &plan_record.plan;
    if cq.from.id.to_string() != plan.host_user_id || is_other_group(cq, plan) {
        answer_callback(ctx, &cq.id, refusal, true, answered).await?;
        return Ok(None);
    }
    Ok(Some(plan_record))
}

pub(crate) const ONLY_HOST_REVIEWS: &str = "Only the plan host can confirm or reject payments.";

/// Loads a payment claim and its plan for a button that only the host may use.
pub(crate) async fn claim_for_host<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    claim_id: &str,
    answered: &mut bool,
) -> Result<Option<(PaymentClaim, PlanRecord)>, BotError> {
    let Some(claim) = ctx.repo.get_claim(claim_id).await? else {
        answer_callback(ctx, &cq.id, "Payment claim not found.", true, answered).await?;
        return Ok(None);
    };
    let plan = plan_for_host(cq, ctx, &claim.plan_id, ONLY_HOST_REVIEWS, answered).await?;
    Ok(plan.map(|plan_record| (claim, plan_record)))
}
