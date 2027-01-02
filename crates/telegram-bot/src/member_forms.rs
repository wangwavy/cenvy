//! Typed answers about one member: money they paid, an extra charge, or a nickname.

use ledger_core::{LedgerEntry, LedgerEntryKind, PlanStatus, compute_member_balances};
use serde::{Deserialize, Serialize};
use storage::{PlanRecord, SetupSessionRecord, SqlExecutor};

use crate::billing::{refresh_cycle_summary_card, tell_member_of_entry};
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{
    balance_summary, escape_html, format_sgd, format_user_mention_with_username, parse_sgd_to_cents,
};
use crate::members::{is_member_associated_with_plan, member_name, member_result_keyboard};
use crate::prompts::{clean_name, looks_like_paynow};
use crate::replies::{message_id_opt, send_force_reply_prompt, send_private_reply};
use crate::setup_flow::SETUP_SESSION_TTL_SECS;
use crate::telegram_api::{ReplyMarkup, TelegramApi, TelegramMessage, TelegramUser};

pub(crate) const FLOW_MEMBER_CREDIT: &str = "member_credit";
pub(crate) const FLOW_MEMBER_CHARGE: &str = "member_charge";
pub(crate) const FLOW_MEMBER_NICKNAME: &str = "member_nickname";
pub(crate) const MAX_NICKNAME_CHARS: usize = 40;

/// Added when a payment logged by hand also settled the member's own I Paid.
pub(crate) const CLAIM_CLOSED: &str = " That also settles the payment they told you about.";

/// The question a host is answering about one member.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MemberFormSession {
    pub plan_id: String,
    pub target_user_id: String,
    #[serde(default)]
    pub prompt_message_id: Option<i64>,
}

/// Everything a form needs to answer the host.
struct Form<'a> {
    msg: &'a TelegramMessage,
    host_id: i64,
    session_key: &'a str,
    flow: &'a str,
}

impl Form<'_> {
    async fn reply<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &self,
        ctx: &BotContext<'_, E, A, I>,
        text: &str,
        keyboard: Option<ReplyMarkup>,
    ) -> Result<(), BotError> {
        send_private_reply(
            ctx,
            self.msg.chat.id,
            self.msg.chat.chat_type == "private",
            Some(self.host_id),
            text,
            Some(self.msg.message_id),
            keyboard,
            true,
        )
        .await?;
        Ok(())
    }

    /// Asks the same question again after an answer that cannot be used.
    async fn ask_again<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &self,
        ctx: &BotContext<'_, E, A, I>,
        session: &MemberFormSession,
        text: &str,
    ) -> Result<(), BotError> {
        let reply_to = Some(self.msg.message_id);
        let sent = send_force_reply_prompt(ctx, self.msg.chat.id, text, reply_to).await?;
        let session = MemberFormSession {
            prompt_message_id: message_id_opt(&sent),
            ..session.clone()
        };
        save_member_form(ctx, self.session_key, self.flow, &session).await
    }
}

/// Saves the question a host was just asked about a member.
pub(crate) async fn save_member_form<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    flow: &str,
    session: &MemberFormSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(session)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, flow, &state_json, &expires_at)
        .await?;
    Ok(())
}

/// Handles the host's answer to a question about one member.
pub(crate) async fn handle_member_form<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    record: &SetupSessionRecord,
    text: &str,
) -> Result<bool, BotError> {
    let Ok(session) = serde_json::from_str::<MemberFormSession>(&record.state_json) else {
        let _ = ctx.repo.delete_setup_session(&record.key).await;
        return Ok(false);
    };
    let form = Form {
        msg,
        host_id: from.id,
        session_key: &record.key,
        flow: &record.flow,
    };
    let plan_record = ctx.repo.get_plan(&session.plan_id).await?;
    let refusal = match &plan_record {
        None => Some("Plan not found."),
        Some(plan_record) => why_not_editable(ctx, &form, plan_record, &session).await?,
    };
    if let Some(refusal) = refusal {
        ctx.repo.delete_setup_session(&record.key).await?;
        form.reply(ctx, refusal, None).await?;
        return Ok(true);
    }
    let Some(plan_record) = plan_record else {
        return Ok(true);
    };
    if record.flow == FLOW_MEMBER_NICKNAME {
        save_nickname(ctx, &form, &plan_record, &session, text).await?;
    } else {
        save_amount(ctx, &form, &plan_record, &session, text).await?;
    }
    Ok(true)
}

async fn why_not_editable<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    form: &Form<'_>,
    plan_record: &PlanRecord,
    session: &MemberFormSession,
) -> Result<Option<&'static str>, BotError> {
    let plan = &plan_record.plan;
    let in_private = form.msg.chat.chat_type == "private";
    let in_plan_chat = in_private || plan.chat_id == form.msg.chat.id.to_string();
    if plan.host_user_id != form.host_id.to_string() || !in_plan_chat {
        return Ok(Some(match form.flow {
            FLOW_MEMBER_CREDIT => "Only the plan host can log credits.",
            FLOW_MEMBER_CHARGE => "Only the plan host can charge members.",
            _ => "Only the plan host can manage members.",
        }));
    }
    // Money that was still owed when a plan was archived can come in later.
    if plan.status == PlanStatus::Archived && form.flow != FLOW_MEMBER_CREDIT {
        return Ok(Some("Plan is archived."));
    }
    let target = &session.target_user_id;
    let known = *target != plan.host_user_id
        && is_member_associated_with_plan(ctx, &plan.id, target).await?;
    Ok((!known).then_some("Member not found."))
}

