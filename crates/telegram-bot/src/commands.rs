use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{
    CycleDebitRequest, LedgerEntry, LedgerEntryKind, MemberStatus, Plan, PlanMember, PlanStatus,
    advance_cycle_date, build_cycle_debits, compute_member_balances, preview_member_share_cents,
};
use storage::{ForgetResult, PlanPatch, PlanRecord, RecordCycleInput, SqlExecutor};

use crate::callbacks::CallbackAction;
use crate::callbacks_handler::{MemberQrOutcome, build_member_qr_artifact, prepare_member_qr};
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::edit_flow::{
    build_edit_plan_keyboard, build_single_plan_edit_keyboard, render_edit_plan_menu,
};
use crate::formatting::{
    MemberBalanceDisplay, PlanStatusSummary, cadence_label, escape_html, format_billing_card,
    format_sgd, format_sgd_abs, format_sgd_u64, format_status_text,
    format_user_mention_with_username, parse_sgd_to_cents, truncate_label,
};
use crate::members::{FLOW_ADD_MEMBER, handle_addmember_command};
use crate::router::upsert_sender;
use crate::scheduler::{billing_card_keyboard, enqueue_dm_billing_card};
use crate::setup_flow::{callback_button, edit_or_send, setup_session_key, start_new_plan_flow};
use crate::telegram_api::{
    EditMessageTextRequest, EphemeralMessageParameters, InlineKeyboardButton, InlineKeyboardMarkup,
    LinkPreviewOptions, ReplyKeyboardRemove, ReplyMarkup, SendDocumentRequest, SendMessageRequest,
    SendPhotoRequest, TelegramApi, TelegramMessage, TelegramUser, telegram_share_url,
};

const MAX_SYNC_BILLNOW_DM_PHOTOS: usize = 10;
const MAX_STATUS_PLANS: usize = 8;
const MAX_STATUS_HTML_CHARS: usize = 4_000;

pub(crate) fn count_active_slots(plan: &Plan, members: &[PlanMember]) -> u64 {
    let unique_billable: BTreeSet<&str> = members
        .iter()
        .filter(|m| {
            m.plan_id == plan.id
                && m.status == MemberStatus::Active
                && m.user_id != plan.host_user_id
        })
        .map(|m| m.user_id.as_str())
        .collect();
    (unique_billable.len() as u64).saturating_add(u64::from(plan.host_participates))
}

pub(crate) fn plan_location_label(record: &PlanRecord, has_dm_members: bool) -> String {
    if !record.plan.chat_id.starts_with('-') {
        return "DM only".to_string();
    }
    let title = record
        .chat_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (title, has_dm_members) {
        (Some(t), true) => format!("{t} + DM"),
        (None, true) => "Group + DM".to_string(),
        (Some(t), false) => t.to_string(),
        (None, false) => "Group".to_string(),
    }
}

pub(crate) async fn plan_has_dm_members<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan: &Plan,
    members: &[PlanMember],
) -> Result<bool, BotError> {
    if !plan.chat_id.starts_with('-') {
        return Ok(false);
    }
    let non_host_ids: Vec<&str> = members
        .iter()
        .filter(|m| m.status != MemberStatus::Removed && m.user_id != plan.host_user_id)
        .map(|m| m.user_id.as_str())
        .collect();
    if non_host_ids.is_empty() {
        return Ok(false);
    }
    let users = ctx.repo.get_users_by_ids(&non_host_ids).await?;
    Ok(users.values().any(|u| u.dm_enabled))
}

/// Parses a Telegram slash command, stripping an optional `@bot_username` suffix.
///
/// Returns `None` if `text` does not start with `/` or targets a different bot username.
pub fn parse_command<'a>(text: &'a str, bot_username: &str) -> Option<(&'a str, &'a str)> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let (token, rest) = match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim()),
        None => (trimmed, ""),
    };

    let cmd = match token.split_once('@') {
        Some((base, target)) => {
            if !bot_username.is_empty() && !target.eq_ignore_ascii_case(bot_username) {
                return None;
            }
            base
        }
        None => token,
    };

    if cmd.len() <= 1 {
        return None;
    }

    Some((cmd, rest))
}

pub(crate) fn is_recognized_command(text: &str, bot_username: &str) -> bool {
    parse_command(text, bot_username).is_some_and(|(raw_cmd, _)| {
        matches!(
            raw_cmd.to_ascii_lowercase().as_str(),
            "/start"
                | "/newplan"
                | "/billnow"
                | "/status"
                | "/addmember"
                | "/credit"
                | "/editplan"
                | "/snooze"
                | "/export"
                | "/forget"
                | "/cancel"
                | "/help"
        )
    })
}

/// Dispatches supported Telegram slash commands.
///
/// Returns `Ok(true)` if the message matched a known command for this bot, or `Ok(false)` otherwise.
pub async fn handle_command<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<bool, BotError> {
    let Some(text) = msg.text.as_deref() else {
        return Ok(false);
    };

    let Some((raw_cmd, args)) = parse_command(text, ctx.bot_username) else {
        return Ok(false);
    };

    let cmd = raw_cmd.to_ascii_lowercase();
    let is_known = matches!(
        cmd.as_str(),
        "/start"
            | "/newplan"
            | "/billnow"
            | "/status"
            | "/addmember"
            | "/credit"
            | "/editplan"
            | "/snooze"
            | "/export"
            | "/forget"
            | "/cancel"
            | "/help"
    );
    if !is_known {
        return Ok(false);
    }

    // PDPA minimization: never upsert on `/forget`, and let private `/start` perform its own opt-in upsert.
    if cmd != "/forget"
        && !(cmd == "/start" && msg.chat.chat_type == "private")
        && let Some(from) = &msg.from
    {
        upsert_sender(ctx, from).await?;
    }

    match cmd.as_str() {
        "/start" => handle_start(ctx, msg, args).await?,
        "/newplan" => handle_newplan(ctx, msg).await?,
        "/billnow" => handle_billnow(ctx, msg, args).await?,
        "/status" => handle_status(ctx, msg).await?,
        "/addmember" => handle_addmember_command(ctx, msg, args).await?,
        "/credit" => handle_credit(ctx, msg, args).await?,
        "/editplan" => handle_editplan(ctx, msg).await?,
        "/snooze" => handle_snooze(ctx, msg).await?,
        "/export" => handle_export(ctx, msg).await?,
        "/forget" => handle_forget(ctx, msg).await?,
        "/cancel" => handle_cancel(ctx, msg).await?,
        "/help" => handle_help(ctx, msg).await?,
        _ => return Ok(false),
    }

    Ok(true)
}

async fn handle_start<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    payload: &str,
) -> Result<(), BotError> {
    let chat_id_str = msg.chat.id.to_string();

    if msg.chat.chat_type != "private" {
        let kb = start_navigation_keyboard(false);
        send_private_reply(
            ctx,
            msg.chat.id,
            false,
            msg.from.as_ref().map(|u| u.id),
            "👋 <b>Cenvy</b> — Split recurring bills with PayNow.",
            Some(msg.message_id),
            Some(ReplyMarkup::InlineKeyboard(kb)),
            true,
        )
        .await?;
        return Ok(());
    }

    let Some(from) = &msg.from else {
        return Ok(());
    };
    let user_id_str = from.id.to_string();
    ctx.repo
        .upsert_user(
            &user_id_str,
            &from.display_name(),
            from.username.as_deref(),
            Some(true),
            Some(ctx.now_iso),
            ctx.now_iso,
        )
        .await?;

    if let Some(plan_id) = payload.strip_prefix("join_") {
        return handle_start_join_deeplink(ctx, &chat_id_str, from, &user_id_str, plan_id).await;
    }

    if let Some(plan_id) = payload.strip_prefix("qr_") {
        return handle_start_qr_deeplink(ctx, &chat_id_str, from, &user_id_str, plan_id).await;
    }

    if payload.starts_with("dm_") {
        send_html(
            ctx,
            &chat_id_str,
            "🔔 DM reminders ON. You'll get private PayNow QRs and reminders here.",
            None,
            None,
        )
        .await?;
        return Ok(());
    }

    let kb = start_navigation_keyboard(true);
    send_html(
        ctx,
        &chat_id_str,
        "👋 <b>Cenvy</b>\nSplit recurring bills with PayNow — in DM or a group.\n\nDM reminders: ON. We store your Telegram ID, name, balances &amp; encrypted PayNow. Use /forget to erase.",
        None,
        Some(ReplyMarkup::InlineKeyboard(kb)),
    )
    .await?;

    Ok(())
}

