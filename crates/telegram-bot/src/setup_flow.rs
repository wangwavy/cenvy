use ledger_core::{
    Cadence, CivilDate, MemberStatus, PlanStatus, RoundingMode, advance_cycle_date, days_in_month,
};
use paynow_qr::PayNowProxy;
use serde::{Deserialize, Serialize};
use storage::{CreatePlanInput, PlanPatch, PlanRecord, SqlExecutor};

use crate::callbacks::{CallbackAction, encode_callback};
use crate::commands::{invite_button_row, send_private_reply, send_private_reply_for_callback};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{
    cadence_label, escape_html, format_sgd_u64, format_user_mention, parse_sgd_to_cents,
    truncate_label,
};
use crate::router::upsert_sender;
use crate::telegram_api::{
    AnswerCallbackQueryRequest, EditMessageTextRequest, ForceReply, InlineKeyboardButton,
    InlineKeyboardMarkup, ReplyMarkup, SendMessageRequest, TelegramApi, TelegramCallbackQuery,
    TelegramMessage, TelegramUser,
};

/// TTL (15 minutes) for interactive `/newplan` and `/editplan` sessions.
pub const SETUP_SESSION_TTL_SECS: i64 = 900;

const FLOW_NEWPLAN: &str = "newplan";
const FLOW_EDITPLAN: &str = "editplan";
const MAX_PLAN_NAME_CHARS: usize = 80;
const DEFAULT_REMINDER_DAYS: [u16; 3] = [3, 7, 14];

/// Returns the canonical `setup_sessions` key `"{chat_id}:{user_id}"`.
pub fn setup_session_key(chat_id: i64, user_id: i64) -> String {
    format!("{chat_id}:{user_id}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum NewPlanStep {
    Name,
    Total,
    Cadence,
    AnchorDay,
    HostSeat,
    Rounding,
    Proxy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NewPlanSession {
    step: NewPlanStep,
    name: Option<String>,
    total_cents: Option<u64>,
    cadence: Option<String>,
    anchor_day: Option<u8>,
    host_participates: Option<bool>,
    rounding_mode: Option<String>,
    #[serde(default)]
    prompt_message_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EditPlanSession {
    plan_id: String,
    #[serde(default)]
    prompt_message_id: Option<i64>,
}

/// Starts a Privacy-Mode-ON `/newplan` guided setup flow using `ForceReply(selective: true)`.
pub async fn start_new_plan_flow<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let Some(from) = &msg.from else {
        return Ok(());
    };

    start_new_plan_for_user(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        from,
        Some(msg.message_id),
    )
    .await
}

pub(crate) async fn start_new_plan_for_user<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private_chat: bool,
    from: &TelegramUser,
    reply_to_message_id: Option<i64>,
) -> Result<(), BotError> {
    upsert_sender(ctx, from).await?;

    let prompt_text = if !is_private_chat && reply_to_message_id.is_none() {
        let mention = format_user_mention(&from.id.to_string(), &from.display_name());
        format!(
            "<b>1/7</b> {mention} — Plan name? (e.g. <code>Family Plan</code>, <code>Cloud Storage</code>)\n<i>Reply here · /cancel to stop</i>"
        )
    } else {
        "<b>1/7</b> Plan name? (e.g. <code>Family Plan</code>, <code>Cloud Storage</code>)\n<i>Reply here · /cancel to stop</i>".to_string()
    };

    let sent = send_force_reply_prompt(ctx, chat_id, &prompt_text, reply_to_message_id).await?;

    let session = NewPlanSession {
        step: NewPlanStep::Name,
        name: None,
        total_cents: None,
        cadence: None,
        anchor_day: None,
        host_participates: None,
        rounding_mode: None,
        prompt_message_id: message_id_opt(&sent),
    };

    let key = setup_session_key(chat_id, from.id);
    save_newplan_session(ctx, &key, &session).await
}

/// Handles a text reply belonging to an active `/newplan` or `/editplan` session.
///
/// Returns `Ok(true)` if an active session consumed the message, or `Ok(false)` otherwise.
pub async fn handle_setup_text_reply<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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

    match record.flow.as_str() {
        FLOW_NEWPLAN => {
            let state: NewPlanSession = serde_json::from_str(&record.state_json)?;
            if !matches_group_prompt(msg, state.prompt_message_id) {
                return Ok(false);
            }
            upsert_sender(ctx, from).await?;
            handle_newplan_text_step(ctx, msg, from.id, &from.display_name(), &key, state, text)
                .await
        }
        FLOW_EDITPLAN => {
            let edit_session: EditPlanSession = serde_json::from_str(&record.state_json)?;
            if !matches_group_prompt(msg, edit_session.prompt_message_id) {
                return Ok(false);
            }
            upsert_sender(ctx, from).await?;
            handle_editplan_text_step(ctx, msg, from.id, &key, edit_session, text).await
        }
        _ => Ok(false),
    }
}

