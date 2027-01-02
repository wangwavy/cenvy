use std::collections::BTreeSet;

use ledger_core::{
    MemberStatus, Plan, PlanMember, PlanStatus, compute_member_balances, preview_member_share_cents,
};
use storage::{PlanRecord, SqlExecutor};

use crate::access::is_in_plan;
use crate::add_member::{FLOW_ADD_MEMBER, handle_addmember_command};
use crate::billing::private_pay_keyboard;
use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator};
use crate::credit::handle_credit;
use crate::edit_menu::{
    build_edit_plan_keyboard, build_single_plan_edit_keyboard, render_edit_plan_menu,
};
use crate::formatting::{
    cadence_label, clip_lines, counted, escape_html, format_sgd, format_sgd_abs, format_sgd_u64,
    format_short_date, next_bill_line, plan_status_label,
};
use crate::members::{Enrolled, enroll_member, member_name, my_plans_keyboard, not_allowed_back};
use crate::move_plan::handle_move_to_group;
use crate::new_plan::start_new_plan_flow;
use crate::outgoing::{has_dms, tell_host};
use crate::personal_data::{handle_export, handle_forget};
use crate::qr::{MemberQrOutcome, QrReader, prepare_member_qr, waiting_cents};
use crate::replies::{
    edit_or_send, send_html, send_private_reply, send_private_reply_for_callback,
};
use crate::router::upsert_sender;
use crate::setup_flow::{callback_button, setup_session_key};
use crate::status::handle_status;
use crate::telegram_api::{
    ANONYMOUS_ADMIN_ID, InlineKeyboardButton, InlineKeyboardMarkup, ReplyKeyboardRemove,
    ReplyMarkup, SendPhotoRequest, TelegramApi, TelegramMessage, TelegramUser, is_stand_in,
    telegram_share_url,
};

/// Telegram allows 100 buttons under one message.
pub(crate) const MAX_PLAN_BUTTONS: usize = 50;
/// How long Snooze keeps reminders away.
pub(crate) const SNOOZE_DAYS: i32 = 2;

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

/// Every command the bot answers, in lower case.
const COMMANDS: [&str; 11] = [
    "/start",
    "/newplan",
    "/status",
    "/addmember",
    "/credit",
    "/editplan",
    "/snooze",
    "/export",
    "/forget",
    "/cancel",
    "/help",
];

pub(crate) fn is_recognized_command(text: &str, bot_username: &str) -> bool {
    parse_command(text, bot_username)
        .is_some_and(|(cmd, _)| COMMANDS.contains(&cmd.to_ascii_lowercase().as_str()))
}

