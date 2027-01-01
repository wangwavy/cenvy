use ledger_core::{
    Cadence, CivilDate, MemberStatus, PlanStatus, RoundingMode, advance_cycle_date, days_in_month,
};
use paynow_qr::PayNowProxy;
use serde::{Deserialize, Serialize};
use storage::{CreatePlanInput, PlanPatch, PlanRecord, SqlExecutor};

use crate::callbacks::{CallbackAction, encode_callback};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{escape_html, format_sgd, parse_sgd_to_cents};
use crate::telegram_api::{
    AnswerCallbackQueryRequest, EditMessageTextRequest, ForceReply, InlineKeyboardButton,
    InlineKeyboardMarkup, ReplyMarkup, SendMessageRequest, TelegramApi, TelegramCallbackQuery,
    TelegramMessage,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EditPlanSession {
    plan_id: String,
}

/// Starts a Privacy-Mode-ON `/newplan` guided setup flow using `ForceReply(selective: true)`.
pub async fn start_new_plan_flow<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let Some(from) = &msg.from else {
        return Ok(());
    };

    let user_id_str = from.id.to_string();
    let display_name = from.display_name();
    ctx.repo
        .upsert_user(
            &user_id_str,
            &display_name,
            from.username.as_deref(),
            None,
            None,
            ctx.now_iso,
        )
        .await?;

    let session = NewPlanSession {
        step: NewPlanStep::Name,
        name: None,
        total_cents: None,
        cadence: None,
        anchor_day: None,
        host_participates: None,
        rounding_mode: None,
    };

    let key = setup_session_key(msg.chat.id, from.id);
    let state_json = serde_json::to_string(&session)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(&key, FLOW_NEWPLAN, &state_json, &expires_at)
        .await?;

    ctx.api
        .send_message(SendMessageRequest {
            chat_id: Some(msg.chat.id.to_string()),
            text: "<b>New Plan (1/7)</b>\nReply to this message with the plan name (e.g., <code>Spotify Family</code>).\nSend /cancel anytime to stop.".to_string(),
            parse_mode: Some("HTML"),
            reply_to_message_id: Some(msg.message_id),
            reply_markup: Some(force_reply()),
            ephemeral: None,
        })
        .await?;

    Ok(())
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
            handle_newplan_text_step(
                ctx,
                msg,
                from.id,
                &from.display_name(),
                &key,
                &record.state_json,
                text,
            )
            .await
        }
        FLOW_EDITPLAN => {
            handle_editplan_text_step(ctx, msg, from.id, &key, &record.state_json, text).await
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
    state_json: &str,
    text: &str,
) -> Result<bool, BotError> {
    let mut state: NewPlanSession = serde_json::from_str(state_json)?;
    let chat_id_str = msg.chat.id.to_string();
    let is_group = msg.chat.chat_type != "private";

    match state.step {
        NewPlanStep::Name => {
            let char_count = text.chars().count();
            if text.is_empty() || char_count > MAX_PLAN_NAME_CHARS {
                ctx.api
                    .send_message(SendMessageRequest {
                        chat_id: Some(chat_id_str),
                        text: format!(
                            "Please enter a plan name between 1 and {MAX_PLAN_NAME_CHARS} characters."
                        ),
                        parse_mode: Some("HTML"),
                        reply_to_message_id: Some(msg.message_id),
                        reply_markup: Some(force_reply()),
                        ephemeral: None,
                    })
                    .await?;
                return Ok(true);
            }

            state.name = Some(text.to_owned());
            state.step = NewPlanStep::Total;
            save_newplan_session(ctx, session_key, &state).await?;

            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: format!(
                        "<b>New Plan (2/7)</b>\nPlan: <b>{}</b>\nReply with the total bill amount in SGD (e.g., <code>20.98</code>).",
                        escape_html(text)
                    ),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: Some(msg.message_id),
                    reply_markup: Some(force_reply()),
                    ephemeral: None,
                })
                .await?;
            Ok(true)
        }
        NewPlanStep::Total => {
            let Some(cents) = parse_sgd_to_cents(text) else {
                ctx.api
                    .send_message(SendMessageRequest {
                        chat_id: Some(chat_id_str),
                        text: "That doesn't look like a valid SGD amount. Reply with an amount like <code>20.98</code> or <code>21</code>.".to_string(),
                        parse_mode: Some("HTML"),
                        reply_to_message_id: Some(msg.message_id),
                        reply_markup: Some(force_reply()),
                        ephemeral: None,
                    })
                    .await?;
                return Ok(true);
            };

            state.total_cents = Some(cents);
            state.step = NewPlanStep::Cadence;
            save_newplan_session(ctx, session_key, &state).await?;

            let amount_label = format_sgd_u64(cents);
            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: format!(
                        "<b>New Plan (3/7)</b>\nTotal: <b>{amount_label}</b>\nChoose the billing cadence:"
                    ),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: Some(msg.message_id),
                    reply_markup: Some(ReplyMarkup::InlineKeyboard(cadence_keyboard())),
                    ephemeral: None,
                })
                .await?;
            Ok(true)
        }
        NewPlanStep::AnchorDay => {
            let parsed_day = text.parse::<u8>().ok().filter(|d| (1..=31).contains(d));
            let Some(day) = parsed_day else {
                ctx.api
                    .send_message(SendMessageRequest {
                        chat_id: Some(chat_id_str),
                        text: "Please reply with a billing day of the month from <code>1</code> to <code>31</code>.".to_string(),
                        parse_mode: Some("HTML"),
                        reply_to_message_id: Some(msg.message_id),
                        reply_markup: Some(force_reply()),
                        ephemeral: None,
                    })
                    .await?;
                return Ok(true);
            };

            state.anchor_day = Some(day);
            state.step = NewPlanStep::HostSeat;
            save_newplan_session(ctx, session_key, &state).await?;

            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: format!(
                        "<b>New Plan (5/7)</b>\nBilling day: <b>Day {day}</b>\nDoes the host share a seat in the split?"
                    ),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: Some(msg.message_id),
                    reply_markup: Some(ReplyMarkup::InlineKeyboard(host_seat_keyboard())),
                    ephemeral: None,
                })
                .await?;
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
                "\n⚠️ I couldn't delete your message automatically — please delete it manually to keep your PayNow details private."
            } else {
                ""
            };
            let mention = user_mention(user_id, display_name);

            let Ok(proxy) = PayNowProxy::parse(text) else {
                ctx.api
                    .send_message(SendMessageRequest {
                        chat_id: Some(chat_id_str),
                        text: format!(
                            "{mention}, that doesn't look like a valid Singapore PayNow mobile number or UEN. Reply with an 8-digit SG mobile (starting with 8 or 9) or ACRA UEN.{manual_delete_note}"
                        ),
                        parse_mode: Some("HTML"),
                        reply_to_message_id: None,
                        reply_markup: Some(force_reply()),
                        ephemeral: None,
                    })
                    .await?;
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
                ctx.api
                    .send_message(SendMessageRequest {
                        chat_id: Some(chat_id_str),
                        text: format!(
                            "Setup data was incomplete. Please run /newplan again.{manual_delete_note}"
                        ),
                        parse_mode: Some("HTML"),
                        reply_to_message_id: None,
                        reply_markup: None,
                        ephemeral: None,
                    })
                    .await?;
                return Ok(true);
            };

            let Some(cadence) = parse_cadence_value(&cadence_str) else {
                ctx.repo.delete_setup_session(session_key).await?;
                ctx.api
                    .send_message(SendMessageRequest {
                        chat_id: Some(chat_id_str),
                        text: format!(
                            "Invalid cadence in setup session. Please run /newplan again.{manual_delete_note}"
                        ),
                        parse_mode: Some("HTML"),
                        reply_to_message_id: None,
                        reply_markup: None,
                        ephemeral: None,
                    })
                    .await?;
                return Ok(true);
            };

            let Some(rounding_mode) = parse_rounding_value(&rounding_str) else {
                ctx.repo.delete_setup_session(session_key).await?;
                ctx.api
                    .send_message(SendMessageRequest {
                        chat_id: Some(chat_id_str),
                        text: format!(
                            "Invalid rounding mode in setup session. Please run /newplan again.{manual_delete_note}"
                        ),
                        parse_mode: Some("HTML"),
                        reply_to_message_id: None,
                        reply_markup: None,
                        ephemeral: None,
                    })
                    .await?;
                return Ok(true);
            };

            let next_bill_date = initial_next_bill_date(ctx.today_sgt(), anchor_day)?;
            let plan_id = ctx.ids.next_id("pln");
            let host_user_id = user_id.to_string();

            ctx.repo
                .upsert_user(
                    &host_user_id,
                    display_name,
                    msg.from.as_ref().and_then(|u| u.username.as_deref()),
                    None,
                    None,
                    ctx.now_iso,
                )
                .await?;

            let created = ctx
                .repo
                .create_plan(&CreatePlanInput {
                    id: plan_id.clone(),
                    chat_id: chat_id_str.clone(),
                    name,
                    host_user_id: host_user_id.clone(),
                    proxy,
                    total_cents,
                    cadence,
                    anchor_day,
                    rounding_mode,
                    host_participates,
                    reminder_days: DEFAULT_REMINDER_DAYS.to_vec(),
                    next_bill_date,
                    now_iso: ctx.now_iso.to_owned(),
                })
                .await?;

            if host_participates {
                ctx.repo
                    .upsert_plan_member(&plan_id, &host_user_id, MemberStatus::Active, ctx.now_iso)
                    .await?;
            }

            ctx.repo.delete_setup_session(session_key).await?;

            let card_text = format!("{}{manual_delete_note}", format_new_plan_card(&created));
            let card_kb = new_plan_card_keyboard(&created.plan.id, msg.chat.id, ctx.bot_username);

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
            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: "Please tap one of the buttons above to continue setup (or send /cancel to abort).".to_string(),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: Some(msg.message_id),
                    reply_markup: None,
                    ephemeral: None,
                })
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
    state_json: &str,
    text: &str,
) -> Result<bool, BotError> {
    let edit_session: EditPlanSession = serde_json::from_str(state_json)?;
    let chat_id_str = msg.chat.id.to_string();

    let Some(plan_record) = ctx.repo.get_plan(&edit_session.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id_str),
                text: "That plan no longer exists.".to_string(),
                parse_mode: Some("HTML"),
                reply_to_message_id: Some(msg.message_id),
                reply_markup: None,
                ephemeral: None,
            })
            .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != user_id.to_string()
        || plan_record.plan.chat_id != chat_id_str
    {
        ctx.repo.delete_setup_session(session_key).await?;
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id_str),
                text: "Only the plan host can update this plan.".to_string(),
                parse_mode: Some("HTML"),
                reply_to_message_id: Some(msg.message_id),
                reply_markup: None,
                ephemeral: None,
            })
            .await?;
        return Ok(true);
    }

    if plan_record.plan.status == PlanStatus::Archived {
        ctx.repo.delete_setup_session(session_key).await?;
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id_str),
                text: format!(
                    "Plan <b>{}</b> is archived and cannot be edited.",
                    escape_html(&plan_record.plan.name)
                ),
                parse_mode: Some("HTML"),
                reply_to_message_id: Some(msg.message_id),
                reply_markup: None,
                ephemeral: None,
            })
            .await?;
        return Ok(true);
    }

    let Some(cents) = parse_sgd_to_cents(text) else {
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id_str),
                text: "Invalid SGD amount. Reply with a positive amount like <code>25.98</code> (or /cancel).".to_string(),
                parse_mode: Some("HTML"),
                reply_to_message_id: Some(msg.message_id),
                reply_markup: Some(force_reply()),
                ephemeral: None,
            })
            .await?;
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

    ctx.api
        .send_message(SendMessageRequest {
            chat_id: Some(chat_id_str),
            text: format!(
                "Updated <b>{}</b> total to <b>{}</b>.",
                escape_html(&plan_record.plan.name),
                format_sgd_u64(cents)
            ),
            parse_mode: Some("HTML"),
            reply_to_message_id: Some(msg.message_id),
            reply_markup: None,
            ephemeral: None,
        })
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
    let Some(msg) = &query.message else {
        answer_callback(
            ctx,
            &query.id,
            "Setup message is no longer available.",
            true,
        )
        .await?;
        return Ok(());
    };

    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let sess_key = setup_session_key(chat_id, query.from.id);

    let Some(record) = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await? else {
        answer_callback(
            ctx,
            &query.id,
            "Setup session expired or belongs to another user. Run /newplan to start.",
            true,
        )
        .await?;
        return Ok(());
    };

    if record.flow != FLOW_NEWPLAN {
        answer_callback(ctx, &query.id, "No active /newplan session found.", true).await?;
        return Ok(());
    }

    let mut state: NewPlanSession = serde_json::from_str(&record.state_json)?;

    match (key, state.step) {
        ("cad", NewPlanStep::Cadence) => {
            let Some(cadence) = parse_cadence_value(value) else {
                answer_callback(ctx, &query.id, "Unsupported cadence option.", true).await?;
                return Ok(());
            };

            state.cadence = Some(value.to_owned());
            state.step = NewPlanStep::AnchorDay;
            save_newplan_session(ctx, &sess_key, &state).await?;

            answer_callback(
                ctx,
                &query.id,
                &format!("Cadence: {}", cadence_label(cadence)),
                false,
            )
            .await?;

            let mention = user_mention(query.from.id, &query.from.display_name());
            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: format!(
                        "<b>New Plan (4/7)</b>\nCadence: <b>{}</b>\n{mention}, reply to this message with the billing day of the month (<code>1</code>–<code>31</code>).",
                        cadence_label(cadence)
                    ),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(force_reply()),
                    ephemeral: None,
                })
                .await?;
        }
        ("seat", NewPlanStep::HostSeat) => {
            let host_participates = match value {
                "yes" => true,
                "no" => false,
                _ => {
                    answer_callback(ctx, &query.id, "Invalid host seat selection.", true).await?;
                    return Ok(());
                }
            };

            state.host_participates = Some(host_participates);
            state.step = NewPlanStep::Rounding;
            save_newplan_session(ctx, &sess_key, &state).await?;

            let seat_label = if host_participates {
                "Host shares a seat"
            } else {
                "Host collects only"
            };
            answer_callback(ctx, &query.id, seat_label, false).await?;

            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: format!(
                        "<b>New Plan (6/7)</b>\nSeat mode: <b>{seat_label}</b>\nChoose how fractional cents are rounded:"
                    ),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(ReplyMarkup::InlineKeyboard(rounding_keyboard())),
                    ephemeral: None,
                })
                .await?;
        }
        ("rnd", NewPlanStep::Rounding) => {
            let Some(rounding_mode) = parse_rounding_value(value) else {
                answer_callback(ctx, &query.id, "Invalid rounding mode.", true).await?;
                return Ok(());
            };

            state.rounding_mode = Some(value.to_owned());
            state.step = NewPlanStep::Proxy;
            save_newplan_session(ctx, &sess_key, &state).await?;

            let rounding_label = match rounding_mode {
                RoundingMode::HostSafeCeil => "Host-safe round up",
                RoundingMode::FairRotation => "Fair rotation",
            };
            answer_callback(ctx, &query.id, rounding_label, false).await?;

            let mention = user_mention(query.from.id, &query.from.display_name());
            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: format!(
                        "<b>New Plan (7/7)</b>\nRounding: <b>{rounding_label}</b>\n{mention}, reply with your PayNow SG mobile number (e.g., <code>91234567</code>) or UEN. Cenvy will delete your message immediately and store it encrypted."
                    ),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(force_reply()),
                    ephemeral: None,
                })
                .await?;
        }
        _ => {
            answer_callback(
                ctx,
                &query.id,
                "That button is from an earlier step. Please follow the latest prompt.",
                true,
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
    let Some(msg) = &query.message else {
        answer_callback(ctx, &query.id, "Edit message is no longer available.", true).await?;
        return Ok(());
    };

    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let caller_id = query.from.id.to_string();

    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        answer_callback(ctx, &query.id, "Plan not found.", true).await?;
        return Ok(());
    };

    if plan_record.plan.host_user_id != caller_id || plan_record.plan.chat_id != chat_id_str {
        answer_callback(
            ctx,
            &query.id,
            "Only the plan host can edit this plan.",
            true,
        )
        .await?;
        return Ok(());
    }

    if plan_record.plan.status == PlanStatus::Archived {
        let sess_key = setup_session_key(chat_id, query.from.id);
        if let Some(sess) = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await?
            && sess.flow == FLOW_EDITPLAN
        {
            ctx.repo.delete_setup_session(&sess_key).await?;
        }
        answer_callback(ctx, &query.id, "Archived plans cannot be edited.", true).await?;
        return Ok(());
    }

    match field {
        "price" => {
            let sess_key = setup_session_key(chat_id, query.from.id);
            let state_json = serde_json::to_string(&EditPlanSession {
                plan_id: plan_id.to_owned(),
            })?;
            let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
            ctx.repo
                .save_setup_session(&sess_key, FLOW_EDITPLAN, &state_json, &expires_at)
                .await?;

            answer_callback(ctx, &query.id, "Reply with the new total in SGD.", false).await?;

            let mention = user_mention(query.from.id, &query.from.display_name());
            ctx.api
                .send_message(SendMessageRequest {
                    chat_id: Some(chat_id_str),
                    text: format!(
                        "<b>Edit Plan Price</b>\n{mention}, reply with the new total in SGD for <b>{}</b> (current: <b>{}</b>). Send /cancel to abort.",
                        escape_html(&plan_record.plan.name),
                        format_sgd_u64(plan_record.plan.total_cents)
                    ),
                    parse_mode: Some("HTML"),
                    reply_to_message_id: None,
                    reply_markup: Some(force_reply()),
                    ephemeral: None,
                })
                .await?;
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
            answer_callback(ctx, &query.id, "Plan paused.", false).await?;

            let mut updated = plan_record;
            updated.plan.status = PlanStatus::Paused;
            let text = format!(
                "⏸ Plan <b>{}</b> is now paused.",
                escape_html(&updated.plan.name)
            );
            let kb = build_edit_plan_keyboard(&[updated]);
            edit_or_send(ctx, &chat_id_str, msg.message_id, text, Some(kb)).await?;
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
            answer_callback(ctx, &query.id, "Plan resumed.", false).await?;

            let mut updated = plan_record;
            updated.plan.status = PlanStatus::Active;
            updated.plan.next_bill_date = next_bill_date;
            let text = format!(
                "▶️ Plan <b>{}</b> is active again. Next bill date: <code>{next_bill_date}</code>.",
                escape_html(&updated.plan.name)
            );
            let kb = build_edit_plan_keyboard(&[updated]);
            edit_or_send(ctx, &chat_id_str, msg.message_id, text, Some(kb)).await?;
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
            answer_callback(ctx, &query.id, "Plan archived.", false).await?;

            let text = format!(
                "🗄 Plan <b>{}</b> has been archived.",
                escape_html(&plan_record.plan.name)
            );
            edit_or_send(ctx, &chat_id_str, msg.message_id, text, None).await?;
        }
        _ => {
            answer_callback(ctx, &query.id, "Unknown edit action.", true).await?;
        }
    }

    Ok(())
}