async fn handle_newplan_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    user_id: i64,
    display_name: &str,
    session_key: &str,
    mut state: NewPlanSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let is_group = !is_private;

    match state.step {
        NewPlanStep::Name => {
            let char_count = text.chars().count();
            if text.is_empty() || char_count > MAX_PLAN_NAME_CHARS {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    &format!("Enter a plan name (1–{MAX_PLAN_NAME_CHARS} chars)."),
                    Some(msg.message_id),
                )
                .await?;
                state.prompt_message_id = message_id_opt(&sent);
                save_newplan_session(ctx, session_key, &state).await?;
                return Ok(true);
            }

            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                "<b>2/7</b> Total bill in SGD? (e.g. <code>15.00</code>)",
                Some(msg.message_id),
            )
            .await?;

            state.name = Some(text.to_owned());
            state.step = NewPlanStep::Total;
            state.prompt_message_id = message_id_opt(&sent);
            save_newplan_session(ctx, session_key, &state).await?;
            Ok(true)
        }
        NewPlanStep::Total => {
            let Some(cents) = parse_sgd_to_cents(text) else {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    "Invalid SGD amount. Reply with a number like <code>15.00</code> or <code>20</code>.",
                    Some(msg.message_id),
                )
                .await?;
                state.prompt_message_id = message_id_opt(&sent);
                save_newplan_session(ctx, session_key, &state).await?;
                return Ok(true);
            };

            let sent = send_private_reply(
                ctx,
                chat_id,
                is_private,
                Some(user_id),
                "<b>3/7</b> How often?",
                Some(msg.message_id),
                Some(ReplyMarkup::InlineKeyboard(cadence_keyboard())),
                false,
            )
            .await?;

            state.total_cents = Some(cents);
            state.step = NewPlanStep::Cadence;
            state.prompt_message_id = message_id_opt(&sent);
            save_newplan_session(ctx, session_key, &state).await?;
            Ok(true)
        }
        NewPlanStep::AnchorDay => {
            let parsed_day = text.parse::<u8>().ok().filter(|d| (1..=31).contains(d));
            let Some(day) = parsed_day else {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    "Reply with a day from <code>1</code> to <code>31</code>.",
                    Some(msg.message_id),
                )
                .await?;
                state.prompt_message_id = message_id_opt(&sent);
                save_newplan_session(ctx, session_key, &state).await?;
                return Ok(true);
            };

            let sent = send_private_reply(
                ctx,
                chat_id,
                is_private,
                Some(user_id),
                "<b>5/7</b> Include yourself in the split?",
                Some(msg.message_id),
                Some(ReplyMarkup::InlineKeyboard(host_seat_keyboard())),
                false,
            )
            .await?;

            state.anchor_day = Some(day);
            state.step = NewPlanStep::HostSeat;
            state.prompt_message_id = message_id_opt(&sent);
            save_newplan_session(ctx, session_key, &state).await?;
            Ok(true)
        }
        NewPlanStep::Proxy => {
            // Immediately attempt to delete the host's PayNow message for privacy hygiene.
            let delete_failed = ctx
                .api
                .delete_message(&chat_id_str, msg.message_id)
                .await
                .is_err();

            let manual_delete_note = if delete_failed && is_group {
                "\n⚠️ Couldn't auto-delete — please delete your message."
            } else {
                ""
            };
            let user_id_str = user_id.to_string();
            let mention = format_user_mention(&user_id_str, display_name);

            let Ok(proxy) = PayNowProxy::parse(text) else {
                let sent = send_force_reply_prompt(
                    ctx,
                    chat_id,
                    &format!(
                        "{mention}, enter a valid SG mobile (8 digits starting with 8 or 9) or UEN.{manual_delete_note}"
                    ),
                    None,
                )
                .await?;
                state.prompt_message_id = message_id_opt(&sent);
                save_newplan_session(ctx, session_key, &state).await?;
                return Ok(true);
            };

            let (
                Some(name),
                Some(total_cents),
                Some(cadence_str),
                Some(anchor_day),
                Some(host_participates),
                Some(rounding_str),
            ) = (
                state.name,
                state.total_cents,
                state.cadence,
                state.anchor_day,
                state.host_participates,
                state.rounding_mode,
            )
            else {
                ctx.repo.delete_setup_session(session_key).await?;
                send_private_reply(
                    ctx,
                    chat_id,
                    is_private,
                    Some(user_id),
                    &format!("Setup expired. Run /newplan again.{manual_delete_note}"),
                    None,
                    None,
                    true,
                )
                .await?;
                return Ok(true);
            };

            let Some(cadence) = parse_cadence_value(&cadence_str) else {
                ctx.repo.delete_setup_session(session_key).await?;
                send_private_reply(
                    ctx,
                    chat_id,
                    is_private,
                    Some(user_id),
                    &format!("Setup expired. Run /newplan again.{manual_delete_note}"),
                    None,
                    None,
                    true,
                )
                .await?;
                return Ok(true);
            };

            let Some(rounding_mode) = parse_rounding_value(&rounding_str) else {
                ctx.repo.delete_setup_session(session_key).await?;
                send_private_reply(
                    ctx,
                    chat_id,
                    is_private,
                    Some(user_id),
                    &format!("Setup expired. Run /newplan again.{manual_delete_note}"),
                    None,
                    None,
                    true,
                )
                .await?;
                return Ok(true);
            };

            let next_bill_date = initial_next_bill_date(ctx.today_sgt(), anchor_day)?;
            let plan_id = ctx.ids.next_id("pln");

            let created = ctx
                .repo
                .create_plan(&CreatePlanInput {
                    id: plan_id.clone(),
                    chat_id: chat_id_str.clone(),
                    chat_title: None,
                    name,
                    host_user_id: user_id_str.clone(),
                    proxy,
                    total_cents,
                    cadence,
                    anchor_day,
                    rounding_mode,
                    host_participates,
                    split_seats: None,
                    reminder_days: DEFAULT_REMINDER_DAYS.to_vec(),
                    next_bill_date,
                    now_iso: ctx.now_iso.to_owned(),
                })
                .await?;

            if host_participates {
                ctx.repo
                    .upsert_plan_member(&plan_id, &user_id_str, MemberStatus::Active, ctx.now_iso)
                    .await?;
            }

            ctx.repo.delete_setup_session(session_key).await?;

            let card_text = format!(
                "{}{manual_delete_note}",
                format_new_plan_card(&created, is_group)
            );
            let card_kb = new_plan_card_keyboard(&created, chat_id, is_group, ctx.bot_username);

            // Global plan-created card so everyone in the group can see & tap Join Plan.
            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: card_text,
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(ReplyMarkup::InlineKeyboard(card_kb)),
                    ephemeral: None,
                })
                .await?;
            Ok(true)
        }
        NewPlanStep::Cadence | NewPlanStep::HostSeat | NewPlanStep::Rounding => {
            send_private_reply(
                ctx,
                chat_id,
                is_private,
                Some(user_id),
                "Tap a button above, or send /cancel.",
                Some(msg.message_id),
                None,
                false,
            )
            .await?;
            Ok(true)
        }
    }
}