/// Explains why someone who posts under another name can't do this.
pub(crate) fn who_are_you(stand_in_id: i64) -> &'static str {
    if stand_in_id == ANONYMOUS_ADMIN_ID {
        "You're posting anonymously, so I can't tell who you are. Turn off Remain Anonymous in your admin rights, then try again."
    } else {
        "You're posting as a channel, so I can't tell who you are. Switch to your own name next to the message box, then try again."
    }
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
    if !COMMANDS.contains(&cmd.as_str()) {
        return Ok(false);
    }

    // Buttons would come back from the admin's own account, so a plan started like this could
    // never be finished or managed.
    let stand_in = msg
        .from
        .as_ref()
        .filter(|from| is_stand_in(from.id))
        .filter(|_| match cmd.as_str() {
            "/help" | "/export" => false,
            // With words after it, this starts or moves a plan.
            "/start" => !args.is_empty(),
            _ => true,
        });
    if let Some(from) = stand_in {
        let text = who_are_you(from.id);
        send_html(
            ctx,
            &msg.chat.id.to_string(),
            text,
            Some(msg.message_id),
            None,
        )
        .await?;
        return Ok(true);
    }

    // PDPA minimization: never upsert on `/forget` or Telegram stand-in IDs, and let private
    // `/start` perform its own opt-in upsert.
    if cmd != "/forget"
        && !(cmd == "/start" && msg.chat.chat_type == "private")
        && let Some(from) = &msg.from
        && !is_stand_in(from.id)
    {
        upsert_sender(ctx, from).await?;
    }

    match cmd.as_str() {
        "/start" => handle_start(ctx, msg, args).await?,
        "/newplan" => handle_newplan(ctx, msg).await?,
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
        // These come from the bot's own "add me to a group" links.
        if payload == "new" {
            return start_new_plan_flow(ctx, msg).await;
        }
        if let Some(plan_id) = payload.strip_prefix("move_") {
            return handle_move_to_group(ctx, msg, plan_id).await;
        }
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
    let had_dms = has_dms(ctx, &user_id_str).await;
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
            Some(ReplyMarkup::InlineKeyboard(my_plans_keyboard())),
        )
        .await?;
        return Ok(());
    }

    let plans = ctx.repo.list_plans_for_user(&user_id_str).await?;
    let add_to_group = InlineKeyboardButton::url(
        "👥 Add to Group",
        format!("https://t.me/{}?startgroup=new", ctx.bot_username),
    );
    let nav = |label: &str, target: &str| {
        callback_button(
            label,
            &CallbackAction::Nav {
                target: target.to_string(),
            },
        )
    };

    if !plans.is_empty() {
        let hosted_ids: Vec<&str> = plans
            .iter()
            .filter(|rec| rec.plan.host_user_id == user_id_str)
            .map(|rec| rec.plan.id.as_str())
            .collect();
        let pending_count = ctx.repo.count_pending_claims_for_plans(&hosted_ids).await?;
        let summary = counted(plans.len(), "plan");
        let pending_note = if pending_count > 0 {
            format!(" ({} to confirm)", counted(pending_count, "payment"))
        } else {
            String::new()
        };
        let dm_note = if !had_dms {
            "\n🔔 Your bills and reminders come here from now on."
        } else {
            ""
        };
        let row0: Vec<_> = [nav("📊 My Plans", "status"), nav("➕ New Plan", "new")]
            .into_iter()
            .flatten()
            .collect();
        let mut row1 = vec![add_to_group];
        row1.extend(nav("❓ Help", "help"));
        let kb = InlineKeyboardMarkup::new(vec![row0, row1]);
        let text =
            format!("👋 <b>Welcome back to Cenvy</b>\nYou have {summary}{pending_note}.{dm_note}");
        send_html(
            ctx,
            &chat_id_str,
            &text,
            None,
            Some(ReplyMarkup::InlineKeyboard(kb)),
        )
        .await?;
        return Ok(());
    }

    let mut row0: Vec<_> = nav("➕ New Plan", "new").into_iter().collect();
    row0.push(add_to_group);
    let row1: Vec<_> = nav("❓ Help", "help").into_iter().collect();
    let kb = InlineKeyboardMarkup::new(vec![row0, row1]);
    send_html(
        ctx,
        &chat_id_str,
        "👋 <b>Cenvy</b>\nSplit shared bills with friends, paid by PayNow.\n\n<b>New Plan</b> starts one here, and you invite people with a link. <b>Add to Group</b> starts one where your friends already are.\n\n<i>DM reminders: ON. We store your Telegram ID, name, balances &amp; encrypted PayNow. Use /forget to erase.</i>",
        None,
        Some(ReplyMarkup::InlineKeyboard(kb)),
    )
    .await?;

    Ok(())
}

