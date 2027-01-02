//! What is kept about the past: activity, the CSV export, and erasing a person.

use super::rows::{opt_str_value, parse_activity_log_row, parse_exported_ledger_row};
use super::{
    ActivityLogInput, ActivityLogRecord, CenvyRepository, ChatLedgerExport, ERASED_NAME,
    ForgetResult, MAX_ACTIVITY_LOGS_PER_PLAN,
};
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement, SqlValue};

impl<E: SqlExecutor> CenvyRepository<E> {
    /// Atomically inserts a plan activity log event and prunes older rows for that plan
    /// beyond [`MAX_ACTIVITY_LOGS_PER_PLAN`].
    pub async fn record_activity(&self, input: &ActivityLogInput) -> Result<(), StorageError> {
        let insert_stmt = SqlStatement::new(
            "INSERT INTO activity_logs (
                id, plan_id, event_type, actor_user_id, target_user_id, amount_cents, detail, created_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                SqlValue::Text(input.id.clone()),
                SqlValue::Text(input.plan_id.clone()),
                SqlValue::Text(input.event_type.clone()),
                opt_str_value(input.actor_user_id.as_deref()),
                opt_str_value(input.target_user_id.as_deref()),
                input.amount_cents.map_or(SqlValue::Null, SqlValue::Int),
                opt_str_value(input.detail.as_deref()),
                SqlValue::Text(input.created_at.clone()),
            ],
        );
        let prune_stmt = SqlStatement::new(
            "DELETE FROM activity_logs
             WHERE plan_id = ?
               AND id NOT IN (
                   SELECT id FROM activity_logs
                   WHERE plan_id = ?
                   ORDER BY created_at DESC, rowid DESC
                   LIMIT ?
               )",
            vec![
                SqlValue::Text(input.plan_id.clone()),
                SqlValue::Text(input.plan_id.clone()),
                SqlValue::Int(MAX_ACTIVITY_LOGS_PER_PLAN as i64),
            ],
        );
        self.exec.batch(&[insert_stmt, prune_stmt]).await?;
        Ok(())
    }

    /// Lists the most recent activity log rows for a plan (newest first), with `limit` clamped
    /// to `1..=MAX_ACTIVITY_LOGS_PER_PLAN`.
    pub async fn list_recent_activity(
        &self,
        plan_id: &str,
        limit: usize,
    ) -> Result<Vec<ActivityLogRecord>, StorageError> {
        let clamped = i64::try_from(limit.clamp(1, MAX_ACTIVITY_LOGS_PER_PLAN))
            .unwrap_or(MAX_ACTIVITY_LOGS_PER_PLAN as i64);
        let rows = self
            .exec
            .query_all(
                "SELECT id, plan_id, event_type, actor_user_id, target_user_id, amount_cents, detail, created_at
                 FROM activity_logs
                 WHERE plan_id = ?
                 ORDER BY created_at DESC, rowid DESC
                 LIMIT ?",
                &[SqlValue::Text(plan_id.to_owned()), SqlValue::Int(clamped)],
            )
            .await?;

        rows.iter().map(parse_activity_log_row).collect()
    }

    /// Exports all ledger entries for a chat using only masked PayNow proxies (never encrypted or plaintext).
    pub async fn export_chat_ledger(
        &self,
        chat_id: &str,
    ) -> Result<ChatLedgerExport, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT p.id, p.name, p.paynow_proxy_mask,
                        l.id, l.cycle_id, l.member_user_id, l.kind, l.amount_cents, l.note, l.created_at
                 FROM ledger_entries l
                 INNER JOIN plans p ON p.id = l.plan_id
                 WHERE p.chat_id = ?
                 ORDER BY l.created_at ASC, p.id ASC, l.rowid ASC",
                &[SqlValue::Text(chat_id.to_owned())],
            )
            .await?;

        let exported_rows = rows
            .iter()
            .map(parse_exported_ledger_row)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ChatLedgerExport {
            chat_id: chat_id.to_owned(),
            rows: exported_rows,
        })
    }

    /// Anonymizes a user's personal profile, marks all their plan memberships removed, and redacts
    /// PayNow proxies on their archived plans. Blocks if the user still hosts any non-archived
    /// (`'active'` or `'paused'`) plan.
    pub async fn forget_user(
        &self,
        telegram_user_id: &str,
        now_iso: &str,
    ) -> Result<ForgetResult, StorageError> {
        let active_rows = self
            .exec
            .query_all(
                "SELECT name FROM plans WHERE host_user_id = ? AND status != 'archived' ORDER BY created_at ASC, id ASC",
                &[SqlValue::Text(telegram_user_id.to_owned())],
            )
            .await?;

        if !active_rows.is_empty() {
            let plan_names = active_rows
                .iter()
                .map(|row| row.get_str(0).map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(ForgetResult::BlockedByActivePlans { plan_names });
        }

        let statements = [
            SqlStatement::new(
                "UPDATE plans
                 SET paynow_proxy_enc = '', paynow_proxy_mask = 'REDACTED', updated_at = ?
                 WHERE host_user_id = ? AND status = 'archived'
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
            SqlStatement::new(
                "UPDATE plan_members
                 SET status = 'removed', nickname = NULL, snoozed_until = NULL, updated_at = ?
                 WHERE user_id = ?
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
            SqlStatement::new(
                "DELETE FROM outbox_messages
                 WHERE status IN ('pending', 'failed') AND chat_id = ?
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
            // Queued group messages name their members. A card without text is written again from
            // the current data when it is sent.
            SqlStatement::new(
                "UPDATE outbox_messages SET payload_json = ''
                 WHERE status IN ('pending', 'failed')
                   AND (dedupe_key LIKE 'bill:%' OR dedupe_key LIKE 'rem:%')
                   AND chat_id IN (
                       SELECT chat_id FROM plans WHERE host_user_id = ?
                       UNION
                       SELECT p.chat_id FROM plan_members m
                       INNER JOIN plans p ON p.id = m.plan_id
                       WHERE m.user_id = ?
                   )
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
            SqlStatement::new(
                "UPDATE outbox_messages SET payload_json = ''
                 WHERE status IN ('pending', 'failed')
                   AND EXISTS (
                       SELECT 1 FROM payment_claims pc
                       WHERE pc.member_user_id = ?
                         AND (outbox_messages.dedupe_key = 'claim:' || pc.id
                           OR substr(outbox_messages.dedupe_key, 1, length(pc.id) + 7) = 'claim:' || pc.id || ':')
                   )
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
            SqlStatement::new(
                "DELETE FROM setup_sessions
                 WHERE instr(key, ':') > 0
                   AND substr(key, instr(key, ':') + 1) = ?
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
            SqlStatement::new(
                "UPDATE payment_claims
                 SET proof_file_id = NULL
                 WHERE member_user_id = ?
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
            SqlStatement::new(
                "DELETE FROM group_presence
                 WHERE user_id = ?
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
            SqlStatement::new(
                "UPDATE users
                 SET display_name = ?, username = NULL, dm_enabled = 0, privacy_accepted_at = NULL,
                     updated_at = ?
                 WHERE telegram_user_id = ?
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(ERASED_NAME.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
        ];

        let mut counts = self.exec.batch(&statements).await?;
        if counts.iter().all(|&c| c == 0) {
            let post_rows = self
                .exec
                .query_all(
                    "SELECT name FROM plans WHERE host_user_id = ? AND status != 'archived' ORDER BY created_at ASC, id ASC",
                    &[SqlValue::Text(telegram_user_id.to_owned())],
                )
                .await?;
            if !post_rows.is_empty() {
                let plan_names = post_rows
                    .iter()
                    .map(|row| row.get_str(0).map(str::to_owned))
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(ForgetResult::BlockedByActivePlans { plan_names });
            }
            // If a plan was created and archived in between, the guarded batch skipped erasure;
            // retry once if any personal data remains across users, plans, members, or presence.
            let still_present = self
                .exec
                .query_one(
                    "SELECT 1 WHERE EXISTS (
                         SELECT 1 FROM users
                         WHERE telegram_user_id = ?1
                           AND (display_name != ?2 OR username IS NOT NULL OR dm_enabled != 0 OR privacy_accepted_at IS NOT NULL)
                     ) OR EXISTS (
                         SELECT 1 FROM plans
                         WHERE host_user_id = ?1 AND status = 'archived' AND paynow_proxy_enc != ''
                     ) OR EXISTS (
                         SELECT 1 FROM plan_members
                         WHERE user_id = ?1 AND (status != 'removed' OR nickname IS NOT NULL OR snoozed_until IS NOT NULL)
                     ) OR EXISTS (
                         SELECT 1 FROM group_presence WHERE user_id = ?1
                     )",
                    &[
                        SqlValue::Text(telegram_user_id.to_owned()),
                        SqlValue::Text(ERASED_NAME.to_owned()),
                    ],
                )
                .await?;
            if still_present.is_some() {
                counts = self.exec.batch(&statements).await?;
                if counts.iter().all(|&c| c == 0) {
                    let retry_rows = self
                        .exec
                        .query_all(
                            "SELECT name FROM plans WHERE host_user_id = ? AND status != 'archived' ORDER BY created_at ASC, id ASC",
                            &[SqlValue::Text(telegram_user_id.to_owned())],
                        )
                        .await?;
                    if !retry_rows.is_empty() {
                        let plan_names = retry_rows
                            .iter()
                            .map(|row| row.get_str(0).map(str::to_owned))
                            .collect::<Result<Vec<_>, _>>()?;
                        return Ok(ForgetResult::BlockedByActivePlans { plan_names });
                    }
                }
            }
        }
        // The write-ahead log still holds the old rows. Emptying it can wait if this fails.
        let _ = self
            .exec
            .query_all("PRAGMA wal_checkpoint(TRUNCATE)", &[])
            .await;
        Ok(ForgetResult::Forgotten)
    }
}

pub(super) fn push_csv_text_field(out: &mut String, field: &str) {
    if field.starts_with(['=', '+', '-', '@', '\t', '\r', '\n'])
        || field.trim_start().starts_with(['=', '+', '-', '@'])
    {
        let mut prefixed = String::with_capacity(field.len() + 1);
        prefixed.push('\'');
        prefixed.push_str(field);
        push_csv_field(out, &prefixed);
    } else {
        push_csv_field(out, field);
    }
}

pub(super) fn push_csv_field(out: &mut String, field: &str) {
    if field.contains([',', '"', '\r', '\n']) {
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}