async fn handle_editplan_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    user_id: i64,
    session_key: &str,
    mut edit_session: EditPlanSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";

    let Some(plan_record) = ctx.repo.get_plan(&edit_session.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(user_id),
            "Plan not found.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != user_id.to_string()
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(user_id),
            "Only the plan host can edit this plan.",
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
            Some(user_id),
            &format!(
                "<b>{}</b> is archived and can't be edited.",
                escape_html(&plan_record.plan.name)
            ),
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(true);
    }

    let Some(cents) = parse_sgd_to_cents(text) else {
        let sent = send_force_reply_prompt(
            ctx,
            chat_id,
            "Invalid SGD amount. Reply with a number like <code>20.00</code> (or /cancel).",
            Some(msg.message_id),
        )
        .await?;
        edit_session.prompt_message_id = message_id_opt(&sent);
        save_editplan_session(ctx, session_key, &edit_session).await?;
        return Ok(true);
    };

    ctx.repo
        .update_plan(
            &plan_record.plan.id,
            &PlanPatch {
                total_cents: Some(cents),
                ..PlanPatch::default()
            },
            ctx.now_iso,
        )
        .await?;
    ctx.repo.delete_setup_session(session_key).await?;

    send_private_reply(
        ctx,
        chat_id,
        is_private,
        Some(user_id),
        &format!(
            "✅ <b>{}</b> updated to <b>{}</b>.",
            escape_html(&plan_record.plan.name),
            format_sgd_u64(cents)
        ),
        Some(msg.message_id),
        None,
        true,
    )
    .await?;

    Ok(true)
}

