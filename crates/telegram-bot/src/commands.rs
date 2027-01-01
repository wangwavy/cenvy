use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{
    LedgerEntry, LedgerEntryKind, MemberStatus, PlanStatus, compute_member_balances,
};
use storage::{ForgetResult, PlanRecord, SqlExecutor};

use crate::callbacks::CallbackAction;
use crate::callbacks_handler::{MemberQrOutcome, prepare_member_qr};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{
    MemberBalanceDisplay, PlanStatusSummary, escape_html, format_sgd, format_sgd_abs,
    format_sgd_u64, format_status_text, format_user_mention, parse_sgd_to_cents, truncate_label,
};
use crate::router::upsert_sender;
use crate::setup_flow::{
    build_edit_plan_keyboard, callback_button, setup_session_key, start_new_plan_flow,
};
use crate::telegram_api::{
    InlineKeyboardButton, InlineKeyboardMarkup, ReplyMarkup, SendDocumentRequest,
    SendMessageRequest, SendPhotoRequest, TelegramApi, TelegramMessage,
};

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
            | "/status"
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
        "/status" => handle_status(ctx, msg).await?,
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
        send_html(
            ctx,
            &chat_id_str,
            "👋 Run /newplan to create a plan, or /status for balances.",
            Some(msg.message_id),
            None,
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

    if let Some(plan_id) = payload.strip_prefix("qr_") {
        return handle_start_qr_deeplink(ctx, &chat_id_str, &user_id_str, plan_id).await;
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

    send_html(
        ctx,
        &chat_id_str,
        "👋 <b>Cenvy</b>\nAdd me to a group and run /newplan to split recurring bills with PayNow.\n\nDM reminders: ON. (/forget to erase data)",
        None,
        None,
    )
    .await?;

    Ok(())
}

async fn handle_start_qr_deeplink<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    dm_chat_id: &str,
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

    let is_authorized = members
        .iter()
        .any(|m| m.user_id == user_id_str && m.status != MemberStatus::Removed)
        || balances.contains_key(user_id_str);
    if !is_authorized {
        send_html(ctx, dm_chat_id, "Plan not found.", None, None).await?;
        return Ok(());
    }

    let balance_cents = balances.get(user_id_str).copied().unwrap_or(0);
    match prepare_member_qr(ctx, &plan_record, balance_cents).await? {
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
    if msg.chat.chat_type == "private" {
        send_html(
            ctx,
            &msg.chat.id.to_string(),
            "Run /newplan inside a group chat.",
            Some(msg.message_id),
            None,
        )
        .await?;
        return Ok(());
    }

    start_new_plan_flow(ctx, msg).await
}

struct OwnedMemberDisplay {
    user_id: String,
    display_name: String,
    balance_cents: i64,
    has_pending_claim: bool,
}

struct PlanStatusInputs {
    user_ids: Vec<String>,
    balances: BTreeMap<String, i64>,
    pending_users: BTreeSet<String>,
}

async fn handle_status<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let chat_id_str = msg.chat.id.to_string();
    let plans = ctx.repo.list_plans_by_chat(&chat_id_str, false).await?;

    if plans.is_empty() {
        send_html(
            ctx,
            &chat_id_str,
            &format_status_text(&[]),
            Some(msg.message_id),
            None,
        )
        .await?;
        return Ok(());
    }

    let mut per_plan_inputs = Vec::with_capacity(plans.len());
    let mut all_user_ids: BTreeSet<String> = BTreeSet::new();

    for plan_rec in &plans {
        let members = ctx.repo.list_plan_members(&plan_rec.plan.id).await?;
        let entries = ctx.repo.list_ledger_entries(&plan_rec.plan.id).await?;
        let balances = compute_member_balances(&entries)?;
        let pending_claims = ctx.repo.list_pending_claims(&plan_rec.plan.id).await?;
        let pending_users: BTreeSet<String> = pending_claims
            .into_iter()
            .map(|c| c.member_user_id)
            .collect();

        let mut seen = BTreeSet::new();
        let mut user_ids = Vec::new();
        for member in &members {
            if member.status != MemberStatus::Removed && seen.insert(member.user_id.clone()) {
                all_user_ids.insert(member.user_id.clone());
                user_ids.push(member.user_id.clone());
            }
        }
        for (uid, &bal) in &balances {
            if bal != 0 && seen.insert(uid.clone()) {
                all_user_ids.insert(uid.clone());
                user_ids.push(uid.clone());
            }
        }

        per_plan_inputs.push(PlanStatusInputs {
            user_ids,
            balances,
            pending_users,
        });
    }

    let all_uid_refs: Vec<&str> = all_user_ids.iter().map(String::as_str).collect();
    let users_by_id = ctx.repo.get_users_by_ids(&all_uid_refs).await?;

    let owned_members_per_plan: Vec<Vec<OwnedMemberDisplay>> = per_plan_inputs
        .into_iter()
        .map(|inputs| {
            inputs
                .user_ids
                .into_iter()
                .map(|uid| {
                    let display_name = users_by_id
                        .get(&uid)
                        .map(|u| u.display_name.clone())
                        .unwrap_or_else(|| format!("User {uid}"));
                    let balance_cents = inputs.balances.get(&uid).copied().unwrap_or(0);
                    let has_pending_claim = inputs.pending_users.contains(&uid);
                    OwnedMemberDisplay {
                        user_id: uid,
                        display_name,
                        balance_cents,
                        has_pending_claim,
                    }
                })
                .collect()
        })
        .collect();

    let borrowed_rows: Vec<Vec<MemberBalanceDisplay<'_>>> = owned_members_per_plan
        .iter()
        .map(|rows| {
            rows.iter()
                .map(|row| MemberBalanceDisplay {
                    user_id: &row.user_id,
                    display_name: &row.display_name,
                    balance_cents: row.balance_cents,
                    has_pending_claim: row.has_pending_claim,
                })
                .collect()
        })
        .collect();

    let summaries: Vec<PlanStatusSummary<'_>> = plans
        .iter()
        .zip(borrowed_rows.iter())
        .map(|(rec, member_slice)| PlanStatusSummary {
            plan_name: &rec.plan.name,
            status: rec.plan.status,
            cadence: rec.plan.cadence,
            total_cents: rec.plan.total_cents,
            next_bill_date: rec.plan.next_bill_date,
            proxy_mask: &rec.paynow_proxy_mask,
            members: member_slice,
        })
        .collect();

    let text = format_status_text(&summaries);
    let keyboard = status_keyboard(&plans, msg.chat.id, ctx.bot_username);

    send_html(
        ctx,
        &chat_id_str,
        &text,
        Some(msg.message_id),
        Some(ReplyMarkup::InlineKeyboard(keyboard)),
    )
    .await
}