/// Saves money the host typed in, as a payment or as an extra charge.
async fn save_amount<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    form: &Form<'_>,
    plan_record: &PlanRecord,
    session: &MemberFormSession,
    text: &str,
) -> Result<(), BotError> {
    let is_payment = form.flow == FLOW_MEMBER_CREDIT;
    let amount = parse_sgd_to_cents(text).and_then(|cents| i64::try_from(cents).ok());
    let Some(amount_cents) = amount else {
        let example = if is_payment { "15.00" } else { "3.50" };
        let text = format!(
            "Invalid SGD amount. Reply with a number like <code>{example}</code> (or /cancel)."
        );
        return form.ask_again(ctx, session, &text).await;
    };
    // Whoever deletes the question may use its answer, so two replies cannot both count.
    if !ctx.repo.delete_setup_session(form.session_key).await? {
        return Ok(());
    }

    let plan_id = &plan_record.plan.id;
    let host_id = form.host_id.to_string();
    let (kind, note, event) = if is_payment {
        (
            LedgerEntryKind::CreditPrepay,
            "Host credit/prepayment",
            "credited",
        )
    } else {
        (LedgerEntryKind::Adjustment, "Charged by host", "charged")
    };
    let entry = LedgerEntry {
        id: ctx.ids.next_id("led"),
        plan_id: plan_id.clone(),
        cycle_id: None,
        member_user_id: session.target_user_id.clone(),
        kind,
        amount_cents,
        note: Some(note.to_owned()),
        actor_user_id: host_id.clone(),
        created_at: ctx.now_iso.to_owned(),
    };
    let closed_claim = if is_payment {
        ctx.repo.log_payment(&entry).await?
    } else {
        ctx.repo.append_ledger_entry(&entry).await?;
        false
    };
    log_plan_activity(
        ctx,
        plan_id,
        event,
        Some(&host_id),
        Some(&session.target_user_id),
        Some(amount_cents),
        None,
    )
    .await;
    let _ = refresh_cycle_summary_card(ctx, plan_record).await;

    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let balance = balance_summary(balances.get(&session.target_user_id).copied().unwrap_or(0));
    let user = ctx.repo.get_user(&session.target_user_id).await?;
    let mention = format_user_mention_with_username(
        &session.target_user_id,
        &member_name(ctx, plan_id, &session.target_user_id).await,
        user.as_ref().and_then(|u| u.username.as_deref()),
    );
    let amount = format_sgd(amount_cents);
    let plan_name = escape_html(&plan_record.plan.name);
    let told = tell_member_of_entry(ctx, plan_record, &entry).await?;
    let text = if is_payment {
        let closed = if closed_claim { CLAIM_CLOSED } else { "" };
        format!(
            "💵 Logged <b>{amount}</b> from {mention} for <b>{plan_name}</b> ({balance}).{closed}\n{told}"
        )
    } else {
        format!(
            "➕ Charged <b>{amount}</b> to {mention} on <b>{plan_name}</b> ({balance}).\n{told}"
        )
    };
    let keyboard = member_result_keyboard(plan_id, &session.target_user_id);
    form.reply(ctx, &text, keyboard).await
}

async fn save_nickname<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    form: &Form<'_>,
    plan_record: &PlanRecord,
    session: &MemberFormSession,
    text: &str,
) -> Result<(), BotError> {
    let typed = clean_name(text);
    let clear = typed.eq_ignore_ascii_case("clear") || typed == "-";
    if !clear && (typed.is_empty() || typed.chars().count() > MAX_NICKNAME_CHARS) {
        let text = format!(
            "Nickname must be 1–{MAX_NICKNAME_CHARS} chars (or reply <code>clear</code> to reset, /cancel to stop)."
        );
        return form.ask_again(ctx, session, &text).await;
    }
    if !clear && looks_like_paynow(&typed) {
        let text = "That looks like a PayNow number, and everyone in the plan would see it. Reply with a nickname (or /cancel).";
        return form.ask_again(ctx, session, text).await;
    }

    let plan_id = &plan_record.plan.id;
    let nickname = (!clear).then_some(typed.as_str());
    let updated = ctx
        .repo
        .set_member_nickname(plan_id, &session.target_user_id, nickname, ctx.now_iso)
        .await?;
    ctx.repo.delete_setup_session(form.session_key).await?;
    if !updated {
        return form.reply(ctx, "Member not found.", None).await;
    }
    log_plan_activity(
        ctx,
        plan_id,
        "nickname_set",
        Some(&form.host_id.to_string()),
        Some(&session.target_user_id),
        None,
        Some(if clear { "cleared" } else { "set" }.to_owned()),
    )
    .await;
    let _ = refresh_cycle_summary_card(ctx, plan_record).await;
    let text = if clear {
        "🏷 Nickname cleared.".to_owned()
    } else {
        format!("🏷 Nickname updated to <b>{}</b>.", escape_html(&typed))
    };
    let keyboard = member_result_keyboard(plan_id, &session.target_user_id);
    form.reply(ctx, &text, keyboard).await
}
