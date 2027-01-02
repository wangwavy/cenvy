//! Messages waiting to be sent, and which reminders went out.

use std::collections::BTreeMap;

use super::rows::{bool_to_i64, i64_to_u16, opt_str_value, parse_outbox_row};
use super::{CenvyRepository, OutboxMessageRecord, OutboxOutcome, QueuedMessage, ReminderLogEntry};
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement, SqlValue};

impl<E: SqlExecutor> CenvyRepository<E> {
    /// Enqueues an outbound Telegram API request with idempotent `dedupe_key` deduplication.
    ///
    /// Returns `Ok(true)` if newly queued, or `Ok(false)` if an entry with the same `dedupe_key`
    /// (or `id`) already exists.
    pub async fn enqueue_outbox(
        &self,
        id: &str,
        dedupe_key: &str,
        chat_id: &str,
        method: &str,
        payload_json: &str,
        now_iso: &str,
    ) -> Result<bool, StorageError> {
        let result = self
            .exec
            .execute(
                "INSERT INTO outbox_messages (
                    id, dedupe_key, chat_id, method, payload_json,
                    status, attempts, next_attempt_at, last_error, created_at, sent_at
                ) VALUES (?, ?, ?, ?, ?, 'pending', 0, ?, NULL, ?, NULL)",
                &[
                    SqlValue::Text(id.to_owned()),
                    SqlValue::Text(dedupe_key.to_owned()),
                    SqlValue::Text(chat_id.to_owned()),
                    SqlValue::Text(method.to_owned()),
                    SqlValue::Text(payload_json.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                ],
            )
            .await;

        match result {
            Ok(_) => Ok(true),
            Err(StorageError::UniqueViolation) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Returns whether a message with this `dedupe_key` (or a `<dedupe_key>:<ts>` retry row) is
    /// still waiting to be sent. Uses a binary-collated B-tree range seek on `UNIQUE(dedupe_key)`.
    pub async fn is_message_waiting(&self, dedupe_key: &str) -> Result<bool, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT 1 FROM outbox_messages
                 WHERE (dedupe_key = ?1 OR (dedupe_key >= ?1 || ':' AND dedupe_key < ?1 || ';'))
                   AND status = 'pending'
                 LIMIT 1",
                &[SqlValue::Text(dedupe_key.to_owned())],
            )
            .await?;
        Ok(row.is_some())
    }