pub(crate) fn start_navigation_keyboard(is_private: bool) -> InlineKeyboardMarkup {
    let mut row1 = Vec::new();
    row1.extend(callback_button(
        "➕ New Plan",
        &CallbackAction::Nav {
            target: "new".to_string(),
        },
    ));
    let plans_label = if is_private {
        "📊 My Plans"
    } else {
        "📊 Balances"
    };
    row1.extend(callback_button(
        plans_label,
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ));

    let mut rows = Vec::new();
    if !row1.is_empty() {
        rows.push(row1);
    }
    rows.extend(
        callback_button(
            "❓ Help",
            &CallbackAction::Nav {
                target: "help".to_string(),
            },
        )
        .map(|button| vec![button]),
    );

    InlineKeyboardMarkup::new(rows)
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

    let newly_joined = match enroll_member(ctx, plan_id, user_id_str, user_id_str).await? {
        Enrolled::Joined => true,
        Enrolled::Already => false,
        Enrolled::NotAllowed => {
            let text = not_allowed_back(&escaped_name);
            send_html(ctx, dm_chat_id, &text, None, None).await?;
            return Ok(());
        }
    };

    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let balance_cents = balances.get(user_id_str).copied().unwrap_or(0);

    let plan = &plan_record.plan;
    let balance = match balance_cents {
        1.. => format!("\nYou owe <b>{}</b>.", format_sgd(balance_cents)),
        ..0 => format!(
            "\nYou have <b>{}</b> credit.",
            format_sgd_abs(balance_cents)
        ),
        0 => String::new(),
    };
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let share =
        preview_member_share_cents(plan, &members, user_id_str).map_or_else(String::new, |cents| {
            let changes = if plan.split_seats.is_none() {
                " It changes when people join or leave."
            } else {
                ""
            };
            format!(
                "\nYour share: <b>{}</b>, {}.{changes}",
                format_sgd_u64(cents),
                cadence_label(plan.cadence).to_lowercase(),
            )
        });
    let text = format!(
        "✅ {} <b>{escaped_name}</b>.{share}\n{}.{balance}\n\nYour bills and reminders come here.",
        if newly_joined { "Joined" } else { "You're in" },
        next_bill_line(plan.status, plan.next_bill_date),
    );

    let mut rows = Vec::new();
    if balance_cents > 0 {
        rows = private_pay_keyboard(plan_id, balance_cents, balance_cents).inline_keyboard;
    }
    let open = CallbackAction::OpenPlan {
        plan_id: plan_id.to_owned(),
    };
    let leave = CallbackAction::LeavePlan {
        plan_id: plan_id.to_owned(),
    };
    let row = [
        callback_button("📂 Open Plan", &open),
        callback_button("🚪 Leave Plan", &leave),
    ];
    rows.push(row.into_iter().flatten().collect());
    let reply_markup = Some(ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(rows)));

    send_html(ctx, dm_chat_id, &text, None, reply_markup).await?;

    if newly_joined {
        let text = format!(
            "🙋 <b>{}</b> joined <b>{escaped_name}</b>.",
            escape_html(&from.display_name()),
        );
        tell_host(ctx, &plan_record, text).await;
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
    if !is_in_plan(user_id_str, &plan_record.plan, &members, balance_cents) {
        send_html(ctx, dm_chat_id, "Plan not found.", None, None).await?;
        return Ok(());
    }

    if plan_record.plan.status == PlanStatus::Archived && balance_cents <= 0 {
        send_html(ctx, dm_chat_id, "This plan is archived.", None, None).await?;
        return Ok(());
    }

    let payer_name = member_name(ctx, &plan_record.plan.id, &from.id.to_string()).await;
    match prepare_member_qr(
        ctx,
        &plan_record,
        &members,
        &QrReader {
            user_id: user_id_str,
            display_name: &payer_name,
            balance_cents,
            waiting_cents: waiting_cents(ctx, plan_id, user_id_str).await?,
        },
        None,
    )
    .await?
    {
        MemberQrOutcome::Message(message) => {
            send_html(ctx, dm_chat_id, &escape_html(&message), None, None).await?;
        }
        MemberQrOutcome::Ready(artifact) => {
            ctx.send_photo(SendPhotoRequest {
                chat_id: Some(dm_chat_id.to_owned()),
                photo_png: artifact.photo_png,
                filename: artifact.filename,
                caption: Some(artifact.caption),
                parse_mode: Some("HTML"),
                reply_markup: artifact.reply_markup,
                ..SendPhotoRequest::default()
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

    let mut plans = if is_private {
        ctx.repo.list_plans_for_user(&caller_id_str).await?
    } else {
        ctx.repo.list_plans_by_chat(&chat_id_str, false).await?
    };
    plans.retain(|p| p.plan.status != PlanStatus::Archived);
    let has_plans = !plans.is_empty();
    plans.retain(|p| p.plan.host_user_id == caller_id_str);
    let hosted = plans;

    if hosted.is_empty() {
        let text = if !has_plans {
            "No plans yet. Run /newplan to create one."
        } else {
            "Only the plan host can edit plans."
        };
        if let Some(mid) = edit_message_id.filter(|_| is_private) {
            let back = Some(my_plans_keyboard());
            edit_or_send(ctx, &chat_id_str, mid, text.to_string(), back).await?;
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
        let kb = build_single_plan_edit_keyboard(single, ctx.today_sgt());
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
    lines.push("<b>Manage Plan</b>\nTap a plan to manage it:".to_string());
    for rec in &hosted {
        let status = plan_status_label(rec.plan.status);
        lines.push(format!(
            "• <b>{}</b> [{}] — <b>{}</b>",
            escape_html(&rec.plan.name),
            status,
            format_sgd_u64(rec.plan.total_cents)
        ));
    }

    let list = clip_lines(&lines.join("\n"));
    let kb = build_edit_plan_keyboard(&hosted, ctx.today_sgt());
    if let Some(mid) = edit_message_id.filter(|_| is_private) {
        edit_or_send(ctx, &chat_id_str, mid, list, Some(kb)).await?;
    } else {
        send_private_reply_for_callback(
            ctx,
            chat_id,
            is_private,
            Some(caller_user_id),
            callback_query_id,
            &list,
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
    let snoozed_until = ctx.today_sgt().add_days(SNOOZE_DAYS)?;
    let is_private = msg.chat.chat_type == "private";

    let plans = if is_private {
        ctx.repo.list_plans_for_user(&caller_id_str).await?
    } else {
        ctx.repo.list_plans_by_chat(&chat_id_str, false).await?
    };
    let mut snoozed_count = 0usize;

    for rec in plans
        .into_iter()
        .filter(|p| p.plan.status != PlanStatus::Archived && p.plan.host_user_id != caller_id_str)
    {
        if ctx
            .repo
            .set_member_snooze(&rec.plan.id, &caller_id_str, snoozed_until, ctx.now_iso)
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
                "😴 No reminders until <b>{}</b> ({}).",
                format_short_date(snoozed_until),
                counted(snoozed_count, "plan"),
            ),
            Some(msg.message_id),
            Some(ReplyMarkup::InlineKeyboard(my_plans_keyboard())),
            true,
        )
        .await?;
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
    let is_private = msg.chat.chat_type == "private";
    let reply_to = Some(msg.message_id);
    cancel_setup_for_user(ctx, msg.chat.id, is_private, caller.id, reply_to).await
}

/// Ends whatever question someone was being asked.
pub(crate) async fn cancel_setup_for_user<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller_user_id: i64,
    reply_to_message_id: Option<i64>,
) -> Result<(), BotError> {
    let sess_key = setup_session_key(chat_id, caller_user_id);
    let existing = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await?;
    let text = if existing.is_some() {
        ctx.repo.delete_setup_session(&sess_key).await?;
        "Stopped. Nothing was changed."
    } else {
        "Nothing to cancel."
    };
    if existing.is_some_and(|session| session.flow == FLOW_ADD_MEMBER) {
        // The contact picker stays on screen until it is taken away, and a message can't do that
        // and have buttons of its own.
        let reply_markup = Some(ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
            remove_keyboard: true,
            selective: Some(true),
        }));
        let chat_id = chat_id.to_string();
        send_html(ctx, &chat_id, text, reply_to_message_id, reply_markup).await?;
        return Ok(());
    }
    send_private_reply(
        ctx,
        chat_id,
        is_private,
        Some(caller_user_id),
        text,
        reply_to_message_id,
        Some(ReplyMarkup::InlineKeyboard(my_plans_keyboard())),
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
    row.extend(callback_button(
        "➕ New Plan",
        &CallbackAction::Nav {
            target: "new".to_string(),
        },
    ));
    let plans_label = if is_private {
        "📊 My Plans"
    } else {
        "📊 Balances"
    };
    row.extend(callback_button(
        plans_label,
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    ));
    let kb = (!row.is_empty()).then(|| InlineKeyboardMarkup::new(vec![row]));
    let help_text = "<b>Help</b>\n\
         Most things are buttons. Send /status to see your plans, then tap one.\n\n\
         <b>If you owe</b>\n\
         /status — see what you owe, get your QR, tap I Paid\n\
         /snooze — pause reminders for 48 hours\n\n\
         <b>If you collect</b>\n\
         /newplan — create a plan\n\
         /editplan — change, pause or archive a plan\n\
         /addmember — add a friend\n\
         /credit &lt;amt&gt; — reply to a friend to log money they paid early\n\n\
         <b>Other</b>\n\
         /export — download the records as CSV\n\
         /cancel — stop what you're doing\n\
         /forget — erase your data";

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
    InlineKeyboardMarkup::new(vec![invite_button_row(
        bot_username,
        plan_id,
        plan_name,
        "📋 Copy Invite",
        "📤 Share Link",
    )])
}