pub(crate) fn build_edit_plan_keyboard(plans: &[PlanRecord]) -> InlineKeyboardMarkup {
    let multi = plans.len() > 1;
    let mut rows = Vec::with_capacity(plans.len());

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

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

async fn edit_or_send<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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

async fn answer_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    callback_query_id: &str,
    text: &str,
    show_alert: bool,
) -> Result<(), BotError> {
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

    InlineKeyboardMarkup {
        inline_keyboard: vec![row1, row2],
    }
}

fn host_seat_keyboard() -> InlineKeyboardMarkup {
    let mut rows = Vec::new();
    if let Some(btn) = callback_button(
        "Host shares a seat",
        &CallbackAction::Setup {
            key: "seat".to_string(),
            value: "yes".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    if let Some(btn) = callback_button(
        "Host collects only",
        &CallbackAction::Setup {
            key: "seat".to_string(),
            value: "no".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn rounding_keyboard() -> InlineKeyboardMarkup {
    let mut rows = Vec::new();
    if let Some(btn) = callback_button(
        "Host-safe round up",
        &CallbackAction::Setup {
            key: "rnd".to_string(),
            value: "ceil".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    if let Some(btn) = callback_button(
        "Fair rotation",
        &CallbackAction::Setup {
            key: "rnd".to_string(),
            value: "fair".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn new_plan_card_keyboard(plan_id: &str, chat_id: i64, bot_username: &str) -> InlineKeyboardMarkup {
    let mut row1 = Vec::new();
    if let Some(btn) = callback_button(
        "🙋 Join Plan",
        &CallbackAction::Join {
            plan_id: plan_id.to_owned(),
        },
    ) {
        row1.push(btn);
    }
    if let Some(btn) = callback_button(
        "💳 My PayNow QR",
        &CallbackAction::Qr {
            plan_id: plan_id.to_owned(),
        },
    ) {
        row1.push(btn);
    }

    let dm_row = vec![InlineKeyboardButton::url(
        "🔔 Enable DM Reminders",
        format!("https://t.me/{bot_username}?start=dm_{chat_id}"),
    )];

    let mut rows = Vec::new();
    if !row1.is_empty() {
        rows.push(row1);
    }
    rows.push(dm_row);

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

fn format_new_plan_card(record: &PlanRecord) -> String {
    let seat_desc = if record.plan.host_participates {
        "Host shares a seat"
    } else {
        "Host collects only"
    };
    let rounding_desc = match record.plan.rounding_mode {
        RoundingMode::HostSafeCeil => "Host-safe round up",
        RoundingMode::FairRotation => "Fair rotation",
    };

    format!(
        "✅ Plan created: <b>{}</b>\n\
         Total: <b>{}</b> ({})\n\
         Billing day: Day {} • Next bill: <code>{}</code>\n\
         PayNow: <code>{}</code>\n\
         Split: {} • Rounding: {}\n\n\
         Tap <b>Join Plan</b> below to opt into this split!",
        escape_html(&record.plan.name),
        format_sgd_u64(record.plan.total_cents),
        cadence_label(record.plan.cadence),
        record.plan.anchor_day,
        record.plan.next_bill_date,
        escape_html(&record.paynow_proxy_mask),
        seat_desc,
        rounding_desc
    )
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

fn cadence_label(cadence: Cadence) -> &'static str {
    match cadence {
        Cadence::Monthly => "Monthly",
        Cadence::Quarterly => "Quarterly",
        Cadence::Semiannual => "Half-Yearly",
        Cadence::Yearly => "Yearly",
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

fn user_mention(user_id: i64, display_name: &str) -> String {
    format!(
        r#"<a href="tg://user?id={user_id}">{}</a>"#,
        escape_html(display_name)
    )
}

fn format_sgd_u64(cents: u64) -> String {
    match i64::try_from(cents) {
        Ok(v) => format_sgd(v),
        Err(_) => {
            let dollars = cents / 100;
            let rem = cents % 100;
            format!("S${dollars}.{rem:02}")
        }
    }
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