    /// Returns whether a message with the exact `dedupe_key` (ignoring child `<key>:*` rows) is
    /// still waiting to be sent.
    pub async fn is_exact_message_waiting(&self, dedupe_key: &str) -> Result<bool, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT 1 FROM outbox_messages
                 WHERE dedupe_key = ? AND status = 'pending'
                 LIMIT 1",
                &[SqlValue::Text(dedupe_key.to_owned())],
            )
            .await?;
        Ok(row.is_some())
    }

    /// Lists due pending outbox messages whose `next_attempt_at` is at or before `now_iso`.
    pub async fn claim_due_outbox(
        &self,
        now_iso: &str,
        limit: usize,
    ) -> Result<Vec<OutboxMessageRecord>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).map_err(|_| {
            StorageError::InvalidData("claim_due_outbox limit overflows i64".into())
        })?;

        let rows = self
            .exec
            .query_all(
                "SELECT id, dedupe_key, chat_id, method, payload_json, status, attempts,
                        next_attempt_at, last_error, created_at, unsure
                 FROM outbox_messages
                 WHERE status = 'pending' AND next_attempt_at <= ?
                 ORDER BY next_attempt_at ASC, created_at ASC, rowid ASC
                 LIMIT ?",
                &[SqlValue::Text(now_iso.to_owned()), SqlValue::Int(limit_i64)],
            )
            .await?;

        rows.iter().map(parse_outbox_row).collect()
    }

    /// Claims due pending outbox messages and atomically leases them until `lease_until_iso`
    /// by advancing `next_attempt_at` inside a single conditional batch. If the process stops
    /// before a message has its outcome, the message is sent again after the lease.
    pub async fn claim_due_outbox_with_lease(
        &self,
        now_iso: &str,
        lease_until_iso: &str,
        limit: usize,
    ) -> Result<Vec<OutboxMessageRecord>, StorageError> {
        let candidates = self.claim_due_outbox(now_iso, limit).await?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let statements: Vec<SqlStatement> = candidates
            .iter()
            .map(|msg| {
                SqlStatement::new(
                    "UPDATE outbox_messages
                     SET next_attempt_at = ?
                     WHERE id = ? AND status = 'pending' AND next_attempt_at <= ?
                       AND chat_id = ? AND payload_json = ?",
                    vec![
                        SqlValue::Text(lease_until_iso.to_owned()),
                        SqlValue::Text(msg.id.clone()),
                        SqlValue::Text(now_iso.to_owned()),
                        SqlValue::Text(msg.chat_id.clone()),
                        SqlValue::Text(msg.payload_json.clone()),
                    ],
                )
            })
            .collect();

        let counts = self.exec.batch(&statements).await?;
        let mut claimed = Vec::with_capacity(candidates.len());
        for (mut msg, affected) in candidates.into_iter().zip(counts) {
            if affected == 1 {
                msg.next_attempt_at = lease_until_iso.to_owned();
                claimed.push(msg);
            }
        }
        Ok(claimed)
    }

    /// Closes a message that must never be sent twice, right before it is sent. Its outcome opens
    /// it again if it has to be tried once more.
    pub async fn close_before_sending(&self, id: &str) -> Result<(), StorageError> {
        self.exec
            .execute(
                "UPDATE outbox_messages
                 SET status = 'failed', last_error = 'stopped while sending'
                 WHERE id = ? AND status = 'pending'",
                &[SqlValue::Text(id.to_owned())],
            )
            .await?;
        Ok(())
    }

    /// Takes back a queued message (and any `<dedupe_key>:<ts>` retry rows) that is no longer
    /// needed.
    pub async fn drop_waiting_message(&self, dedupe_key: &str) -> Result<(), StorageError> {
        self.exec
            .execute(
                "DELETE FROM outbox_messages
                 WHERE (dedupe_key = ?1 OR (dedupe_key >= ?1 || ':' AND dedupe_key < ?1 || ';'))
                   AND status IN ('pending', 'failed')",
                &[SqlValue::Text(dedupe_key.to_owned())],
            )
            .await?;
        Ok(())
    }

    /// Applies outbox delivery outcomes and disables DMs for the specified users in one atomic batch.
    pub async fn apply_outbox_outcomes_and_disable_dms(
        &self,
        outcomes: &[OutboxOutcome],
        disable_dm_user_ids: &[String],
        now_iso: &str,
    ) -> Result<(), StorageError> {
        if outcomes.is_empty() && disable_dm_user_ids.is_empty() {
            return Ok(());
        }

        let mut statements = Vec::with_capacity(outcomes.len() + disable_dm_user_ids.len());
        for outcome in outcomes {
            match outcome {
                OutboxOutcome::Sent { id, now_iso } => {
                    statements.push(SqlStatement::new(
                        "UPDATE outbox_messages SET status = 'sent', sent_at = ?, payload_json = '' WHERE id = ? AND status != 'sent'",
                        vec![SqlValue::Text(now_iso.clone()), SqlValue::Text(id.clone())],
                    ));
                }
                OutboxOutcome::BillingCardPosted {
                    plan_id,
                    cycle_key,
                    message_id,
                } => {
                    statements.push(SqlStatement::new(
                        "UPDATE billing_cycles SET summary_message_id = ?
                         WHERE plan_id = ? AND cycle_key = ?",
                        vec![
                            SqlValue::Int(*message_id),
                            SqlValue::Text(plan_id.clone()),
                            SqlValue::Text(cycle_key.clone()),
                        ],
                    ));
                }
                OutboxOutcome::Drop { id } => {
                    statements.push(SqlStatement::new(
                        "DELETE FROM outbox_messages WHERE id = ? AND status != 'sent'",
                        vec![SqlValue::Text(id.clone())],
                    ));
                }
                OutboxOutcome::Release {
                    id,
                    next_attempt_at,
                } => {
                    statements.push(SqlStatement::new(
                        "UPDATE outbox_messages
                         SET status = 'pending', next_attempt_at = ?, last_error = NULL
                         WHERE id = ?
                           AND (status = 'pending'
                             OR (status = 'failed' AND last_error = 'stopped while sending'))",
                        vec![
                            SqlValue::Text(next_attempt_at.clone()),
                            SqlValue::Text(id.clone()),
                        ],
                    ));
                }
                OutboxOutcome::Reschedule {
                    id,
                    next_attempt_at,
                    error,
                    unsure,
                    mark_failed,
                } => {
                    let next_status = if *mark_failed { "failed" } else { "pending" };
                    let guard = if *mark_failed {
                        "WHERE id = ? AND status != 'sent'"
                    } else {
                        "WHERE id = ? AND (status = 'pending' OR (status = 'failed' AND last_error = 'stopped while sending'))"
                    };
                    statements.push(SqlStatement::new(
                        format!(
                            "UPDATE outbox_messages
                             SET attempts = attempts + 1,
                                 unsure = unsure + ?,
                                 next_attempt_at = ?,
                                 last_error = ?,
                                 payload_json = CASE WHEN ? = 'failed' THEN '' ELSE payload_json END,
                                 status = ?
                             {guard}"
                        ),
                        vec![
                            SqlValue::Int(bool_to_i64(*unsure)),
                            SqlValue::Text(next_attempt_at.clone()),
                            SqlValue::Text(error.clone()),
                            SqlValue::Text(next_status.to_owned()),
                            SqlValue::Text(next_status.to_owned()),
                            SqlValue::Text(id.clone()),
                        ],
                    ));
                }
            }
        }

        for user_id in disable_dm_user_ids {
            statements.push(SqlStatement::new(
                "UPDATE users SET dm_enabled = 0, updated_at = ? WHERE telegram_user_id = ?",
                vec![
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(user_id.clone()),
                ],
            ));
        }

        self.exec.batch(&statements).await?;
        Ok(())
    }

    /// Saves which members a reminder covers and queues its `messages` in one transaction, so
    /// neither can exist without the other.
    pub async fn record_reminders(
        &self,
        entries: &[ReminderLogEntry],
        messages: &[QueuedMessage],
        now_iso: &str,
    ) -> Result<(), StorageError> {
        let logs = entries.iter().map(|entry| {
            SqlStatement::new(
                "INSERT OR REPLACE INTO reminder_logs (plan_id, cycle_id, member_user_id, offset_days, sent_at)
                 VALUES (?, ?, ?, ?, ?)",
                vec![
                    SqlValue::Text(entry.plan_id.clone()),
                    SqlValue::Text(entry.cycle_id.clone()),
                    SqlValue::Text(entry.member_user_id.clone()),
                    SqlValue::Int(i64::from(entry.offset_days)),
                    SqlValue::Text(now_iso.to_owned()),
                ],
            )
        });
        let queue = messages
            .iter()
            .map(|msg| queue_message_statement(msg, now_iso, None));
        let statements: Vec<SqlStatement> = logs.chain(queue).collect();
        if !statements.is_empty() {
            self.exec.batch(&statements).await?;
        }
        Ok(())
    }

    /// Lists the reminders recorded for `cycle_id` as `(member_user_id, offset_days)`, each with
    /// the time it was last sent.
    pub async fn list_sent_reminder_offsets(
        &self,
        cycle_id: &str,
    ) -> Result<BTreeMap<(String, u16), String>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT member_user_id, offset_days, sent_at
                 FROM reminder_logs
                 WHERE cycle_id = ?",
                &[SqlValue::Text(cycle_id.to_owned())],
            )
            .await?;

        let mut sent = BTreeMap::new();
        for row in &rows {
            let member_user_id = row.get_str(0)?.to_owned();
            let offset_days = i64_to_u16(row.get_i64(1)?, "offset_days")?;
            sent.insert((member_user_id, offset_days), row.get_str(2)?.to_owned());
        }
        Ok(sent)
    }
}

/// Builds the insert for a queued message. With `only_with_cycle`, it does nothing unless that
/// billing cycle exists.
pub(super) fn queue_message_statement(
    msg: &QueuedMessage,
    now_iso: &str,
    only_with_cycle: Option<&str>,
) -> SqlStatement {
    let cycle = opt_str_value(only_with_cycle);
    SqlStatement::new(
        "INSERT OR IGNORE INTO outbox_messages (
            id, dedupe_key, chat_id, method, payload_json,
            status, attempts, next_attempt_at, last_error, created_at, sent_at
        )
        SELECT ?, ?, ?, ?, ?, 'pending', 0, ?, NULL, ?, NULL
        WHERE ? IS NULL OR EXISTS (SELECT 1 FROM billing_cycles WHERE id = ?)",
        vec![
            SqlValue::Text(msg.id.clone()),
            SqlValue::Text(msg.dedupe_key.clone()),
            SqlValue::Text(msg.chat_id.clone()),
            SqlValue::Text(msg.method.clone()),
            SqlValue::Text(msg.payload_json.clone()),
            SqlValue::Text(msg.next_attempt_at.clone()),
            SqlValue::Text(now_iso.to_owned()),
            cycle.clone(),
            cycle,
        ],
    )
}