/// Handles inline keyboard callbacks produced during `/newplan` (`CallbackAction::Setup`).
pub async fn handle_setup_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    key: &str,
    value: &str,
) -> Result<(), BotError> {
    let mut answered = false;
    handle_setup_callback_with_answered(ctx, query, key, value, &mut answered).await
}

pub(crate) async fn handle_setup_callback_with_answered<
    E: SqlExecutor,
    A: TelegramApi,
    I: IdGenerator,
>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    key: &str,
    value: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(msg) = &query.message else {
        answer_callback(
            ctx,
            &query.id,
            "Message no longer available.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    };

    let chat_id = msg.chat.id;
    let is_private = msg.chat.chat_type == "private";
    let sess_key = setup_session_key(chat_id, query.from.id);

    let Some(record) = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await? else {
        answer_callback(
            ctx,
            &query.id,
            "Setup expired. Run /newplan to start.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    };

    if record.flow != FLOW_NEWPLAN {
        answer_callback(
            ctx,
            &query.id,
            "No active /newplan session.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let mut state: NewPlanSession = serde_json::from_str(&record.state_json)?;
    let user_id_str = query.from.id.to_string();

    match (key, state.step) {
        ("cad", NewPlanStep::Cadence) => {
            let Some(cadence) = parse_cadence_value(value) else {
                answer_callback(ctx, &query.id, "Invalid option.", true, answered).await?;
                return Ok(());
            };

            answer_callback(ctx, &query.id, cadence_label(cadence), false, answered).await?;

            let mention = format_user_mention(&user_id_str, &query.from.display_name());
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!("<b>4/7</b> {mention}, billing day (<code>1</code>–<code>31</code>)?"),
                None,
            )
            .await?;

            state.cadence = Some(value.to_owned());
            state.step = NewPlanStep::AnchorDay;
            state.prompt_message_id = message_id_opt(&sent);
            save_newplan_session(ctx, &sess_key, &state).await?;
        }
        ("seat", NewPlanStep::HostSeat) => {
            let host_participates = match value {
                "yes" => true,
                "no" => false,
                _ => {
                    answer_callback(ctx, &query.id, "Invalid option.", true, answered).await?;
                    return Ok(());
                }
            };

            let seat_label = if host_participates {
                "Split with you"
            } else {
                "Collect only"
            };

            let sent = send_private_reply_for_callback(
                ctx,
                chat_id,
                is_private,
                Some(query.from.id),
                Some(&query.id),
                "<b>6/7</b> Odd cents?",
                None,
                Some(ReplyMarkup::InlineKeyboard(rounding_keyboard())),
                false,
            )
            .await?;

            state.host_participates = Some(host_participates);
            state.step = NewPlanStep::Rounding;
            state.prompt_message_id = message_id_opt(&sent);
            save_newplan_session(ctx, &sess_key, &state).await?;
            answer_callback(ctx, &query.id, seat_label, false, answered).await?;
        }
        ("rnd", NewPlanStep::Rounding) => {
            let Some(rounding_mode) = parse_rounding_value(value) else {
                answer_callback(ctx, &query.id, "Invalid option.", true, answered).await?;
                return Ok(());
            };

            let rounding_label = match rounding_mode {
                RoundingMode::HostSafeCeil => "Round up (+1¢)",
                RoundingMode::FairRotation => "Rotate 1¢ each cycle",
            };
            answer_callback(ctx, &query.id, rounding_label, false, answered).await?;

            let mention = format_user_mention(&user_id_str, &query.from.display_name());
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!(
                    "<b>7/7</b> {mention}, reply with your PayNow mobile (<code>91234567</code>) or UEN.\n<i>Auto-deleted &amp; encrypted.</i>"
                ),
                None,
            )
            .await?;

            state.rounding_mode = Some(value.to_owned());
            state.step = NewPlanStep::Proxy;
            state.prompt_message_id = message_id_opt(&sent);
            save_newplan_session(ctx, &sess_key, &state).await?;
        }
        _ => {
            answer_callback(
                ctx,
                &query.id,
                "Old button — use the latest prompt.",
                true,
                answered,
            )
            .await?;
        }
    }

    Ok(())
}

/// Handles inline keyboard callbacks produced by `/editplan` (`CallbackAction::Edit`).
pub async fn handle_edit_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    plan_id: &str,
    field: &str,
) -> Result<(), BotError> {
    let mut answered = false;
    handle_edit_callback_with_answered(ctx, query, plan_id, field, &mut answered).await
}

pub(crate) async fn handle_edit_callback_with_answered<
    E: SqlExecutor,
    A: TelegramApi,
    I: IdGenerator,
>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    plan_id: &str,
    field: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(msg) = &query.message else {
        answer_callback(
            ctx,
            &query.id,
            "Message no longer available.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    };

    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = query.from.id.to_string();

    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &query.id, "Plan not found.", true, answered).await?;
        return Ok(());
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        answer_callback(
            ctx,
            &query.id,
            "Only the plan host can edit this plan.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let sess_key = setup_session_key(chat_id, query.from.id);
    if plan_record.plan.status == PlanStatus::Archived {
        delete_editplan_session_for_plan(ctx, &sess_key, plan_id).await?;
        answer_callback(ctx, &query.id, "Plan is archived.", true, answered).await?;
        return Ok(());
    }

    match field {
        "menu" => {
            let status = match plan_record.plan.status {
                PlanStatus::Active => "Active",
                PlanStatus::Paused => "Paused",
                PlanStatus::Archived => "Archived",
            };
            let text = format!(
                "<b>Edit Plan</b>\n• <b>{}</b> [{}] — <b>{}</b>",
                escape_html(&plan_record.plan.name),
                status,
                format_sgd_u64(plan_record.plan.total_cents)
            );
            let kb = build_edit_plan_keyboard(&[plan_record], ctx.bot_username);
            send_private_reply_for_callback(
                ctx,
                chat_id,
                is_private,
                Some(query.from.id),
                Some(&query.id),
                &text,
                None,
                Some(ReplyMarkup::InlineKeyboard(kb)),
                true,
            )
            .await?;
            answer_callback(ctx, &query.id, "Edit plan", false, answered).await?;
        }
        "price" => {
            answer_callback(ctx, &query.id, "Reply with new SGD total.", false, answered).await?;

            let mention = format_user_mention(&caller_id, &query.from.display_name());
            let sent = send_force_reply_prompt(
                ctx,
                chat_id,
                &format!(
                    "<b>New price for {}</b> (now <b>{}</b>)\n{mention}, reply with new SGD total:",
                    escape_html(&plan_record.plan.name),
                    format_sgd_u64(plan_record.plan.total_cents)
                ),
                None,
            )
            .await?;

            let session = EditPlanSession {
                plan_id: plan_id.to_owned(),
                prompt_message_id: message_id_opt(&sent),
            };
            save_editplan_session(ctx, &sess_key, &session).await?;
        }
        "pause" => {
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        status: Some(PlanStatus::Paused),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;

            let remaining =
                reload_hosted_plans_in_scope(ctx, &chat_id_str, is_private, &caller_id).await?;
            let text = format!("⏸ <b>{}</b> paused.", escape_html(&plan_record.plan.name));
            let kb = build_edit_plan_keyboard(&remaining, ctx.bot_username);
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                Some(&query.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &query.id, "Plan paused.", false, answered).await?;
        }
        "resume" => {
            let today = ctx.today_sgt();
            let mut next_bill_date = plan_record.plan.next_bill_date;
            while next_bill_date < today {
                next_bill_date = advance_cycle_date(
                    plan_record.plan.anchor_day,
                    next_bill_date,
                    plan_record.plan.cadence,
                )?;
            }

            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        status: Some(PlanStatus::Active),
                        next_bill_date: Some(next_bill_date),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;

            let remaining =
                reload_hosted_plans_in_scope(ctx, &chat_id_str, is_private, &caller_id).await?;
            let text = format!(
                "▶️ <b>{}</b> resumed. Next bill: <code>{next_bill_date}</code>.",
                escape_html(&plan_record.plan.name)
            );
            let kb = build_edit_plan_keyboard(&remaining, ctx.bot_username);
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                Some(&query.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &query.id, "Plan resumed.", false, answered).await?;
        }
        "archive" => {
            ctx.repo
                .update_plan(
                    plan_id,
                    &PlanPatch {
                        status: Some(PlanStatus::Archived),
                        ..PlanPatch::default()
                    },
                    ctx.now_iso,
                )
                .await?;
            delete_editplan_session_for_plan(ctx, &sess_key, plan_id).await?;

            let remaining =
                reload_hosted_plans_in_scope(ctx, &chat_id_str, is_private, &caller_id).await?;
            let text = format!("🗄 <b>{}</b> archived.", escape_html(&plan_record.plan.name));
            let kb = build_edit_plan_keyboard(&remaining, ctx.bot_username);
            edit_or_send_private(
                ctx,
                chat_id,
                is_private,
                query.from.id,
                Some(&query.id),
                msg.message_id,
                text,
                Some(kb),
            )
            .await?;
            answer_callback(ctx, &query.id, "Plan archived.", false, answered).await?;
        }
        _ => {
            answer_callback(ctx, &query.id, "Unknown action.", true, answered).await?;
        }
    }

    Ok(())
}

async fn reload_hosted_plans_in_scope<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id_str: &str,
    is_private: bool,
    caller_id: &str,
) -> Result<Vec<PlanRecord>, BotError> {
    let all_plans = if is_private {
        ctx.repo.list_plans_for_user(caller_id).await?
    } else {
        ctx.repo.list_plans_by_chat(chat_id_str, false).await?
    };
    Ok(all_plans
        .into_iter()
        .filter(|p| p.plan.host_user_id == caller_id && p.plan.status != PlanStatus::Archived)
        .collect())
}

async fn delete_editplan_session_for_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    sess_key: &str,
    plan_id: &str,
) -> Result<(), BotError> {
    if let Some(sess) = ctx.repo.get_setup_session(sess_key, ctx.now_iso).await?
        && sess.flow == FLOW_EDITPLAN
        && serde_json::from_str::<EditPlanSession>(&sess.state_json)
            .is_ok_and(|s| s.plan_id == plan_id)
    {
        ctx.repo.delete_setup_session(sess_key).await?;
    }
    Ok(())
}

async fn send_force_reply_prompt<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    text: &str,
    reply_to_message_id: Option<i64>,
) -> Result<TelegramMessage, BotError> {
    let sent = ctx
        .api
        .send_message(SendMessageRequest {
            chat_id: Some(chat_id.to_string()),
            text: text.to_owned(),
            parse_mode: Some("HTML"),
            reply_to_message_id,
            reply_markup: Some(force_reply()),
            ephemeral: None,
        })
        .await?;
    Ok(sent)
}