fn start_navigation_keyboard(is_private: bool) -> InlineKeyboardMarkup {
    let mut row1 = Vec::new();
    if let Some(btn) = callback_button(
        "➕ New Plan",
        &CallbackAction::Nav {
            target: "new".to_string(),
        },
    ) {
        row1.push(btn);
    }
    let plans_label = if is_private {
        "📊 My Plans"
    } else {
        "📊 Balances"
    };
    if let Some(btn) = callback_button(
        plans_label,
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ) {
        row1.push(btn);
    }

    let mut rows = Vec::new();
    if !row1.is_empty() {
        rows.push(row1);
    }
    if let Some(btn) = callback_button(
        "❓ Help",
        &CallbackAction::Nav {
            target: "help".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

async fn handle_start_join_deeplink<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    dm_chat_id: &str,
    from: &TelegramUser,
    user_id_str: &str,
    plan_id: &str,
) -> Result<(), BotError> {
    if plan_id.is_empty() {
        send_html(ctx, dm_chat_id, "Plan not found.", None, None).await?;
        return Ok(());
    }

    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        send_html(ctx, dm_chat_id, "Plan not found.", None, None).await?;
        return Ok(());
    };

    if plan_record.plan.status == PlanStatus::Archived {
        send_html(ctx, dm_chat_id, "This plan is archived.", None, None).await?;
        return Ok(());
    }

    let escaped_name = escape_html(&plan_record.plan.name);
    if user_id_str == plan_record.plan.host_user_id {
        let kb = invite_keyboard(
            ctx.bot_username,
            &plan_record.plan.id,
            &plan_record.plan.name,
        );
        send_html(
            ctx,
            dm_chat_id,
            &format!("You host <b>{escaped_name}</b>. Share this plan with friends below:"),
            None,
            Some(ReplyMarkup::InlineKeyboard(kb)),
        )
        .await?;
        return Ok(());
    }

    let existing_members = ctx.repo.list_plan_members(plan_id).await?;
    let already_active = existing_members
        .iter()
        .any(|m| m.user_id == user_id_str && m.status == MemberStatus::Active);

    ctx.repo
        .upsert_plan_member(plan_id, user_id_str, MemberStatus::Active, ctx.now_iso)
        .await?;
    if !already_active {
        log_plan_activity(
            ctx,
            plan_id,
            "member_joined",
            Some(user_id_str),
            Some(user_id_str),
            None,
            None,
        )
        .await;
    }

    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let balance_cents = balances.get(user_id_str).copied().unwrap_or(0);

    let balance_note = if balance_cents > 0 {
        format!(
            "\nCurrent balance: owes <b>{}</b>.",
            format_sgd(balance_cents)
        )
    } else if balance_cents < 0 {
        format!(
            "\nCurrent balance: credit <b>{}</b>.",
            format_sgd_abs(balance_cents)
        )
    } else {
        String::new()
    };

    let text = format!(
        "✅ Joined <b>{escaped_name}</b> (<b>{}</b> · {}, next bill <code>{}</code>).{balance_note}\n\
         DM reminders are ON.",
        format_sgd_u64(plan_record.plan.total_cents),
        cadence_label(plan_record.plan.cadence),
        plan_record.plan.next_bill_date,
    );

    let mut rows = Vec::new();
    let mut action_row = Vec::new();
    if let Some(btn) = callback_button(
        "💳 My PayNow QR",
        &CallbackAction::Qr {
            plan_id: plan_record.plan.id.clone(),
        },
    ) {
        action_row.push(btn);
    }
    if let Some(btn) = callback_button(
        "✅ I Paid",
        &CallbackAction::Paid {
            plan_id: plan_record.plan.id.clone(),
        },
    ) {
        action_row.push(btn);
    }
    if !action_row.is_empty() {
        rows.push(action_row);
    }
    if let Some(btn) = callback_button(
        "📊 My Plans",
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ) {
        rows.push(vec![btn]);
    }
    let reply_markup =
        (!rows.is_empty()).then_some(ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup {
            inline_keyboard: rows,
        }));

    send_html(ctx, dm_chat_id, &text, None, reply_markup).await?;

    // Best-effort private DM notification to the host on first join when host has DMs enabled.
    if !already_active
        && matches!(
            ctx.repo.get_user(&plan_record.plan.host_user_id).await,
            Ok(Some(u)) if u.dm_enabled
        )
    {
        let host_notify_text = format!(
            "🙋 <b>{}</b> joined <b>{escaped_name}</b>.",
            escape_html(&from.display_name()),
        );
        if let Err(err) = ctx
            .api
            .send_message(SendMessageRequest {
                chat_id: Some(plan_record.plan.host_user_id.clone()),
                text: host_notify_text,
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: None,
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await
            && err.is_forbidden()
        {
            let _ = ctx
                .repo
                .set_user_dm_enabled(&plan_record.plan.host_user_id, false, ctx.now_iso)
                .await;
        }
    }

    Ok(())
}

async fn handle_start_qr_deeplink<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    dm_chat_id: &str,
    from: &TelegramUser,
    user_id_str: &str,
    plan_id: &str,
) -> Result<(), BotError> {
    if plan_id.is_empty() {
        send_html(ctx, dm_chat_id, "Invalid PayNow QR link.", None, None).await?;
        return Ok(());
    }

    let Some(plan_record) = ctx.repo.get_plan(plan_id).await? else {
        send_html(ctx, dm_chat_id, "Plan not found.", None, None).await?;
        return Ok(());
    };

    let members = ctx.repo.list_plan_members(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;

    let balance_cents = balances.get(user_id_str).copied().unwrap_or(0);
    let is_authorized = user_id_str == plan_record.plan.host_user_id
        || members
            .iter()
            .any(|m| m.user_id == user_id_str && m.status != MemberStatus::Removed)
        || balance_cents != 0;
    if !is_authorized {
        send_html(ctx, dm_chat_id, "Plan not found.", None, None).await?;
        return Ok(());
    }

    if plan_record.plan.status == PlanStatus::Archived && balance_cents <= 0 {
        send_html(ctx, dm_chat_id, "This plan is archived.", None, None).await?;
        return Ok(());
    }

    let payer_name = from.display_name();
    match prepare_member_qr(
        ctx,
        &plan_record,
        &members,
        balance_cents,
        user_id_str,
        Some(payer_name.as_str()),
        None,
    )
    .await?
    {
        MemberQrOutcome::Message(message) => {
            send_html(ctx, dm_chat_id, &escape_html(&message), None, None).await?;
        }
        MemberQrOutcome::Ready(artifact) => {
            ctx.api
                .send_photo(SendPhotoRequest {
                    chat_id: Some(dm_chat_id.to_owned()),
                    photo_png: artifact.photo_png,
                    filename: artifact.filename,
                    caption: Some(artifact.caption),
                    parse_mode: Some("HTML"),
                    reply_markup: artifact.reply_markup,
                    ephemeral: None,
                })
                .await?;
        }
    }

    Ok(())
}

async fn handle_newplan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    start_new_plan_flow(ctx, msg).await
}

/// Result of attempting to bill a plan's current cycle via `/billnow` or the `Bill Now` button.
pub(crate) enum BillNowOutcome {
    NoMembers,
    AlreadyBilled { cycle_key: String },
    Billed { cycle_key: String },
}

async fn handle_billnow<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    args: &str,
) -> Result<(), BotError> {
    let chat_id_str = msg.chat.id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let caller_id_str = caller.id.to_string();

    let plans = if is_private {
        ctx.repo.list_plans_for_user(&caller_id_str).await?
    } else {
        ctx.repo.list_plans_by_chat(&chat_id_str, false).await?
    };
    let active_hosted: Vec<PlanRecord> = plans
        .into_iter()
        .filter(|p| p.plan.status == PlanStatus::Active && p.plan.host_user_id == caller_id_str)
        .collect();

    if active_hosted.is_empty() {
        send_private_reply(
            ctx,
            msg.chat.id,
            is_private,
            Some(caller.id),
            "No active plans you host here. Run /newplan first.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    let plan_filter = args.trim();
    let selected = if !plan_filter.is_empty() {
        let matched = active_hosted
            .iter()
            .find(|p| p.plan.name.eq_ignore_ascii_case(plan_filter));
        let Some(plan_rec) = matched else {
            send_private_reply(
                ctx,
                msg.chat.id,
                is_private,
                Some(caller.id),
                &format!(
                    "No active plan named <b>{}</b> that you host here.",
                    escape_html(plan_filter)
                ),
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
            return Ok(());
        };
        plan_rec
    } else if active_hosted.len() == 1 {
        &active_hosted[0]
    } else {
        let names: Vec<String> = active_hosted
            .iter()
            .map(|p| format!("• <b>{}</b>", escape_html(&p.plan.name)))
            .collect();
        send_private_reply(
            ctx,
            msg.chat.id,
            is_private,
            Some(caller.id),
            &format!(
                "Specify a plan: <code>/billnow &lt;name&gt;</code>\n{}",
                names.join("\n")
            ),
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    };

    if let Some((warn_text, warn_kb)) = check_unfilled_seats_warning(ctx, selected).await? {
        send_private_reply(
            ctx,
            msg.chat.id,
            is_private,
            Some(caller.id),
            &warn_text,
            Some(msg.message_id),
            Some(ReplyMarkup::InlineKeyboard(warn_kb)),
            true,
        )
        .await?;
        return Ok(());
    }

    let reply_to_message_id = (selected.plan.chat_id == chat_id_str).then_some(msg.message_id);
    match execute_billnow_for_plan(ctx, selected, reply_to_message_id).await? {
        BillNowOutcome::NoMembers => {
            let kb = invite_keyboard(ctx.bot_username, &selected.plan.id, &selected.plan.name);
            send_private_reply(
                ctx,
                msg.chat.id,
                is_private,
                Some(caller.id),
                &format!(
                    "No members joined <b>{}</b> yet. Invite friends first:",
                    escape_html(&selected.plan.name),
                ),
                Some(msg.message_id),
                Some(ReplyMarkup::InlineKeyboard(kb)),
                true,
            )
            .await?;
        }
        BillNowOutcome::AlreadyBilled { cycle_key } => {
            send_private_reply(
                ctx,
                msg.chat.id,
                is_private,
                Some(caller.id),
                &format!(
                    "<b>{}</b> is already billed for <code>{}</code>. Use /status.",
                    escape_html(&selected.plan.name),
                    escape_html(&cycle_key),
                ),
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
        }
        BillNowOutcome::Billed { cycle_key } => {
            if is_private && selected.plan.chat_id != chat_id_str {
                send_html(
                    ctx,
                    &chat_id_str,
                    &format!(
                        "✅ Billed <b>{}</b> (<code>{}</code>) and posted to the group.",
                        escape_html(&selected.plan.name),
                        escape_html(&cycle_key),
                    ),
                    Some(msg.message_id),
                    None,
                )
                .await?;
            }
        }
    }

    Ok(())
}

/// Returns an unfilled-seat warning prompt & keyboard when `split_seats` is set and fewer seats
/// are currently filled (while at least 1 active non-host member is enrolled).
pub(crate) async fn check_unfilled_seats_warning<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    selected: &PlanRecord,
) -> Result<Option<(String, InlineKeyboardMarkup)>, BotError> {
    let Some(target) = selected.plan.split_seats else {
        return Ok(None);
    };

    let members = ctx.repo.list_plan_members(&selected.plan.id).await?;
    let active_non_host: u64 = members
        .iter()
        .filter(|m| {
            m.plan_id == selected.plan.id
                && m.status == MemberStatus::Active
                && m.user_id != selected.plan.host_user_id
        })
        .map(|m| m.user_id.as_str())
        .collect::<BTreeSet<_>>()
        .len() as u64;
    let active_slots = active_non_host.saturating_add(u64::from(selected.plan.host_participates));

    if active_non_host == 0 || active_slots >= u64::from(target) {
        return Ok(None);
    }

    let share = preview_member_share_cents(&selected.plan, &members)
        .map(format_sgd_u64)
        .unwrap_or_else(|| "S$0.00".to_string());
    let text = format!(
        "⚠️ Only <b>{active_slots}/{target}</b> seats filled for <b>{}</b>.\nEach joined member will be billed <b>{share}</b> (unfilled seats stay unbilled).",
        escape_html(&selected.plan.name),
    );
    let mut row = Vec::new();
    if let Some(btn) = callback_button(
        "✅ Bill Anyway",
        &CallbackAction::BillNowConfirm {
            plan_id: selected.plan.id.clone(),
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
    let kb = InlineKeyboardMarkup {
        inline_keyboard: if row.is_empty() {
            Vec::new()
        } else {
            vec![row]
        },
    };
    Ok(Some((text, kb)))
}

/// Best-effort edits a group plan's latest billing summary card (`summary_message_id`) so live
/// balances and pending badges stay current after payments are confirmed.
pub(crate) async fn refresh_cycle_summary_card<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
) -> Result<(), BotError> {
    if !plan_record.plan.chat_id.starts_with('-') {
        return Ok(());
    }
    let Some(latest_cycle) = ctx.repo.get_latest_cycle(&plan_record.plan.id).await? else {
        return Ok(());
    };
    let Some(summary_message_id) = latest_cycle.summary_message_id.filter(|&id| id > 0) else {
        return Ok(());
    };

    let (summary_text, summary_kb, _, _, _) =
        build_billing_card_bundle(ctx, plan_record, &latest_cycle.cycle_key).await?;

    let _ = ctx
        .api
        .edit_message_text(EditMessageTextRequest {
            chat_id: plan_record.plan.chat_id.clone(),
            message_id: summary_message_id,
            text: summary_text,
            parse_mode: Some("HTML"),
            reply_markup: Some(summary_kb),
            link_preview_options: Some(LinkPreviewOptions::disabled()),
        })
        .await;

    Ok(())
}

async fn build_billing_card_bundle<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    selected: &PlanRecord,
    cycle_key: &str,
) -> Result<
    (
        String,
        InlineKeyboardMarkup,
        Vec<PlanMember>,
        BTreeMap<String, i64>,
        BTreeMap<String, storage::UserRecord>,
    ),
    BotError,
> {
    let members = ctx.repo.list_plan_members(&selected.plan.id).await?;
    let entries = ctx.repo.list_ledger_entries(&selected.plan.id).await?;
    let balances = compute_member_balances(&entries)?;
    let active_ledger_users: BTreeSet<&str> =
        entries.iter().map(|e| e.member_user_id.as_str()).collect();
    let pending_claims = ctx.repo.list_pending_claims(&selected.plan.id).await?;
    let pending_users: BTreeSet<&str> = pending_claims
        .iter()
        .map(|c| c.member_user_id.as_str())
        .collect();

    let mut seen = BTreeSet::new();
    let mut paused_users = BTreeSet::new();
    let mut user_ids = Vec::new();
    for member in &members {
        if member.status == MemberStatus::Paused {
            paused_users.insert(member.user_id.as_str());
        }
        if member.status != MemberStatus::Removed && seen.insert(member.user_id.clone()) {
            user_ids.push(member.user_id.clone());
        }
    }
    for (uid, &bal) in &balances {
        if bal != 0 && seen.insert(uid.clone()) {
            user_ids.push(uid.clone());
        }
    }
    let uid_refs: Vec<&str> = user_ids.iter().map(String::as_str).collect();
    let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;
    let nicknames = ctx
        .repo
        .list_plan_member_nicknames(&selected.plan.id)
        .await?;

    let owned_rows: Vec<OwnedMemberDisplay> = user_ids
        .into_iter()
        .map(|uid| {
            let user_rec = users_by_id.get(&uid);
            let display_name = nicknames
                .get(&uid)
                .cloned()
                .or_else(|| user_rec.map(|u| u.display_name.clone()))
                .unwrap_or_else(|| format!("User {uid}"));
            let username = user_rec.and_then(|u| u.username.clone());
            let dm_enabled = user_rec.is_some_and(|u| u.dm_enabled);
            let balance_cents = balances.get(&uid).copied().unwrap_or(0);
            let has_pending_claim = pending_users.contains(uid.as_str());
            let has_ledger_activity = active_ledger_users.contains(uid.as_str());
            let is_paused = paused_users.contains(uid.as_str());
            OwnedMemberDisplay {
                user_id: uid,
                display_name,
                username,
                balance_cents,
                has_pending_claim,
                has_ledger_activity,
                dm_enabled,
                is_paused,
            }
        })
        .collect();
    let display_rows: Vec<MemberBalanceDisplay<'_>> = owned_rows
        .iter()
        .map(|row| MemberBalanceDisplay {
            user_id: &row.user_id,
            display_name: &row.display_name,
            username: row.username.as_deref(),
            balance_cents: row.balance_cents,
            has_pending_claim: row.has_pending_claim,
            has_ledger_activity: row.has_ledger_activity,
            dm_enabled: row.dm_enabled,
            is_paused: row.is_paused,
        })
        .collect();

    let summary_text = format_billing_card(
        &selected.plan.name,
        cycle_key,
        selected.plan.total_cents,
        &selected.paynow_proxy_mask,
        &display_rows,
    );
    let summary_kb =
        billing_card_keyboard(&selected.plan.id, &selected.plan.chat_id, ctx.bot_username);

    Ok((summary_text, summary_kb, members, balances, users_by_id))
}

/// Shared billing execution used by both `/billnow` and the `Bill Now` inline button.
///
/// Sends saveable PayNow QRs to billed DM-enabled members and posts the global billing summary
/// card to the plan's chat.
pub(crate) async fn execute_billnow_for_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    selected: &PlanRecord,
    reply_to_message_id: Option<i64>,
) -> Result<BillNowOutcome, BotError> {
    let today_sgt = ctx.today_sgt();
    let cycle_key = today_sgt.cycle_key();
    let cycle_id = ctx.ids.next_id("cyc");
    let cycle_index = selected.plan.cycle_count;

    let members = ctx.repo.list_plan_members(&selected.plan.id).await?;
    let debits = build_cycle_debits(
        &CycleDebitRequest {
            plan: &selected.plan,
            members: &members,
            cycle_id: &cycle_id,
            cycle_key: &cycle_key,
            cycle_index,
            created_at: ctx.now_iso,
        },
        |_| ctx.ids.next_id("led"),
    )?;

    if debits.is_empty() {
        return Ok(BillNowOutcome::NoMembers);
    }

    let mut next_bill_date = selected.plan.next_bill_date;
    if next_bill_date >= today_sgt {
        if next_bill_date.cycle_key() == cycle_key {
            next_bill_date = advance_cycle_date(
                selected.plan.anchor_day,
                next_bill_date,
                selected.plan.cadence,
            )?;
        }
    } else {
        while next_bill_date <= today_sgt {
            next_bill_date = advance_cycle_date(
                selected.plan.anchor_day,
                next_bill_date,
                selected.plan.cadence,
            )?;
        }
    }

    let billed_member_ids: Vec<String> = debits.iter().map(|d| d.member_user_id.clone()).collect();

    let created = ctx
        .repo
        .record_cycle_with_debits(&RecordCycleInput {
            cycle_id: cycle_id.clone(),
            plan_id: selected.plan.id.clone(),
            cycle_key: cycle_key.clone(),
            due_date: today_sgt,
            total_cents: selected.plan.total_cents,
            cycle_index,
            next_bill_date,
            debits,
            now_iso: ctx.now_iso.to_owned(),
        })
        .await?;

    if !created {
        return Ok(BillNowOutcome::AlreadyBilled { cycle_key });
    }

    log_plan_activity(
        ctx,
        &selected.plan.id,
        "cycle_billed",
        Some(&selected.plan.host_user_id),
        None,
        i64::try_from(selected.plan.total_cents).ok(),
        Some(cycle_key.clone()),
    )
    .await;

    let (summary_text, summary_kb, members, balances, users_by_id) =
        build_billing_card_bundle(ctx, selected, &cycle_key).await?;

    // Post the summary card FIRST (before member DMs) so the group/host always gets confirmation
    // even under tight Workers subrequest budgets.
    let sent = send_html(
        ctx,
        &selected.plan.chat_id,
        &summary_text,
        reply_to_message_id,
        Some(ReplyMarkup::InlineKeyboard(summary_kb)),
    )
    .await?;

    if selected.plan.chat_id.starts_with('-') && sent.message_id > 0 {
        ctx.repo
            .set_cycle_summary_message_id(&cycle_id, sent.message_id)
            .await?;
    }

    // Send saveable PayNow QR PNG directly to up to MAX_SYNC_BILLNOW_DM_PHOTOS billed DM-enabled
    // members, and enqueue outbox DM billing cards for any overflow beyond the sync cap.
    let decrypted_proxy = if selected.paynow_proxy_mask != "REDACTED" {
        ctx.repo.get_decrypted_plan_proxy(&selected.plan.id).await?
    } else {
        None
    };

    if let Some(proxy) = decrypted_proxy.as_ref() {
        let mut sync_dm_attempts = 0usize;
        for member_uid in &billed_member_ids {
            if member_uid == &selected.plan.host_user_id || member_uid == &selected.plan.chat_id {
                continue;
            }
            let bal = balances.get(member_uid).copied().unwrap_or(0);
            if bal <= 0 {
                continue;
            }
            let dm_enabled = users_by_id.get(member_uid).is_some_and(|u| u.dm_enabled);
            if !dm_enabled {
                continue;
            }

            if sync_dm_attempts < MAX_SYNC_BILLNOW_DM_PHOTOS {
                sync_dm_attempts += 1;
                let payer_name = users_by_id.get(member_uid).map(|u| u.display_name.as_str());
                if let Ok(artifact) = build_member_qr_artifact(
                    selected,
                    &members,
                    proxy,
                    bal,
                    member_uid,
                    payer_name,
                    today_sgt,
                    Some(&cycle_key),
                    None,
                ) {
                    match ctx
                        .api
                        .send_photo(SendPhotoRequest {
                            chat_id: Some(member_uid.clone()),
                            photo_png: artifact.photo_png,
                            filename: artifact.filename,
                            caption: Some(artifact.caption),
                            parse_mode: Some("HTML"),
                            reply_markup: artifact.reply_markup,
                            ephemeral: None,
                        })
                        .await
                    {
                        Ok(_) => {}
                        Err(err) if err.is_forbidden() => {
                            let _ = ctx
                                .repo
                                .set_user_dm_enabled(member_uid, false, ctx.now_iso)
                                .await;
                        }
                        Err(_) => {}
                    }
                }
            } else {
                enqueue_dm_billing_card(
                    ctx,
                    &selected.plan.id,
                    &selected.plan.name,
                    &selected.paynow_proxy_mask,
                    &cycle_key,
                    member_uid,
                    bal,
                )
                .await?;
            }
        }
    }

    Ok(BillNowOutcome::Billed { cycle_key })
}

struct OwnedMemberDisplay {
    user_id: String,
    display_name: String,
    username: Option<String>,
    balance_cents: i64,
    has_pending_claim: bool,
    has_ledger_activity: bool,
    dm_enabled: bool,
    is_paused: bool,
}

struct PlanStatusInputs {
    user_ids: Vec<String>,
    non_host_member_ids: Vec<String>,
    nicknames: BTreeMap<String, String>,
    paused_users: BTreeSet<String>,
    balances: BTreeMap<String, i64>,
    active_ledger_users: BTreeSet<String>,
    pending_users: BTreeSet<String>,
    pending_count: usize,
    caller_balance_cents: i64,
    caller_pending_claim_id: Option<String>,
    per_person_cents: Option<u64>,
    active_slots: u64,
    latest_cycle_key: Option<String>,
    latest_cycle_billed_ids: Vec<String>,
    is_dm_plan_non_host: bool,
}

struct PlanKeyboardMeta {
    pending_count: usize,
    caller_balance_cents: i64,
    caller_pending_claim_id: Option<String>,
}

async fn handle_status<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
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
    )
    .await
}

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

    if plans.is_empty() {
        let empty_kb = callback_button(
            "➕ New Plan",
            &CallbackAction::Nav {
                target: "new".to_string(),
            },
        )
        .map(|btn| InlineKeyboardMarkup {
            inline_keyboard: vec![vec![btn]],
        });
        if let Some(mid) = edit_message_id.filter(|_| is_private) {
            edit_or_send(
                ctx,
                &chat_id_str,
                mid,
                "No active plans yet.".to_string(),
                empty_kb,
            )
            .await?;
        } else {
            send_private_reply_for_callback(
                ctx,
                chat_id,
                is_private,
                caller_user_id,
                callback_query_id,
                "No active plans yet.",
                reply_to_message_id,
                empty_kb.map(ReplyMarkup::InlineKeyboard),
                true,
            )
            .await?;
        }
        return Ok(());
    }

    // Lazily refresh stored group title when viewing a group chat with an updated title.
    if !is_private && let Some(live_title) = chat_title.map(str::trim).filter(|s| !s.is_empty()) {
        for plan_rec in &mut plans {
            if plan_rec.plan.chat_id == chat_id_str
                && plan_rec.chat_title.as_deref() != Some(live_title)
                && ctx
                    .repo
                    .update_plan(
                        &plan_rec.plan.id,
                        &PlanPatch {
                            chat_title: Some(live_title.to_owned()),
                            ..PlanPatch::default()
                        },
                        ctx.now_iso,
                    )
                    .await
                    .is_ok()
            {
                plan_rec.chat_title = Some(live_title.to_owned());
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
        let entries = ctx.repo.list_ledger_entries(&plan_rec.plan.id).await?;
        let balances = compute_member_balances(&entries)?;
        let caller_balance_cents = caller_id_str
            .as_deref()
            .and_then(|cid| balances.get(cid).copied())
            .unwrap_or(0);
        let active_ledger_users: BTreeSet<String> =
            entries.iter().map(|e| e.member_user_id.clone()).collect();
        let pending_claims = ctx.repo.list_pending_claims(&plan_rec.plan.id).await?;
        let pending_count = pending_claims.len();
        let caller_pending_claim_id = caller_id_str.as_deref().and_then(|cid| {
            pending_claims
                .iter()
                .find(|c| c.member_user_id == cid)
                .map(|c| c.id.clone())
        });
        let pending_users: BTreeSet<String> = pending_claims
            .into_iter()
            .map(|c| c.member_user_id)
            .collect();

        let is_dm_plan_non_host = !plan_rec.plan.chat_id.starts_with('-')
            && caller_id_str.as_deref() != Some(plan_rec.plan.host_user_id.as_str());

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
            if is_dm_plan_non_host && Some(member.user_id.as_str()) != caller_id_str.as_deref() {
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
            if is_dm_plan_non_host && Some(uid.as_str()) != caller_id_str.as_deref() {
                continue;
            }
            if bal != 0 && seen.insert(uid.clone()) {
                all_user_ids.insert(uid.clone());
                user_ids.push(uid.clone());
            }
        }

        let (latest_cycle_key, latest_cycle_billed_ids) = if is_dm_plan_non_host {
            (None, Vec::new())
        } else if let Some(cycle) = ctx.repo.get_latest_cycle(&plan_rec.plan.id).await? {
            let billed = ctx.repo.list_billed_member_ids_for_cycle(&cycle.id).await?;
            for uid in &billed {
                all_user_ids.insert(uid.clone());
            }
            (Some(cycle.cycle_key), billed)
        } else {
            (None, Vec::new())
        };

        let active_slots = count_active_slots(&plan_rec.plan, &members);
        let per_person_cents = preview_member_share_cents(&plan_rec.plan, &members);

        per_plan_inputs.push(PlanStatusInputs {
            user_ids,
            non_host_member_ids,
            nicknames,
            paused_users,
            balances,
            active_ledger_users,
            pending_users,
            pending_count,
            caller_balance_cents,
            caller_pending_claim_id,
            per_person_cents,
            active_slots,
            latest_cycle_key,
            latest_cycle_billed_ids,
            is_dm_plan_non_host,
        });
    }

    let all_uid_refs: Vec<&str> = all_user_ids.iter().map(String::as_str).collect();
    let users_by_id = ctx.repo.get_users_by_ids(&all_uid_refs).await?;

    let mut owned_members_per_plan: Vec<Vec<OwnedMemberDisplay>> =
        Vec::with_capacity(per_plan_inputs.len());
    let mut location_labels: Vec<String> = Vec::with_capacity(per_plan_inputs.len());
    let mut cycle_summaries: Vec<Option<String>> = Vec::with_capacity(per_plan_inputs.len());
    let mut kb_meta: Vec<PlanKeyboardMeta> = Vec::with_capacity(per_plan_inputs.len());

    for (rec, inputs) in visible_plans.iter().zip(per_plan_inputs.iter()) {
        let has_dm_members = inputs
            .non_host_member_ids
            .iter()
            .any(|uid| users_by_id.get(uid).is_some_and(|u| u.dm_enabled));
        location_labels.push(plan_location_label(rec, has_dm_members));
        let rows: Vec<OwnedMemberDisplay> = inputs
            .user_ids
            .iter()
            .map(|uid| {
                let user_rec = users_by_id.get(uid);
                let display_name = inputs
                    .nicknames
                    .get(uid)
                    .cloned()
                    .or_else(|| user_rec.map(|u| u.display_name.clone()))
                    .unwrap_or_else(|| format!("User {uid}"));
                let username = user_rec.and_then(|u| u.username.clone());
                let dm_enabled = user_rec.is_some_and(|u| u.dm_enabled);
                let balance_cents = inputs.balances.get(uid).copied().unwrap_or(0);
                let has_pending_claim = inputs.pending_users.contains(uid);
                let has_ledger_activity = inputs.active_ledger_users.contains(uid);
                let is_paused = inputs.paused_users.contains(uid);
                OwnedMemberDisplay {
                    user_id: uid.clone(),
                    display_name,
                    username,
                    balance_cents,
                    has_pending_claim,
                    has_ledger_activity,
                    dm_enabled,
                    is_paused,
                }
            })
            .collect();
        owned_members_per_plan.push(rows);

        let cycle_summary = if inputs.is_dm_plan_non_host {
            None
        } else if let Some(cycle_key) = &inputs.latest_cycle_key {
            let total = inputs.latest_cycle_billed_ids.len();
            if total > 0 {
                Some(format!("{cycle_key} ({total} billed)"))
            } else {
                None
            }
        } else {
            None
        };
        cycle_summaries.push(cycle_summary);

        kb_meta.push(PlanKeyboardMeta {
            pending_count: inputs.pending_count,
            caller_balance_cents: inputs.caller_balance_cents,
            caller_pending_claim_id: inputs.caller_pending_claim_id.clone(),
        });
    }

    let borrowed_rows: Vec<Vec<MemberBalanceDisplay<'_>>> = owned_members_per_plan
        .iter()
        .map(|rows| {
            rows.iter()
                .map(|row| MemberBalanceDisplay {
                    user_id: &row.user_id,
                    display_name: &row.display_name,
                    username: row.username.as_deref(),
                    balance_cents: row.balance_cents,
                    has_pending_claim: row.has_pending_claim,
                    has_ledger_activity: row.has_ledger_activity,
                    dm_enabled: row.dm_enabled,
                    is_paused: row.is_paused,
                })
                .collect()
        })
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
                host_user_id: is_host.then_some(rec.plan.host_user_id.as_str()),
                members: &borrowed_rows[idx],
            }
        })
        .collect();

    let mut render_count = visible_plans.len();
    let text = loop {
        let mut candidate = format_status_text(&summaries[..render_count]);
        if total_plans > render_count {
            let remaining = total_plans - render_count;
            candidate.push_str(&format!("\n\n<i>…and {remaining} more plan(s).</i>"));
        }
        if render_count <= 1 || candidate.chars().count() <= MAX_STATUS_HTML_CHARS {
            break candidate;
        }
        render_count -= 1;
    };

    let keyboard = status_keyboard(
        &visible_plans[..render_count],
        &kb_meta[..render_count],
        chat_id,
        is_private,
        caller_id_str.as_deref(),
        ctx.bot_username,
    );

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

