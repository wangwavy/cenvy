use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{
    LedgerEntry, LedgerEntryKind, MemberStatus, PlanStatus, compute_member_balances,
};
use paynow_qr::{PayNowPayloadOptions, PngOptions, generate_paynow_qr_png};
use storage::{ForgetResult, PlanRecord, SqlExecutor};

use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{
    MemberBalanceDisplay, PlanStatusSummary, escape_html, format_sgd, format_status_text,
    parse_sgd_to_cents,
};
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
    match cmd.as_str() {
        "/start" => {
            handle_start(ctx, msg, args).await?;
            Ok(true)
        }
        "/newplan" => {
            handle_newplan(ctx, msg).await?;
            Ok(true)
        }
        "/status" => {
            handle_status(ctx, msg).await?;
            Ok(true)
        }
        "/credit" => {
            handle_credit(ctx, msg, args).await?;
            Ok(true)
        }
        "/editplan" => {
            handle_editplan(ctx, msg).await?;
            Ok(true)
        }
        "/snooze" => {
            handle_snooze(ctx, msg).await?;
            Ok(true)
        }
        "/export" => {
            handle_export(ctx, msg).await?;
            Ok(true)
        }
        "/forget" => {
            handle_forget(ctx, msg).await?;
            Ok(true)
        }
        "/cancel" => {
            handle_cancel(ctx, msg).await?;
            Ok(true)
        }
        "/help" => {
            handle_help(ctx, msg).await?;
            Ok(true)
        }
        _ => Ok(false),
    }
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
            "👋 <b>Cenvy</b> helps Singapore groups split recurring subscriptions with PayNow QR.\n\
             • /newplan — create a shared plan\n\
             • /status — view current balances\n\
             • /help — full command list",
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
            "🔔 <b>DM reminders enabled!</b>\n\
             You'll receive private PayNow QR codes and gentle payment reminders here.\n\n\
             <i>PDPA Privacy Notice:</i> Cenvy stores only your Telegram ID, display name, encrypted PayNow proxy (for hosts), and ledger entries needed to track splits. Use /export for a CSV copy or /forget to erase your profile anytime.",
            None,
            None,
        )
        .await?;
        return Ok(());
    }

    send_html(
        ctx,
        &chat_id_str,
        "👋 <b>Welcome to Cenvy!</b>\n\
         Add me to your Telegram group and run /newplan to split recurring bills with Singapore PayNow QR.\n\n\
         <b>DM notifications are now enabled.</b>\n\
         <i>PDPA Privacy Notice:</i> Cenvy stores only your Telegram profile ID/name, AES-256-GCM encrypted PayNow proxies (never displayed in plain text), and split ledger records. You can export your group ledger via /export or erase your personal data via /forget at any time.",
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
        send_html(ctx, dm_chat_id, "That plan could not be found.", None, None).await?;
        return Ok(());
    };

    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let balance_cents = balances.get(user_id_str).copied().unwrap_or(0);

    if balance_cents <= 0 {
        send_html(
            ctx,
            dm_chat_id,
            &format!(
                "<b>{}</b>: You're all settled!",
                escape_html(&plan_record.plan.name)
            ),
            None,
            None,
        )
        .await?;
        return Ok(());
    }

    let Ok(amount_cents) = u64::try_from(balance_cents) else {
        send_html(
            ctx,
            dm_chat_id,
            "Unable to compute balance amount.",
            None,
            None,
        )
        .await?;
        return Ok(());
    };

    if plan_record.paynow_proxy_mask == "REDACTED" {
        send_html(
            ctx,
            dm_chat_id,
            "This plan's PayNow details have been redacted.",
            None,
            None,
        )
        .await?;
        return Ok(());
    }

    let Some(proxy) = ctx.repo.get_decrypted_plan_proxy(plan_id).await? else {
        send_html(
            ctx,
            dm_chat_id,
            "This plan does not have an active PayNow proxy configured.",
            None,
            None,
        )
        .await?;
        return Ok(());
    };

    let reference = format!("CENVY-{plan_id}");
    let qr = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &proxy,
            amount_cents: Some(amount_cents),
            editable: false,
            expiry_sgt: None,
            merchant_name: Some(&plan_record.plan.name),
            reference: Some(&reference),
        },
        PngOptions::default(),
    )?;

    let caption = format!(
        "<b>{}</b>\nAmount due: <b>{}</b>\nPayNow: <code>{}</code>\n\nScan with your banking app, then tap <b>I Paid</b>.",
        escape_html(&plan_record.plan.name),
        format_sgd(balance_cents),
        escape_html(&plan_record.paynow_proxy_mask)
    );

    let reply_markup = callback_button(
        "✅ I Paid",
        &CallbackAction::Paid {
            plan_id: plan_record.plan.id.clone(),
        },
    )
    .map(|btn| {
        ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup {
            inline_keyboard: vec![vec![btn]],
        })
    });

    ctx.api
        .send_photo(SendPhotoRequest {
            chat_id: Some(dm_chat_id.to_owned()),
            photo_png: qr.png,
            filename: format!("paynow-{plan_id}.png"),
            caption: Some(caption),
            parse_mode: Some("HTML"),
            reply_markup,
            ephemeral: None,
        })
        .await?;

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
            "Add me to your Telegram group chat and run /newplan there to set up a shared plan.",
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

    let mut owned_members_per_plan: Vec<Vec<OwnedMemberDisplay>> = Vec::with_capacity(plans.len());
    let mut name_cache: BTreeMap<String, String> = BTreeMap::new();

    for plan_rec in &plans {
        let members = ctx.repo.list_plan_members(&plan_rec.plan.id).await?;
        let entries = ctx.repo.list_ledger_entries(&plan_rec.plan.id).await?;
        let balances = compute_member_balances(&entries)?;
        let pending_claims = ctx.repo.list_pending_claims(&plan_rec.plan.id).await?;
        let pending_users: BTreeSet<&str> = pending_claims
            .iter()
            .map(|c| c.member_user_id.as_str())
            .collect();

        let mut seen = BTreeSet::new();
        let mut user_ids = Vec::new();
        for member in &members {
            if member.status != MemberStatus::Removed && seen.insert(member.user_id.clone()) {
                user_ids.push(member.user_id.clone());
            }
        }
        for (uid, &bal) in &balances {
            if bal != 0 && seen.insert(uid.clone()) {
                user_ids.push(uid.clone());
            }
        }

        let mut display_rows = Vec::with_capacity(user_ids.len());
        for uid in user_ids {
            let display_name = if let Some(cached) = name_cache.get(&uid) {
                cached.clone()
            } else {
                let fetched = ctx
                    .repo
                    .get_user(&uid)
                    .await?
                    .map(|u| u.display_name)
                    .unwrap_or_else(|| format!("User {uid}"));
                name_cache.insert(uid.clone(), fetched.clone());
                fetched
            };

            let balance_cents = balances.get(&uid).copied().unwrap_or(0);
            let has_pending_claim = pending_users.contains(uid.as_str());
            display_rows.push(OwnedMemberDisplay {
                user_id: uid,
                display_name,
                balance_cents,
                has_pending_claim,
            });
        }
        owned_members_per_plan.push(display_rows);
    }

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
            let short = truncate_plan_label(&rec.plan.name, 14);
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
        "🔔 Enable DM Reminders",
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
            "Use /credit inside a group chat by replying to a member's message (e.g., <code>/credit 21.00</code>).",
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
            "Reply to a member's message with <code>/credit &lt;amount&gt;</code> (e.g., <code>/credit 21.00</code>).",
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
            "Invalid amount. Usage: reply to a member's message with <code>/credit 21.00</code> (optionally followed by a plan name).",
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
            "No active plans in this chat yet. Use /newplan first.",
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
                    "No non-archived plan named <b>{}</b> found in this chat.",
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
                    "Only the plan host can record credits.",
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
                        "Multiple active plans found. Specify the plan name: <code>/credit {} &lt;plan name&gt;</code>\n{}",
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
                "Only the plan host can record credits for <b>{}</b>.",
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
    ctx.repo
        .upsert_user(
            &target_id_str,
            &target_name,
            target_user.username.as_deref(),
            None,
            None,
            ctx.now_iso,
        )
        .await?;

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

    send_html(
        ctx,
        &chat_id_str,
        &format!(
            "💳 Credited <b>{}</b> to <a href=\"tg://user?id={}\">{}</a> on <b>{}</b>.\nUpdated balance: {balance_summary}.",
            format_sgd(amount_i64),
            target_user.id,
            escape_html(&target_name),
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
            "No active or paused plans in this chat. Use /newplan to create one."
        } else {
            "Only the plan host can edit plans in this chat."
        };
        send_html(ctx, &chat_id_str, text, Some(msg.message_id), None).await?;
        return Ok(());
    }

    let mut lines = Vec::with_capacity(hosted.len() + 1);
    lines.push("<b>Edit Plans</b> — choose an action below:".to_string());
    for rec in &hosted {
        let status = match rec.plan.status {
            PlanStatus::Active => "Active",
            PlanStatus::Paused => "Paused",
            PlanStatus::Archived => "Archived",
        };
        let total = i64::try_from(rec.plan.total_cents)
            .map(format_sgd)
            .unwrap_or_else(|_| {
                format!(
                    "S${}.{:02}",
                    rec.plan.total_cents / 100,
                    rec.plan.total_cents % 100
                )
            });
        lines.push(format!(
            "• <b>{}</b> [{}] — <b>{}</b>",
            escape_html(&rec.plan.name),
            status,
            total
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
        let members = ctx.repo.list_plan_members(&rec.plan.id).await?;
        let is_active_member = members
            .iter()
            .any(|m| m.user_id == caller_id_str && m.status == MemberStatus::Active);
        if is_active_member {
            ctx.repo
                .set_member_snooze(&rec.plan.id, &caller_id_str, snoozed_until, ctx.now_iso)
                .await?;
            snoozed_count += 1;
        }
    }

    if snoozed_count == 0 {
        send_html(
            ctx,
            &chat_id_str,
            "You are not an active member of any active or paused plans in this chat.",
            Some(msg.message_id),
            None,
        )
        .await?;
    } else {
        send_html(
            ctx,
            &chat_id_str,
            &format!(
                "😴 Reminders snoozed for 48 hours (until <code>{snoozed_until}</code> SGT) across {snoozed_count} plan(s)."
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
    let export = ctx.repo.export_chat_ledger(&chat_id_str).await?;
    let csv = export.to_csv();

    ctx.api
        .send_document(SendDocumentRequest {
            chat_id: chat_id_str,
            bytes: csv.into_bytes(),
            filename: "cenvy-ledger.csv".to_string(),
            mime_type: "text/csv".to_string(),
            caption: Some(format!(
                "📄 Ledger export ({} entries). All PayNow proxies are masked.",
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
                    "⚠️ You still host non-archived plan(s). Please archive them first via /editplan before running /forget:\n{}",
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
                "🧹 Your personal profile has been erased, DM reminders disabled, memberships removed, and archived PayNow details redacted.",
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
    ctx.repo.delete_setup_session(&sess_key).await?;

    let text = if existed {
        "Setup cancelled."
    } else {
        "No active setup session to cancel."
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
        "<b>Cenvy Commands</b>\n\
         • /newplan — create a recurring PayNow split plan (in group)\n\
         • /status — view active plans &amp; balances\n\
         • /credit &lt;amount&gt; — host replies to a member to credit a prepayment\n\
         • /editplan — host edits price, pauses/resumes, or archives a plan\n\
         • /snooze — snooze your reminders for 48 hours\n\
         • /export — export chat ledger as CSV\n\
         • /forget — PDPA erasure of your personal data\n\
         • /cancel — abort an in-progress setup flow\n\
         • /help — show this help message",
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
        let credit = i128::from(balance_cents).abs();
        let dollars = credit / 100;
        let rem = credit % 100;
        format!("credit <b>S${dollars}.{rem:02}</b>")
    } else {
        "<b>settled</b>".to_string()
    }
}

fn truncate_plan_label(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