pub(crate) fn build_edit_plan_keyboard(
    plans: &[PlanRecord],
    bot_username: &str,
) -> InlineKeyboardMarkup {
    let multi = plans.len() > 1;
    let mut rows = Vec::with_capacity(plans.len() + 1);

    for record in plans {
        let plan_id = &record.plan.id;
        let prefix = if multi {
            format!("{}: ", truncate_label(&record.plan.name, 14))
        } else {
            String::new()
        };

        let mut row = Vec::new();
        if let Some(btn) = callback_button(
            format!("{prefix}💰 Price"),
            &CallbackAction::Edit {
                plan_id: plan_id.clone(),
                field: "price".to_string(),
            },
        ) {
            row.push(btn);
        }

        let (toggle_label, toggle_field) = if record.plan.status == PlanStatus::Paused {
            (format!("{prefix}▶️ Resume"), "resume")
        } else {
            (format!("{prefix}⏸ Pause"), "pause")
        };
        if let Some(btn) = callback_button(
            toggle_label,
            &CallbackAction::Edit {
                plan_id: plan_id.clone(),
                field: toggle_field.to_string(),
            },
        ) {
            row.push(btn);
        }

        if let Some(btn) = callback_button(
            format!("{prefix}🗄 Archive"),
            &CallbackAction::Edit {
                plan_id: plan_id.clone(),
                field: "archive".to_string(),
            },
        ) {
            row.push(btn);
        }

        if !row.is_empty() {
            rows.push(row);
        }
    }

    let mut bottom_row = Vec::new();
    if plans.len() == 1 && plans[0].plan.status != PlanStatus::Archived {
        let invite_url = format!(
            "https://t.me/{bot_username}?start=join_{}",
            plans[0].plan.id
        );
        bottom_row.push(InlineKeyboardButton::copy_text(
            "📋 Copy Invite",
            invite_url,
        ));
    }
    if let Some(btn) = callback_button(
        "📊 My Plans",
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ) {
        bottom_row.push(btn);
    }
    if !bottom_row.is_empty() {
        rows.push(bottom_row);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

#[allow(clippy::too_many_arguments)]
async fn edit_or_send_private<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller_user_id: i64,
    callback_query_id: Option<&str>,
    message_id: i64,
    text: String,
    reply_markup: Option<InlineKeyboardMarkup>,
) -> Result<(), BotError> {
    if message_id > 0 {
        let edit_res = ctx
            .api
            .edit_message_text(EditMessageTextRequest {
                chat_id: chat_id.to_string(),
                message_id,
                text: text.clone(),
                parse_mode: Some("HTML"),
                reply_markup: reply_markup.clone(),
            })
            .await;

        if edit_res.is_ok() {
            return Ok(());
        }
    }

    send_private_reply_for_callback(
        ctx,
        chat_id,
        is_private,
        Some(caller_user_id),
        callback_query_id,
        &text,
        None,
        reply_markup.map(ReplyMarkup::InlineKeyboard),
        true,
    )
    .await?;

    Ok(())
}

pub(crate) async fn edit_or_send<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    message_id: i64,
    text: String,
    reply_markup: Option<InlineKeyboardMarkup>,
) -> Result<(), BotError> {
    let edit_res = ctx
        .api
        .edit_message_text(EditMessageTextRequest {
            chat_id: chat_id.to_owned(),
            message_id,
            text: text.clone(),
            parse_mode: Some("HTML"),
            reply_markup: reply_markup.clone(),
        })
        .await;

    if edit_res.is_err() {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id.to_owned()),
                text,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: reply_markup.map(ReplyMarkup::InlineKeyboard),
                ephemeral: None,
            })
            .await?;
    }

    Ok(())
}