fn status_keyboard(
    plans: &[PlanRecord],
    meta: &[PlanKeyboardMeta],
    chat_id: i64,
    is_private: bool,
    caller_user_id: Option<&str>,
    bot_username: &str,
) -> InlineKeyboardMarkup {
    let multi = plans.len() > 1;
    let mut rows = Vec::new();

    for (rec, info) in plans.iter().zip(meta.iter()) {
        let is_host = caller_user_id == Some(rec.plan.host_user_id.as_str());
        let plan_id = &rec.plan.id;

        if is_host && rec.plan.status != PlanStatus::Archived {
            // Row 1: PayNow QR / Preview QR + Bill Now (if Active)
            let mut row1 = Vec::new();
            let qr_label = if multi {
                let short = truncate_label(&rec.plan.name, 14);
                format!("💳 QR: {short}")
            } else if info.caller_balance_cents > 0 {
                "💳 PayNow QR".to_string()
            } else {
                "💳 Preview QR".to_string()
            };
            if let Some(btn) = callback_button(
                qr_label,
                &CallbackAction::Qr {
                    plan_id: plan_id.clone(),
                },
            ) {
                row1.push(btn);
            }
            if rec.plan.status == PlanStatus::Active
                && let Some(btn) = callback_button(
                    "🧾 Bill Now",
                    &CallbackAction::BillNow {
                        plan_id: plan_id.clone(),
                    },
                )
            {
                row1.push(btn);
            }
            if !row1.is_empty() {
                rows.push(row1);
            }

            // Row 2: Members + Manage
            let mut row2 = Vec::new();
            if let Some(btn) = callback_button(
                "👥 Members",
                &CallbackAction::MemberAction {
                    plan_id: plan_id.clone(),
                    action: "list".to_string(),
                    user_id: "0".to_string(),
                },
            ) {
                row2.push(btn);
            }
            if let Some(btn) = callback_button(
                "⚙️ Manage",
                &CallbackAction::Edit {
                    plan_id: plan_id.clone(),
                    field: "menu".to_string(),
                },
            ) {
                row2.push(btn);
            }
            if !row2.is_empty() {
                rows.push(row2);
            }

            // Row 3 (conditional): Pending (N)
            if info.pending_count > 0
                && let Some(btn) = callback_button(
                    format!("📋 Pending ({})", info.pending_count),
                    &CallbackAction::PendingClaims {
                        plan_id: plan_id.clone(),
                    },
                )
            {
                rows.push(vec![btn]);
            }
        } else if is_host {
            // Archived host fallback
            if let Some(btn) = callback_button(
                "💳 Preview QR",
                &CallbackAction::Qr {
                    plan_id: plan_id.clone(),
                },
            ) {
                rows.push(vec![btn]);
            }
        } else {
            // Non-host member controls
            let mut row1 = Vec::new();
            if let Some(claim_id) = info.caller_pending_claim_id.as_deref() {
                if let Some(btn) = callback_button(
                    "📸 Attach Proof",
                    &CallbackAction::AttachProof {
                        claim_id: claim_id.to_owned(),
                    },
                ) {
                    row1.push(btn);
                }
                if let Some(btn) = callback_button(
                    "↩️ Cancel Claim",
                    &CallbackAction::CancelClaim {
                        claim_id: claim_id.to_owned(),
                    },
                ) {
                    row1.push(btn);
                }
            } else {
                let (qr_label, paid_label) = if multi {
                    let short = truncate_label(&rec.plan.name, 14);
                    (format!("💳 QR: {short}"), format!("✅ Paid: {short}"))
                } else {
                    ("💳 PayNow QR".to_string(), "✅ I Paid".to_string())
                };
                if let Some(btn) = callback_button(
                    qr_label,
                    &CallbackAction::Qr {
                        plan_id: plan_id.clone(),
                    },
                ) {
                    row1.push(btn);
                }
                if let Some(btn) = callback_button(
                    paid_label,
                    &CallbackAction::Paid {
                        plan_id: plan_id.clone(),
                    },
                ) {
                    row1.push(btn);
                }
            }
            if !row1.is_empty() {
                rows.push(row1);
            }

            let mut row2 = Vec::new();
            if let Some(btn) = callback_button(
                "😴 Snooze",
                &CallbackAction::Snooze {
                    plan_id: plan_id.clone(),
                },
            ) {
                row2.push(btn);
            }
            if let Some(btn) = callback_button(
                "🚪 Leave",
                &CallbackAction::LeavePlan {
                    plan_id: plan_id.clone(),
                },
            ) {
                row2.push(btn);
            }
            if !row2.is_empty() {
                rows.push(row2);
            }
        }
    }

    let mut bottom_row = Vec::new();
    if let Some(btn) = callback_button(
        "➕ New Plan",
        &CallbackAction::Nav {
            target: "new".to_string(),
        },
    ) {
        bottom_row.push(btn);
    }
    if !is_private {
        bottom_row.push(InlineKeyboardButton::url(
            "🔔 DM On",
            format!("https://t.me/{bot_username}?start=dm_{chat_id}"),
        ));
    }
    if !bottom_row.is_empty() {
        rows.push(bottom_row);
    }

    InlineKeyboardMarkup {
        inline_keyboard: rows,
    }
}