fn status_keyboard(plans: &[PlanRecord], chat_id: i64, bot_username: &str) -> InlineKeyboardMarkup {
    let multi = plans.len() > 1;
    let mut rows = Vec::new();

    for rec in plans {
        let mut row = Vec::new();
        let (qr_label, paid_label) = if multi {
            let short = truncate_label(&rec.plan.name, 14);
            (format!("💳 QR: {short}"), format!("✅ Paid: {short}"))
        } else {
            ("💳 My PayNow QR".to_string(), "✅ I Paid".to_string())
        };

        if let Some(btn) = callback_button(
            qr_label,
            &CallbackAction::Qr {
                plan_id: rec.plan.id.clone(),
            },
        ) {
            row.push(btn);
        }
        if let Some(btn) = callback_button(
            paid_label,
            &CallbackAction::Paid {
                plan_id: rec.plan.id.clone(),
            },
        ) {
            row.push(btn);
        }
        if !row.is_empty() {
            rows.push(row);
        }
    }

    rows.push(vec![InlineKeyboardButton::url(
        "🔔 DM Reminders",
        format!("https://t.me/{bot_username}?start=dm_{chat_id}"),
    )]);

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
    let Some(caller) = &msg.from else {
        return Ok(());
    };

    if msg.chat.chat_type == "private" {
        send_html(
            ctx,
            &chat_id_str,
            "Run /credit in a group chat by replying to a member (e.g. <code>/credit 21.00</code>).",
            Some(msg.message_id),
            None,
        )
        .await?;
        return Ok(());
    }

    let Some(target_user) = msg
        .reply_to_message
        .as_deref()
        .and_then(|replied| replied.from.as_ref())
    else {
        send_html(
            ctx,
            &chat_id_str,
            "Reply to a member's message with <code>/credit &lt;amt&gt;</code> (e.g. <code>/credit 21.00</code>).",
            Some(msg.message_id),
            None,
        )
        .await?;
        return Ok(());
    };

    let (amount_token, plan_filter) = match args.find(char::is_whitespace) {
        Some(idx) => (&args[..idx], args[idx..].trim()),
        None => (args.trim(), ""),
    };

    let Some(amount_cents) = parse_sgd_to_cents(amount_token) else {
        send_html(
            ctx,
            &chat_id_str,
            "Invalid amount. Reply to a member with <code>/credit 21.00</code>.",
            Some(msg.message_id),
            None,
        )
        .await?;
        return Ok(());
    };

    let Ok(amount_i64) = i64::try_from(amount_cents) else {
        send_html(
            ctx,
            &chat_id_str,
            "Amount is too large.",
            Some(msg.message_id),
            None,
        )
        .await?;
        return Ok(());
    };

    let plans = ctx.repo.list_plans_by_chat(&chat_id_str, false).await?;
    if plans.is_empty() {
        send_html(
            ctx,
            &chat_id_str,
            "No plans yet. Run /newplan first.",
            Some(msg.message_id),
            None,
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
            send_html(
                ctx,
                &chat_id_str,
                &format!(
                    "No plan named <b>{}</b> in this chat.",
                    escape_html(plan_filter)
                ),
                Some(msg.message_id),
                None,
            )
            .await?;
            return Ok(());
        };
        plan_rec
    } else {
        let active_plans: Vec<&PlanRecord> = plans
            .iter()
            .filter(|p| p.plan.status == PlanStatus::Active)
            .collect();
        let candidates: Vec<&PlanRecord> = if active_plans.is_empty() {
            plans.iter().collect()
        } else {
            active_plans
        };

        if candidates.len() == 1 {
            candidates[0]
        } else {
            let hosted: Vec<&PlanRecord> = candidates
                .iter()
                .copied()
                .filter(|p| p.plan.host_user_id == caller_id_str)
                .collect();
            if hosted.len() == 1 {
                hosted[0]
            } else if hosted.is_empty() {
                send_html(
                    ctx,
                    &chat_id_str,
                    "Only the plan host can log credits.",
                    Some(msg.message_id),
                    None,
                )
                .await?;
                return Ok(());
            } else {
                let names: Vec<String> = hosted
                    .iter()
                    .map(|p| format!("• <b>{}</b>", escape_html(&p.plan.name)))
                    .collect();
                send_html(
                    ctx,
                    &chat_id_str,
                    &format!(
                        "Multiple plans found. Use <code>/credit {} &lt;plan name&gt;</code>:\n{}",
                        escape_html(amount_token),
                        names.join("\n")
                    ),
                    Some(msg.message_id),
                    None,
                )
                .await?;
                return Ok(());
            }
        }
    };

    if selected.plan.host_user_id != caller_id_str {
        send_html(
            ctx,
            &chat_id_str,
            &format!(
                "Only the host can log credits for <b>{}</b>.",
                escape_html(&selected.plan.name)
            ),
            Some(msg.message_id),
            None,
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
        actor_user_id: caller_id_str,
        created_at: ctx.now_iso.to_owned(),
    };
    ctx.repo.append_ledger_entry(&entry).await?;

    let entries = ctx.repo.list_ledger_entries(&selected.plan.id).await?;
    let balances = compute_member_balances(&entries)?;
    let new_balance = balances.get(&target_id_str).copied().unwrap_or(0);
    let balance_summary = format_balance_summary(new_balance);
    let mention = format_user_mention(&target_id_str, &target_name);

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
    .await
}

async fn handle_editplan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let chat_id_str = msg.chat.id.to_string();
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let caller_id_str = caller.id.to_string();

    let all_plans = ctx.repo.list_plans_by_chat(&chat_id_str, false).await?;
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
        send_html(ctx, &chat_id_str, text, Some(msg.message_id), None).await?;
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

    let kb = build_edit_plan_keyboard(&hosted);
    send_html(
        ctx,
        &chat_id_str,
        &lines.join("\n"),
        Some(msg.message_id),
        Some(ReplyMarkup::InlineKeyboard(kb)),
    )
    .await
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

    let plans = ctx.repo.list_plans_by_chat(&chat_id_str, false).await?;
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
        send_html(
            ctx,
            &chat_id_str,
            "You haven't joined any plans in this chat.",
            Some(msg.message_id),
            None,
        )
        .await?;
    } else {
        send_html(
            ctx,
            &chat_id_str,
            &format!(
                "😴 Snoozed until <code>{snoozed_until}</code> SGT ({snoozed_count} plan(s))."
            ),
            Some(msg.message_id),
            None,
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
    if msg.chat.chat_type == "private" {
        send_html(
            ctx,
            &chat_id_str,
            "Run /export in your group chat to download its CSV.",
            Some(msg.message_id),
            None,
        )
        .await?;
        return Ok(());
    }

    let export = ctx.repo.export_chat_ledger(&chat_id_str).await?;
    let csv = export.to_csv();

    ctx.api
        .send_document(SendDocumentRequest {
            chat_id: chat_id_str,
            bytes: csv.into_bytes(),
            filename: "cenvy-ledger.csv".to_string(),
            mime_type: "text/csv".to_string(),
            caption: Some(format!(
                "📄 Ledger CSV ({} entries · PayNow masked).",
                export.rows.len()
            )),
            parse_mode: Some("HTML"),
        })
        .await?;

    Ok(())
}

async fn handle_forget<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let chat_id_str = msg.chat.id.to_string();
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
            send_html(
                ctx,
                &chat_id_str,
                &format!(
                    "⚠️ Archive your hosted plans via /editplan first:\n{}",
                    list.join("\n")
                ),
                Some(msg.message_id),
                None,
            )
            .await?;
        }
        ForgetResult::Forgotten => {
            let sess_key = setup_session_key(msg.chat.id, caller.id);
            ctx.repo.delete_setup_session(&sess_key).await?;
            send_html(
                ctx,
                &chat_id_str,
                "🧹 Done — your profile is erased, DMs off, and saved PayNow details removed.",
                Some(msg.message_id),
                None,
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
    let chat_id_str = msg.chat.id.to_string();
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let sess_key = setup_session_key(msg.chat.id, caller.id);
    let existed = ctx
        .repo
        .get_setup_session(&sess_key, ctx.now_iso)
        .await?
        .is_some();

    let text = if existed {
        ctx.repo.delete_setup_session(&sess_key).await?;
        "Setup cancelled."
    } else {
        "Nothing to cancel."
    };
    send_html(ctx, &chat_id_str, text, Some(msg.message_id), None).await
}

async fn handle_help<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    send_html(
        ctx,
        &msg.chat.id.to_string(),
        "<b>Commands</b>\n\
         /newplan — create a plan (group)\n\
         /status — balances &amp; PayNow QR\n\
         /snooze — pause reminders 48h\n\
         /editplan — edit price, pause, archive (host)\n\
         /credit &lt;amt&gt; — log prepayment (reply, host)\n\
         /export — group CSV\n\
         /forget — erase your data\n\
         /cancel — stop setup",
        Some(msg.message_id),
        None,
    )
    .await
}

async fn send_html<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
) -> Result<(), BotError> {
    ctx.api
        .send_message(SendMessageRequest {
            chat_id: Some(chat_id.to_owned()),
            text: text.to_owned(),
            parse_mode: Some("HTML"),
            reply_to_message_id,
            reply_markup,
            ephemeral: None,
        })
        .await?;
    Ok(())
}

fn format_balance_summary(balance_cents: i64) -> String {
    if balance_cents > 0 {
        format!("owes <b>{}</b>", format_sgd(balance_cents))
    } else if balance_cents < 0 {
        format!("credit <b>{}</b>", format_sgd_abs(balance_cents))
    } else {
        "<b>settled</b>".to_string()
    }
}