async fn save_newplan_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &NewPlanSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_NEWPLAN, &state_json, &expires_at)
        .await?;
    Ok(())
}

async fn save_editplan_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &EditPlanSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_EDITPLAN, &state_json, &expires_at)
        .await?;
    Ok(())
}

fn message_id_opt(msg: &TelegramMessage) -> Option<i64> {
    (msg.message_id > 0).then_some(msg.message_id)
}

fn matches_group_prompt(msg: &TelegramMessage, prompt_message_id: Option<i64>) -> bool {
    if msg.chat.chat_type == "private" {
        return true;
    }
    match prompt_message_id {
        Some(expected_id) => {
            msg.reply_to_message.as_deref().map(|r| r.message_id) == Some(expected_id)
        }
        None => true,
    }
}

async fn answer_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    callback_query_id: &str,
    text: &str,
    show_alert: bool,
    answered: &mut bool,
) -> Result<(), BotError> {
    *answered = true;
    ctx.api
        .answer_callback_query(AnswerCallbackQueryRequest {
            callback_query_id: callback_query_id.to_owned(),
            text: Some(text.to_owned()),
            show_alert: Some(show_alert),
        })
        .await?;
    Ok(())
}

fn force_reply() -> ReplyMarkup {
    ReplyMarkup::ForceReply(ForceReply {
        force_reply: true,
        selective: true,
    })
}