async fn handle_credit<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    args: &str,
) -> Result<(), BotError> {
    let chat_id_str = msg.chat.id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let Some(caller) = &msg.from else {
        return Ok(());
    };

    if is_private {
        send_private_reply(
            ctx,
            msg.chat.id,
            true,
            Some(caller.id),
            "Run /credit in a group chat by replying to a member (e.g. <code>/credit 15.00</code> or <code>/credit 15.00 Family Plan</code>).",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    let Some(target_user) = msg
        .reply_to_message
        .as_deref()
        .and_then(|replied| replied.from.as_ref())
    else {
        send_private_reply(
            ctx,
            msg.chat.id,
            false,
            Some(caller.id),
            "Reply to a member's message with <code>/credit &lt;amt&gt;</code> (e.g. <code>/credit 15.00</code> or <code>/credit 15.00 Family Plan</code>).",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    };

    let (amount_token, plan_filter) = match args.find(char::is_whitespace) {
        Some(idx) => (&args[..idx], args[idx..].trim()),
        None => (args.trim(), ""),
    };

    let Some(amount_cents) = parse_sgd_to_cents(amount_token) else {
        send_private_reply(
            ctx,
            msg.chat.id,
            false,
            Some(caller.id),
            "Invalid amount. Reply to a member with <code>/credit 15.00</code> or <code>/credit 15.00 Family Plan</code>.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    };

    let Ok(amount_i64) = i64::try_from(amount_cents) else {
        send_private_reply(
            ctx,
            msg.chat.id,
            false,
            Some(caller.id),
            "Amount is too large.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    };

    let plans = ctx.repo.list_plans_by_chat(&chat_id_str, false).await?;
    if plans.is_empty() {
        send_private_reply(
            ctx,
            msg.chat.id,
            false,
            Some(caller.id),
            "No plans yet. Run /newplan first.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    let caller_id_str = caller.id.to_string();
    let selected = if !plan_filter.is_empty() {
        let matched = plans
            .iter()
            .find(|p| p.plan.name.eq_ignore_ascii_case(plan_filter));
        let Some(plan_rec) = matched else {
            send_private_reply(
                ctx,
                msg.chat.id,
                false,
                Some(caller.id),
                &format!(
                    "No plan named <b>{}</b> in this chat.",
                    escape_html(plan_filter)
                ),
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
            return Ok(());
        };
        plan_rec
    } else {
        let hosted: Vec<&PlanRecord> = plans
            .iter()
            .filter(|p| p.plan.host_user_id == caller_id_str)
            .collect();
        if hosted.is_empty() {
            send_private_reply(
                ctx,
                msg.chat.id,
                false,
                Some(caller.id),
                "Only the plan host can log credits.",
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
            return Ok(());
        }
        let active_hosted: Vec<&PlanRecord> = hosted
            .iter()
            .copied()
            .filter(|p| p.plan.status == PlanStatus::Active)
            .collect();
        let candidates: Vec<&PlanRecord> = if active_hosted.is_empty() {
            hosted
        } else {
            active_hosted
        };

        if candidates.len() == 1 {
            candidates[0]
        } else {
            let names: Vec<String> = candidates
                .iter()
                .map(|p| format!("• <b>{}</b>", escape_html(&p.plan.name)))
                .collect();
            send_private_reply(
                ctx,
                msg.chat.id,
                false,
                Some(caller.id),
                &format!(
                    "Multiple plans found. Use <code>/credit {} &lt;plan name&gt;</code>:\n{}",
                    escape_html(amount_token),
                    names.join("\n")
                ),
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
            return Ok(());
        }
    };

    if selected.plan.host_user_id != caller_id_str {
        send_private_reply(
            ctx,
            msg.chat.id,
            false,
            Some(caller.id),
            &format!(
                "Only the host can log credits for <b>{}</b>.",
                escape_html(&selected.plan.name)
            ),
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    if target_user.is_bot {
        send_private_reply(
            ctx,
            msg.chat.id,
            false,
            Some(caller.id),
            "You can't credit a bot.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    if target_user.id == caller.id {
        send_private_reply(
            ctx,
            msg.chat.id,
            false,
            Some(caller.id),
            "You can't credit yourself.",
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    let target_id_str = target_user.id.to_string();
    let target_name = target_user.display_name();
    upsert_sender(ctx, target_user).await?;

    let entry = LedgerEntry {
        id: ctx.ids.next_id("led"),
        plan_id: selected.plan.id.clone(),
        cycle_id: None,
        member_user_id: target_id_str.clone(),
        kind: LedgerEntryKind::CreditPrepay,
        amount_cents: amount_i64,
        note: Some("Host credit/prepayment".to_string()),
        actor_user_id: caller_id_str.clone(),
        created_at: ctx.now_iso.to_owned(),
    };
    ctx.repo.append_ledger_entry(&entry).await?;
    log_plan_activity(
        ctx,
        &selected.plan.id,
        "credited",
        Some(&caller_id_str),
        Some(&target_id_str),
        Some(amount_i64),
        None,
    )
    .await;
    let _ = refresh_cycle_summary_card(ctx, selected).await;

    let entries = ctx.repo.list_ledger_entries(&selected.plan.id).await?;
    let balances = compute_member_balances(&entries)?;
    let new_balance = balances.get(&target_id_str).copied().unwrap_or(0);
    let balance_summary = format_balance_summary(new_balance);
    let mention = format_user_mention_with_username(
        &target_id_str,
        &target_name,
        target_user.username.as_deref(),
    );

    // Global confirmation visible to the whole group (host & credited member both see the update).
    send_html(
        ctx,
        &chat_id_str,
        &format!(
            "💳 Credited <b>{}</b> to {mention} on <b>{}</b> ({balance_summary}).",
            format_sgd(amount_i64),
            escape_html(&selected.plan.name),
        ),
        Some(msg.message_id),
        None,
    )
    .await?;
    Ok(())
}

async fn handle_editplan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    send_editplan_view(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        caller.id,
        Some(msg.message_id),
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_editplan_view<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller_user_id: i64,
    reply_to_message_id: Option<i64>,
    callback_query_id: Option<&str>,
    edit_message_id: Option<i64>,
) -> Result<(), BotError> {
    let chat_id_str = chat_id.to_string();
    let caller_id_str = caller_user_id.to_string();

    let all_plans = if is_private {
        ctx.repo.list_plans_for_user(&caller_id_str).await?
    } else {
        ctx.repo.list_plans_by_chat(&chat_id_str, false).await?
    };
    let hosted: Vec<PlanRecord> = all_plans
        .iter()
        .filter(|p| p.plan.host_user_id == caller_id_str)
        .cloned()
        .collect();

    if hosted.is_empty() {
        let text = if all_plans.is_empty() {
            "No plans yet. Run /newplan to create one."
        } else {
            "Only the plan host can edit plans."
        };
        if let Some(mid) = edit_message_id.filter(|_| is_private) {
            edit_or_send(ctx, &chat_id_str, mid, text.to_string(), None).await?;
        } else {
            send_private_reply_for_callback(
                ctx,
                chat_id,
                is_private,
                Some(caller_user_id),
                callback_query_id,
                text,
                reply_to_message_id,
                None,
                true,
            )
            .await?;
        }
        return Ok(());
    }

    if hosted.len() == 1 {
        let single = &hosted[0];
        let members = ctx.repo.list_plan_members(&single.plan.id).await?;
        let has_dm_members = plan_has_dm_members(ctx, &single.plan, &members).await?;
        let text = render_edit_plan_menu(single, &members, has_dm_members);
        let kb = build_single_plan_edit_keyboard(single, ctx.bot_username, ctx.today_sgt());
        if let Some(mid) = edit_message_id.filter(|_| is_private) {
            edit_or_send(ctx, &chat_id_str, mid, text, Some(kb)).await?;
        } else {
            send_private_reply_for_callback(
                ctx,
                chat_id,
                is_private,
                Some(caller_user_id),
                callback_query_id,
                &text,
                reply_to_message_id,
                Some(ReplyMarkup::InlineKeyboard(kb)),
                true,
            )
            .await?;
        }
        return Ok(());
    }

    let mut lines = Vec::with_capacity(hosted.len() + 1);
    lines.push("<b>Edit Plan</b>".to_string());
    for rec in &hosted {
        let status = match rec.plan.status {
            PlanStatus::Active => "Active",
            PlanStatus::Paused => "Paused",
            PlanStatus::Archived => "Archived",
        };
        lines.push(format!(
            "• <b>{}</b> [{}] — <b>{}</b>",
            escape_html(&rec.plan.name),
            status,
            format_sgd_u64(rec.plan.total_cents)
        ));
    }

    let kb = build_edit_plan_keyboard(&hosted, ctx.bot_username, ctx.today_sgt());
    if let Some(mid) = edit_message_id.filter(|_| is_private) {
        edit_or_send(ctx, &chat_id_str, mid, lines.join("\n"), Some(kb)).await?;
    } else {
        send_private_reply_for_callback(
            ctx,
            chat_id,
            is_private,
            Some(caller_user_id),
            callback_query_id,
            &lines.join("\n"),
            reply_to_message_id,
            Some(ReplyMarkup::InlineKeyboard(kb)),
            true,
        )
        .await?;
    }
    Ok(())
}

async fn handle_snooze<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let chat_id_str = msg.chat.id.to_string();
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let caller_id_str = caller.id.to_string();
    let snoozed_until = ctx.today_sgt().add_days(2)?;
    let is_private = msg.chat.chat_type == "private";

    let plans = if is_private {
        ctx.repo.list_plans_for_user(&caller_id_str).await?
    } else {
        ctx.repo.list_plans_by_chat(&chat_id_str, false).await?
    };
    let mut snoozed_count = 0usize;

    for rec in plans
        .into_iter()
        .filter(|p| p.plan.status != PlanStatus::Archived)
    {
        if ctx
            .repo
            .set_member_snooze_if_active(&rec.plan.id, &caller_id_str, snoozed_until, ctx.now_iso)
            .await?
        {
            snoozed_count += 1;
        }
    }

    if snoozed_count == 0 {
        let empty_msg = if is_private {
            "You haven't joined any plans yet."
        } else {
            "You haven't joined any plans in this chat."
        };
        send_private_reply(
            ctx,
            msg.chat.id,
            is_private,
            Some(caller.id),
            empty_msg,
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
    } else {
        send_private_reply(
            ctx,
            msg.chat.id,
            is_private,
            Some(caller.id),
            &format!(
                "😴 Snoozed until <code>{snoozed_until}</code> SGT ({snoozed_count} plan(s))."
            ),
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
    }

    Ok(())
}

async fn handle_export<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let chat_id_str = msg.chat.id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = msg.from.as_ref().map(|u| u.id);

    if is_private {
        let dm_plans = ctx.repo.list_plans_by_chat(&chat_id_str, true).await?;
        if dm_plans.is_empty() {
            send_private_reply(
                ctx,
                msg.chat.id,
                true,
                caller_id,
                "No DM plans found. Run /export in your group chat to download its CSV.",
                Some(msg.message_id),
                None,
                false,
            )
            .await?;
            return Ok(());
        }

        let export = ctx.repo.export_chat_ledger(&chat_id_str).await?;
        let csv_bytes = export.to_csv().into_bytes();
        let caption = Some(format!(
            "📄 Ledger CSV ({} entries · PayNow masked).",
            export.rows.len()
        ));
        ctx.api
            .send_document(SendDocumentRequest {
                chat_id: chat_id_str,
                bytes: csv_bytes,
                filename: "cenvy-ledger.csv".to_string(),
                mime_type: "text/csv".to_string(),
                caption,
                parse_mode: Some("HTML"),
                ephemeral: None,
            })
            .await?;
        return Ok(());
    }

    let export = ctx.repo.export_chat_ledger(&chat_id_str).await?;
    let csv_bytes = export.to_csv().into_bytes();
    let caption = Some(format!(
        "📄 Ledger CSV ({} entries · PayNow masked).",
        export.rows.len()
    ));

    if let Some(uid) = caller_id {
        let eph_res = ctx
            .api
            .send_document(SendDocumentRequest {
                chat_id: chat_id_str.clone(),
                bytes: csv_bytes.clone(),
                filename: "cenvy-ledger.csv".to_string(),
                mime_type: "text/csv".to_string(),
                caption: caption.clone(),
                parse_mode: Some("HTML"),
                ephemeral: Some(EphemeralMessageParameters {
                    receiver_user_id: Some(uid),
                    callback_query_id: None,
                    replace_callback_query_message: None,
                }),
            })
            .await;
        if eph_res.is_ok() {
            return Ok(());
        }

        let uid_str = uid.to_string();
        if let Ok(Some(u)) = ctx.repo.get_user(&uid_str).await
            && u.dm_enabled
        {
            match ctx
                .api
                .send_document(SendDocumentRequest {
                    chat_id: uid_str.clone(),
                    bytes: csv_bytes.clone(),
                    filename: "cenvy-ledger.csv".to_string(),
                    mime_type: "text/csv".to_string(),
                    caption: caption.clone(),
                    parse_mode: Some("HTML"),
                    ephemeral: None,
                })
                .await
            {
                Ok(_) => return Ok(()),
                Err(err) if err.is_forbidden() => {
                    let _ = ctx
                        .repo
                        .set_user_dm_enabled(&uid_str, false, ctx.now_iso)
                        .await;
                }
                Err(_) => {}
            }
        }
    }

    ctx.api
        .send_document(SendDocumentRequest {
            chat_id: chat_id_str,
            bytes: csv_bytes,
            filename: "cenvy-ledger.csv".to_string(),
            mime_type: "text/csv".to_string(),
            caption,
            parse_mode: Some("HTML"),
            ephemeral: None,
        })
        .await?;

    Ok(())
}

async fn handle_forget<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let is_private = msg.chat.chat_type == "private";
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let caller_id_str = caller.id.to_string();

    match ctx.repo.forget_user(&caller_id_str, ctx.now_iso).await? {
        ForgetResult::BlockedByActivePlans { plan_names } => {
            let list: Vec<String> = plan_names
                .iter()
                .map(|name| format!("• <b>{}</b>", escape_html(name)))
                .collect();
            send_private_reply(
                ctx,
                msg.chat.id,
                is_private,
                Some(caller.id),
                &format!(
                    "⚠️ Archive your hosted plans via /editplan first:\n{}",
                    list.join("\n")
                ),
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
        }
        ForgetResult::Forgotten => {
            send_private_reply(
                ctx,
                msg.chat.id,
                is_private,
                Some(caller.id),
                "🧹 Done — your profile is erased, DMs off, and saved PayNow details removed.",
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
        }
    }

    Ok(())
}

async fn handle_cancel<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    cancel_setup_for_user(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        caller.id,
        Some(msg.message_id),
        None,
        false,
    )
    .await
}

pub(crate) async fn cancel_setup_for_user<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller_user_id: i64,
    reply_to_message_id: Option<i64>,
    callback_query_id: Option<&str>,
    from_nav_button: bool,
) -> Result<(), BotError> {
    let sess_key = setup_session_key(chat_id, caller_user_id);
    let existing = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await?;
    let was_add_member = existing
        .as_ref()
        .is_some_and(|rec| rec.flow == FLOW_ADD_MEMBER);
    let existed = existing.is_some();

    if existed {
        ctx.repo.delete_setup_session(&sess_key).await?;
    }

    let text = if existed || from_nav_button {
        "Setup cancelled."
    } else {
        "Nothing to cancel."
    };
    if was_add_member {
        let selective = (is_private || reply_to_message_id.is_some()).then_some(true);
        let reply_markup = Some(ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
            remove_keyboard: true,
            selective,
        }));
        ctx.api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id.to_string()),
                text: text.to_owned(),
                parse_mode: Some("HTML"),
                reply_to_message_id,
                reply_markup,
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await?;
        return Ok(());
    }
    send_private_reply_for_callback(
        ctx,
        chat_id,
        is_private,
        Some(caller_user_id),
        callback_query_id,
        text,
        reply_to_message_id,
        None,
        true,
    )
    .await?;
    Ok(())
}

async fn handle_help<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    send_help_view(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        msg.from.as_ref().map(|u| u.id),
        Some(msg.message_id),
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_help_view<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller_user_id: Option<i64>,
    reply_to_message_id: Option<i64>,
    callback_query_id: Option<&str>,
    edit_message_id: Option<i64>,
) -> Result<(), BotError> {
    let mut row = Vec::new();
    if let Some(btn) = callback_button(
        "➕ New Plan",
        &CallbackAction::Nav {
            target: "new".to_string(),
        },
    ) {
        row.push(btn);
    }
    let plans_label = if is_private {
        "📊 My Plans"
    } else {
        "📊 Balances"
    };
    if let Some(btn) = callback_button(
        plans_label,
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ) {
        row.push(btn);
    }
    let kb = (!row.is_empty()).then(|| InlineKeyboardMarkup {
        inline_keyboard: vec![row],
    });
    let help_text = "<b>Commands</b>\n\
         /newplan — create a plan (DM or group)\n\
         /billnow — bill this cycle now (host)\n\
         /status — balances &amp; PayNow QR\n\
         /addmember — add a friend to a plan (host)\n\
         /snooze — pause reminders 48h\n\
         /editplan — edit price, pause, archive (host)\n\
         /credit &lt;amt&gt; — log prepayment (reply, host)\n\
         /export — group CSV\n\
         /forget — erase your data\n\
         /cancel — stop setup";

    if let Some(mid) = edit_message_id.filter(|_| is_private) {
        edit_or_send(ctx, &chat_id.to_string(), mid, help_text.to_string(), kb).await?;
    } else {
        send_private_reply_for_callback(
            ctx,
            chat_id,
            is_private,
            caller_user_id,
            callback_query_id,
            help_text,
            reply_to_message_id,
            kb.map(ReplyMarkup::InlineKeyboard),
            true,
        )
        .await?;
    }
    Ok(())
}

/// Builds a native `[ Copy Invite ]` (`copy_text`) + `[ Share ]` (`t.me/share/url`) inline button row.
pub(crate) fn invite_button_row(
    bot_username: &str,
    plan_id: &str,
    plan_name: &str,
    copy_label: &str,
    share_label: &str,
) -> Vec<InlineKeyboardButton> {
    let invite_url = format!("https://t.me/{bot_username}?start=join_{plan_id}");
    let share_text = format!("Join {plan_name} on Cenvy");
    let share_url = telegram_share_url(&invite_url, &share_text);
    vec![
        InlineKeyboardButton::copy_text(copy_label, invite_url),
        InlineKeyboardButton::url(share_label, share_url),
    ]
}

/// Builds a single-row inline keyboard with native copy-invite and share-link buttons.
pub(crate) fn invite_keyboard(
    bot_username: &str,
    plan_id: &str,
    plan_name: &str,
) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup {
        inline_keyboard: vec![invite_button_row(
            bot_username,
            plan_id,
            plan_name,
            "📋 Copy Invite Link",
            "📤 Share Link",
        )],
    }
}

/// Sends a reply privately to `caller_user_id` when in a group chat.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_private_reply<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private_chat: bool,
    caller_user_id: Option<i64>,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
    allow_dm_fallback: bool,
) -> Result<TelegramMessage, BotError> {
    send_private_reply_for_callback(
        ctx,
        chat_id,
        is_private_chat,
        caller_user_id,
        None,
        text,
        reply_to_message_id,
        reply_markup,
        allow_dm_fallback,
    )
    .await
}

/// Sends a reply privately to `caller_user_id` when in a group chat, using Bot API 10.5
/// callback-query ephemeral delivery (`chat_id: None`, `callback_query_id: Some(...)`) when
/// `callback_query_id` is provided:
/// 1. First tries an ephemeral in-group message visible ONLY to `caller_user_id`.
/// 2. If rejected and `allow_dm_fallback` is true and the user has `dm_enabled`, falls back to DM
///    (auto-disabling `dm_enabled` on 403 Forbidden).
/// 3. Otherwise falls back to a normal group message so the user is never left with silence.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_private_reply_for_callback<
    E: SqlExecutor,
    A: TelegramApi,
    I: IdGenerator,
>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private_chat: bool,
    caller_user_id: Option<i64>,
    callback_query_id: Option<&str>,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
    allow_dm_fallback: bool,
) -> Result<TelegramMessage, BotError> {
    let chat_id_str = chat_id.to_string();

    if is_private_chat || caller_user_id.is_none() {
        let sent = ctx
            .api
            .send_message(SendMessageRequest {
                chat_id: Some(chat_id_str),
                text: text.to_owned(),
                parse_mode: Some("HTML"),
                reply_to_message_id,
                reply_markup,
                ephemeral: None,
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            })
            .await?;
        return Ok(sent);
    }

    if let Some(uid) = caller_user_id {
        let eph_req = if let Some(cq_id) = callback_query_id {
            SendMessageRequest {
                chat_id: None,
                text: text.to_owned(),
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: reply_markup.clone(),
                ephemeral: Some(EphemeralMessageParameters {
                    receiver_user_id: None,
                    callback_query_id: Some(cq_id.to_owned()),
                    replace_callback_query_message: None,
                }),
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            }
        } else {
            SendMessageRequest {
                chat_id: Some(chat_id_str.clone()),
                text: text.to_owned(),
                parse_mode: Some("HTML"),
                reply_to_message_id: None,
                reply_markup: reply_markup.clone(),
                ephemeral: Some(EphemeralMessageParameters {
                    receiver_user_id: Some(uid),
                    callback_query_id: None,
                    replace_callback_query_message: None,
                }),
                link_preview_options: Some(LinkPreviewOptions::disabled()),
            }
        };

        let eph_res = ctx.api.send_message(eph_req).await;

        if let Ok(sent) = eph_res {
            return Ok(sent);
        }

        if allow_dm_fallback {
            let uid_str = uid.to_string();
            if let Ok(Some(u)) = ctx.repo.get_user(&uid_str).await
                && u.dm_enabled
            {
                match ctx
                    .api
                    .send_message(SendMessageRequest {
                        chat_id: Some(uid_str.clone()),
                        text: text.to_owned(),
                        parse_mode: Some("HTML"),
                        reply_to_message_id: None,
                        reply_markup: reply_markup.clone(),
                        ephemeral: None,
                        link_preview_options: Some(LinkPreviewOptions::disabled()),
                    })
                    .await
                {
                    Ok(sent) => return Ok(sent),
                    Err(err) if err.is_forbidden() => {
                        let _ = ctx
                            .repo
                            .set_user_dm_enabled(&uid_str, false, ctx.now_iso)
                            .await;
                    }
                    Err(_) => {}
                }
            }
        }
    }

    let sent = ctx
        .api
        .send_message(SendMessageRequest {
            chat_id: Some(chat_id_str),
            text: text.to_owned(),
            parse_mode: Some("HTML"),
            reply_to_message_id,
            reply_markup,
            ephemeral: None,
            link_preview_options: Some(LinkPreviewOptions::disabled()),
        })
        .await?;
    Ok(sent)
}

async fn send_html<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
) -> Result<TelegramMessage, BotError> {
    let sent = ctx
        .api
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
    Ok(sent)
}

pub(crate) fn format_balance_summary(balance_cents: i64) -> String {
    if balance_cents > 0 {
        format!("owes <b>{}</b>", format_sgd(balance_cents))
    } else if balance_cents < 0 {
        format!("credit <b>{}</b>", format_sgd_abs(balance_cents))
    } else {
        "<b>settled</b>".to_string()
    }
}
