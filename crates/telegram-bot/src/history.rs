//! The Recent Activity screen of a plan.

use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{LedgerEntryKind, compute_member_balances};
use storage::{ActivityLogRecord, MAX_ACTIVITY_LOGS_PER_PLAN, SqlExecutor};

use crate::access::{is_other_group, may_see_plan};

use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{
    escape_html, format_sgd, format_sgt_timestamp_from_iso, member_label, month_label,
};
use crate::replies::{answer_callback, edit_or_send, send_private_reply_for_callback};
use crate::setup_flow::back_to_plan_button;
use crate::telegram_api::{InlineKeyboardMarkup, ReplyMarkup, TelegramApi, TelegramCallbackQuery};

const MAX_ACTIVITY_DISPLAY_EVENTS: usize = 15;
const MAX_ACTIVITY_HTML_CHARS: usize = 3_800;

pub(crate) async fn handle_history_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    edit_message_id: Option<i64>,
    answered: &mut bool,
) -> Result<(), BotError> {
    let plan_record = ctx.repo.get_plan(plan_id).await?;
    let Some(plan_record) = plan_record.filter(|rec| !is_other_group(cq, &rec.plan)) else {
        return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
    };
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let user_id = cq.from.id.to_string();
    let mut cached_entries = None;
    if !may_see_plan(cq, &plan_record.plan, &members, 0) {
        let entries = ctx.repo.list_ledger_entries(plan_id).await?;
        let balances = compute_member_balances(&entries)?;
        let balance = balances.get(&user_id).copied().unwrap_or(0);
        if !may_see_plan(cq, &plan_record.plan, &members, balance) {
            return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
        }
        cached_entries = Some(entries);
    }

    let is_host = user_id == plan_record.plan.host_user_id;
    let (tap_chat_id, tap_is_private) = match &cq.message {
        Some(m) => (m.chat.id, m.chat.chat_type == "private"),
        None => (cq.from.id, true),
    };
    // As on the status screen: in their own chat, a member sees only what is about them.
    let sees_only_self = tap_is_private && !is_host;
    let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;

    let fetch_limit = if sees_only_self {
        MAX_ACTIVITY_LOGS_PER_PLAN
    } else {
        MAX_ACTIVITY_DISPLAY_EVENTS
    };
    let raw_activity = ctx.repo.list_recent_activity(plan_id, fetch_limit).await?;

    let header = format!(
        "<b>📜 Recent Activity — {}</b>",
        escape_html(&plan_record.plan.name)
    );

    let rendered_text = if !raw_activity.is_empty() {
        let visible: Vec<ActivityLogRecord> = if sees_only_self {
            raw_activity
                .into_iter()
                .filter(|row| {
                    row.target_user_id.as_deref() == Some(user_id.as_str())
                        || row.actor_user_id.as_deref() == Some(user_id.as_str())
                        || matches!(
                            row.event_type.as_str(),
                            "plan_created"
                                | "cycle_billed"
                                | "plan_paused"
                                | "plan_resumed"
                                | "bill_skipped"
                                | "bill_rewound"
                                | "moved"
                        )
                })
                .take(MAX_ACTIVITY_DISPLAY_EVENTS)
                .collect()
        } else {
            raw_activity
                .into_iter()
                .take(MAX_ACTIVITY_DISPLAY_EVENTS)
                .collect()
        };

        let mut uid_set: BTreeSet<&str> = BTreeSet::new();
        for row in &visible {
            if let Some(uid) = row.actor_user_id.as_deref() {
                uid_set.insert(uid);
            }
            if let Some(uid) = row.target_user_id.as_deref() {
                uid_set.insert(uid);
            }
        }
        let uid_refs: Vec<&str> = uid_set.into_iter().collect();
        let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;

        if visible.is_empty() {
            format!("{header}\nNo activity yet.")
        } else {
            let mut body_lines = Vec::with_capacity(visible.len());
            let mut total_chars = header.chars().count();
            // Reserve space for the cut-off footer so final HTML stays <= MAX_ACTIVITY_HTML_CHARS.
            let footer_reserve = 64usize;
            for row in &visible {
                let line = format_activity_log_line(row, &users_by_id, &nicknames);
                let line_chars = line.chars().count() + 1;
                if total_chars + line_chars + footer_reserve > MAX_ACTIVITY_HTML_CHARS
                    && !body_lines.is_empty()
                {
                    break;
                }
                total_chars += line_chars;
                body_lines.push(line);
            }
            let shown = body_lines.len();
            format!(
                "{header}\n{}\n\n<i>Latest {shown} changes, Singapore time</i>",
                body_lines.join("\n"),
            )
        }
    } else {
        // Legacy pre-0004 fallback: render latest 15 ledger_entries with SGT timestamps & nicknames.
        let entries = match cached_entries {
            Some(entries) => entries,
            None => ctx.repo.list_ledger_entries(plan_id).await?,
        };
        let recent: Vec<_> = if sees_only_self {
            entries
                .into_iter()
                .rev()
                .filter(|entry| entry.member_user_id == user_id)
                .take(MAX_ACTIVITY_DISPLAY_EVENTS)
                .collect()
        } else {
            entries
                .into_iter()
                .rev()
                .take(MAX_ACTIVITY_DISPLAY_EVENTS)
                .collect()
        };

        let uid_refs: Vec<&str> = recent.iter().map(|e| e.member_user_id.as_str()).collect();
        let users_by_id = ctx.repo.get_users_by_ids(&uid_refs).await?;

        if recent.is_empty() {
            format!("{header}\nNo activity yet.")
        } else {
            let mut body_lines = Vec::with_capacity(recent.len());
            let mut total_chars = header.chars().count();
            let footer_reserve = 64usize;
            for entry in &recent {
                let ts = format_sgt_timestamp_from_iso(&entry.created_at);
                let name = member_label(
                    &entry.member_user_id,
                    nicknames.get(&entry.member_user_id).map(String::as_str),
                    users_by_id.get(&entry.member_user_id),
                );
                let kind = match entry.kind {
                    LedgerEntryKind::Debit => "billed",
                    LedgerEntryKind::OneOffDebit => "one-off",
                    LedgerEntryKind::PaymentConfirmed => "paid",
                    LedgerEntryKind::CreditPrepay => "credited",
                    LedgerEntryKind::Adjustment => "adjusted",
                };
                let line = format!(
                    "• <code>{}</code> {}: {kind} <b>{}</b>",
                    escape_html(&ts),
                    escape_html(&name),
                    format_sgd(entry.amount_cents),
                );
                let line_chars = line.chars().count() + 1;
                if total_chars + line_chars + footer_reserve > MAX_ACTIVITY_HTML_CHARS
                    && !body_lines.is_empty()
                {
                    break;
                }
                total_chars += line_chars;
                body_lines.push(line);
            }
            let shown = body_lines.len();
            format!(
                "{header}\n{}\n\n<i>Latest {shown} changes, Singapore time</i>",
                body_lines.join("\n"),
            )
        }
    };

    let back = back_to_plan_button(plan_id);
    let back_kb = back.map(|btn| InlineKeyboardMarkup::new(vec![vec![btn]]));
    if let Some(mid) = edit_message_id.filter(|_| tap_is_private) {
        edit_or_send(ctx, &tap_chat_id.to_string(), mid, rendered_text, back_kb).await?;
    } else {
        send_private_reply_for_callback(
            ctx,
            tap_chat_id,
            tap_is_private,
            Some(cq.from.id),
            Some(&cq.id),
            &rendered_text,
            None,
            back_kb.map(ReplyMarkup::InlineKeyboard),
            true,
        )
        .await?;
    }
    answer_callback(ctx, &cq.id, "", false, answered).await
}