fn cancel_button_row() -> Option<Vec<InlineKeyboardButton>> {
    callback_button(
        "✖ Cancel",
        &CallbackAction::Nav {
            target: "cancel".to_string(),
        },
    )
    .map(|btn| vec![btn])
}

fn cadence_keyboard() -> InlineKeyboardMarkup {
    let mut row1 = Vec::new();
    let mut row2 = Vec::new();
    if let Some(btn) = callback_button(
        "Monthly",
        &CallbackAction::Setup {
            key: "cad".to_string(),
            value: "monthly".to_string(),
        },
    ) {
        row1.push(btn);
    }
    if let Some(btn) = callback_button(
        "Quarterly",
        &CallbackAction::Setup {
            key: "cad".to_string(),
            value: "quarterly".to_string(),
        },
    ) {
        row1.push(btn);
    }
    if let Some(btn) = callback_button(
        "Half-Yearly",
        &CallbackAction::Setup {
            key: "cad".to_string(),
            value: "semiannual".to_string(),
        },
    ) {
        row2.push(btn);
    }
    if let Some(btn) = callback_button(
        "Yearly",
        &CallbackAction::Setup {
            key: "cad".to_string(),
            value: "yearly".to_string(),
        },
    ) {
        row2.push(btn);
    }

    let mut rows = vec![row1, row2];
    if let Some(cancel) = cancel_button_row() {
        rows.push(cancel);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn host_seat_keyboard() -> InlineKeyboardMarkup {
    let mut rows = Vec::new();
    if let Some(btn) = callback_button(
        "Yes, split with me",
        &CallbackAction::Setup {
            key: "seat".to_string(),
            value: "yes".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    if let Some(btn) = callback_button(
        "No, collect only",
        &CallbackAction::Setup {
            key: "seat".to_string(),
            value: "no".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    if let Some(cancel) = cancel_button_row() {
        rows.push(cancel);
    }
    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn rounding_keyboard() -> InlineKeyboardMarkup {
    let mut rows = Vec::new();
    if let Some(btn) = callback_button(
        "Round up (+1¢)",
        &CallbackAction::Setup {
            key: "rnd".to_string(),
            value: "ceil".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    if let Some(btn) = callback_button(
        "Rotate 1¢ each cycle",
        &CallbackAction::Setup {
            key: "rnd".to_string(),
            value: "fair".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    if let Some(cancel) = cancel_button_row() {
        rows.push(cancel);
    }
    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn new_plan_card_keyboard(
    record: &PlanRecord,
    chat_id: i64,
    is_group: bool,
    bot_username: &str,
) -> InlineKeyboardMarkup {
    let plan_id = &record.plan.id;
    let plan_name = &record.plan.name;
    let mut rows = Vec::new();
    if is_group {
        let mut row1 = Vec::new();
        if let Some(btn) = callback_button(
            "🙋 Join Plan",
            &CallbackAction::Join {
                plan_id: plan_id.clone(),
            },
        ) {
            row1.push(btn);
        }
        row1.push(InlineKeyboardButton::url(
            "🔔 DM Reminders",
            format!("https://t.me/{bot_username}?start=dm_{chat_id}"),
        ));
        rows.push(row1);
        rows.push(invite_button_row(
            bot_username,
            plan_id,
            plan_name,
            "📋 Copy Invite Link",
            "📤 Share Link",
        ));
    } else {
        rows.push(invite_button_row(
            bot_username,
            plan_id,
            plan_name,
            "📋 Copy Invite Link",
            "📤 Share Link",
        ));

        let mut row2 = Vec::new();
        if let Some(btn) = callback_button(
            "💳 Preview QR",
            &CallbackAction::Qr {
                plan_id: plan_id.clone(),
            },
        ) {
            row2.push(btn);
        }
        if let Some(btn) = callback_button(
            "🧾 Bill Now",
            &CallbackAction::BillNow {
                plan_id: plan_id.clone(),
            },
        ) {
            row2.push(btn);
        }
        if !row2.is_empty() {
            rows.push(row2);
        }

        let mut row3 = Vec::new();
        if let Some(btn) = callback_button(
            "📊 My Plans",
            &CallbackAction::Nav {
                target: "status".to_string(),
            },
        ) {
            row3.push(btn);
        }
        if let Some(btn) = callback_button(
            "⚙️ Edit",
            &CallbackAction::Nav {
                target: "edit".to_string(),
            },
        ) {
            row3.push(btn);
        }
        if !row3.is_empty() {
            rows.push(row3);
        }
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn format_new_plan_card(record: &PlanRecord, is_group: bool) -> String {
    let escaped_name = escape_html(&record.plan.name);
    let total = format_sgd_u64(record.plan.total_cents);
    let cadence = cadence_label(record.plan.cadence);
    let date = record.plan.next_bill_date;
    let escaped_mask = escape_html(&record.paynow_proxy_mask);

    if is_group {
        format!(
            "✅ <b>{escaped_name}</b> — <b>{total}</b> ({cadence})\n\
             Next bill: <code>{date}</code> • PayNow: <code>{escaped_mask}</code>\n\n\
             Tap <b>Join Plan</b> below, or share with friends outside this group."
        )
    } else {
        format!(
            "✅ <b>{escaped_name}</b> — <b>{total}</b> ({cadence})\n\
             Next bill: <code>{date}</code> • PayNow: <code>{escaped_mask}</code>\n\n\
             Invite friends below, then tap <b>Bill Now</b> when ready."
        )
    }
}

fn initial_next_bill_date(today_sgt: CivilDate, anchor_day: u8) -> Result<CivilDate, BotError> {
    let max_day = days_in_month(today_sgt.year(), today_sgt.month())?;
    let this_month = CivilDate::new(today_sgt.year(), today_sgt.month(), anchor_day.min(max_day))?;
    if this_month >= today_sgt {
        Ok(this_month)
    } else {
        Ok(advance_cycle_date(
            anchor_day,
            this_month,
            Cadence::Monthly,
        )?)
    }
}

fn parse_rounding_value(value: &str) -> Option<RoundingMode> {
    match value {
        "ceil" => Some(RoundingMode::HostSafeCeil),
        "fair" => Some(RoundingMode::FairRotation),
        _ => None,
    }
}

fn parse_cadence_value(value: &str) -> Option<Cadence> {
    match value {
        "monthly" => Some(Cadence::Monthly),
        "quarterly" => Some(Cadence::Quarterly),
        "semiannual" => Some(Cadence::Semiannual),
        "yearly" => Some(Cadence::Yearly),
        _ => None,
    }
}

pub(crate) fn callback_button(
    label: impl Into<String>,
    action: &CallbackAction,
) -> Option<InlineKeyboardButton> {
    encode_callback(action)
        .ok()
        .map(|data| InlineKeyboardButton::callback(label, data))
}