fn format_activity_log_line(
    row: &ActivityLogRecord,
    users_by_id: &BTreeMap<String, storage::UserRecord>,
    nicknames: &BTreeMap<String, String>,
) -> String {
    let ts = escape_html(&format_sgt_timestamp_from_iso(&row.created_at));
    let resolve = |uid: Option<&str>| -> String {
        let Some(id) = uid else {
            return "Member".to_string();
        };
        escape_html(&member_label(
            id,
            nicknames.get(id).map(String::as_str),
            users_by_id.get(id),
        ))
    };
    let target = || resolve(row.target_user_id.as_deref());
    let amt = row.amount_cents.map(format_sgd);
    let detail = row.detail.as_deref().map(escape_html);

    let body = match row.event_type.as_str() {
        "plan_created" => match amt {
            Some(a) => format!("✨ Plan created (<b>{a}</b>)"),
            None => "✨ Plan created".to_string(),
        },
        "plan_edited" => match (detail, amt) {
            (Some(d), Some(a)) => format!("✏️ Edited {d} (<b>{a}</b>)"),
            (Some(d), None) => format!("✏️ Edited {d}"),
            (None, Some(a)) => format!("✏️ Plan edited (<b>{a}</b>)"),
            (None, None) => "✏️ Plan edited".to_string(),
        },
        "plan_paused" => "⏸ Plan paused".to_string(),
        "plan_resumed" => "▶️ Plan resumed".to_string(),
        "moved" => match detail {
            Some(group) => format!("👥 Moved to {group}"),
            None => "👥 Moved to a group".to_string(),
        },
        "plan_archived" => "🗄 Plan archived".to_string(),
        "bill_skipped" => match detail {
            Some(d) => format!("⏭ Skipped bill ({d})"),
            None => "⏭ Skipped bill".to_string(),
        },
        "bill_rewound" => match detail {
            Some(d) => format!("⏮ Next bill is sooner ({d})"),
            None => "⏮ Next bill is sooner".to_string(),
        },
        "member_joined" => format!("🙋 {} joined", target()),
        "member_added" => format!("👥 Added {}", target()),
        "member_paused" => format!("⏸ Paused {}", target()),
        "member_resumed" => format!("▶️ Resumed {}", target()),
        "member_removed" => format!("❌ Removed {}", target()),
        "member_left" => format!("🚪 {} left", target()),
        "nickname_set" => {
            if row.detail.as_deref() == Some("cleared") {
                format!("🏷 Cleared nickname for {}", target())
            } else {
                format!("🏷 Updated nickname for {}", target())
            }
        }
        "cycle_billed" => match (detail, amt) {
            (Some(d), Some(a)) => format!("🧾 Billed {} (<b>{a}</b>)", month_label(&d)),
            (Some(d), None) => format!("🧾 Billed {}", month_label(&d)),
            (None, Some(a)) => format!("🧾 Billed (<b>{a}</b>)"),
            (None, None) => "🧾 Billed cycle".to_string(),
        },
        "marked_paid" => match amt {
            Some(a) => format!("✅ Marked {} paid <b>{a}</b>", target()),
            None => format!("✅ Marked {} paid", target()),
        },
        "payment_undone" => match amt {
            Some(a) => format!("↩️ Took back {}'s payment (<b>{a}</b>)", target()),
            None => format!("↩️ Took back {}'s payment", target()),
        },
        "credited" => match amt {
            Some(a) => format!("💳 Logged <b>{a}</b> from {}", target()),
            None => format!("💳 Logged a payment from {}", target()),
        },
        "charged" => match amt {
            Some(a) => format!("➕ Charged {} <b>{a}</b>", target()),
            None => format!("➕ Charged {}", target()),
        },
        "proof_attached" => format!("📸 {} attached proof", target()),
        "claim_submitted" => match amt {
            Some(a) => format!("💸 {} claimed <b>{a}</b>", target()),
            None => format!("💸 {} submitted claim", target()),
        },
        "claim_cancelled" => match amt {
            Some(a) => format!("↩️ {} cancelled claim (<b>{a}</b>)", target()),
            None => format!("↩️ {} cancelled claim", target()),
        },
        "claim_confirmed" => {
            let suffix = if row.detail.as_deref() == Some("adjusted") {
                " (adjusted)"
            } else {
                ""
            };
            match amt {
                Some(a) => format!("✅ {} paid <b>{a}</b>{suffix}", target()),
                None => format!("✅ {} paid{suffix}", target()),
            }
        }
        "claim_rejected" => match amt {
            Some(a) => format!("✗ Rejected {} (<b>{a}</b>)", target()),
            None => format!("✗ Rejected {}", target()),
        },
        "bulk_confirmed" => {
            let count_str = row.detail.as_deref().unwrap_or("multiple");
            let noun = if count_str == "1" {
                "payment"
            } else {
                "payments"
            };
            match amt {
                Some(a) => format!(
                    "✓✓ Confirmed {} {noun} (<b>{a}</b>)",
                    escape_html(count_str)
                ),
                None => format!("✓✓ Confirmed {} {noun}", escape_html(count_str)),
            }
        }
        "reminder_sent" => match detail {
            Some(d) => format!("🔔 Reminded ({d})"),
            None => "🔔 Reminded".to_string(),
        },
        "reminder_failed" if row.target_user_id.is_some() => {
            format!("⚠️ Could not deliver a reminder to {}", target())
        }
        "reminder_failed" => "⚠️ Could not post the reminder in the group".to_string(),
        "bill_failed" if row.target_user_id.is_some() => {
            format!("⚠️ Could not deliver the bill to {}", target())
        }
        "bill_failed" => "⚠️ Could not post the bill in the group".to_string(),
        other => escape_html(other),
    };

    format!("• <code>{ts}</code> {body}")
}
