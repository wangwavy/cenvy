mod bills;
mod claims;
mod members;
mod outbox;
mod plans;
mod presence;
mod records;
mod rows;

pub use presence::{GroupPeople, GroupPresence};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use ledger_core::{Cadence, CivilDate, LedgerEntry, Plan, PlanStatus, RoundingMode};
use paynow_qr::{PayNowProxy, ProxyKind};

use crate::crypto::ProxyCipher;
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement, SqlValue};
use records::{push_csv_field, push_csv_text_field};
use rows::{bool_to_i64, opt_str_value, parse_setup_session_row, parse_user_row};

const INSERT_LEDGER_ENTRY_SQL: &str = "INSERT INTO ledger_entries (
    id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)";

const SELECT_PLAN_COLUMNS: &str =
    "SELECT id, chat_id, name, host_user_id, paynow_proxy_type, paynow_proxy_mask,
    total_cents, cadence, anchor_day, rounding_mode, host_participates,
    reminder_days_json, next_bill_date, cycle_count, status,
    chat_title, split_seats,
    (SELECT MAX(due_date) FROM billing_cycles WHERE billing_cycles.plan_id = plans.id),
    topic_id, skipped_until
FROM plans";

/// Everything a bill is worked out from, as one value: the plan's own settings, its active members
/// and the charges made by hand since the last bill. Part of a query on `plans`.
const BILLING_SNAPSHOT: &str =
    "json_array(status, chat_id, next_bill_date, cycle_count, total_cents,
    cadence, anchor_day, rounding_mode, host_participates, split_seats,
    (SELECT json_group_array(user_id ORDER BY user_id)
        FROM plan_members
        WHERE plan_id = plans.id AND status = 'active'),
    (SELECT json_group_array(id ORDER BY id)
        FROM ledger_entries
        WHERE plan_id = plans.id AND kind = 'debit' AND cycle_id IS NULL))";

/// The name that replaces someone's own once they have erased their data.
pub const ERASED_NAME: &str = "Former Member";

/// Every member of a plan whose ledger says they owe money, as part of a query on `plans`.
const OWING_MEMBERS: &str =
    "SELECT member_user_id FROM ledger_entries WHERE ledger_entries.plan_id = plans.id
     GROUP BY member_user_id
     HAVING SUM(CASE WHEN kind IN ('payment_confirmed', 'credit_prepay') THEN -amount_cents
                     ELSE amount_cents END) > 0";

const SELECT_CLAIM_COLUMNS: &str =
    "SELECT id, plan_id, member_user_id, amount_cents, proof_file_id,
    status, reviewed_by, created_at, reviewed_at
FROM payment_claims";

/// Maximum number of rolling activity log rows retained per plan.
pub const MAX_ACTIVITY_LOGS_PER_PLAN: usize = 100;

/// Input payload for recording a single bounded plan activity log event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityLogInput {
    pub id: String,
    pub plan_id: String,
    pub event_type: String,
    pub actor_user_id: Option<String>,
    pub target_user_id: Option<String>,
    pub amount_cents: Option<i64>,
    pub detail: Option<String>,
    pub created_at: String,
}

/// Stored plan activity log event returned by [`CenvyRepository::list_recent_activity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityLogRecord {
    pub id: String,
    pub plan_id: String,
    pub event_type: String,
    pub actor_user_id: Option<String>,
    pub target_user_id: Option<String>,
    pub amount_cents: Option<i64>,
    pub detail: Option<String>,
    pub created_at: String,
}

/// Stored Telegram user profile and DM opt-in state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRecord {
    pub telegram_user_id: String,
    pub display_name: String,
    pub username: Option<String>,
    pub dm_enabled: bool,
    pub privacy_accepted_at: Option<String>,
}

/// Stored recurring plan configuration paired with non-sensitive PayNow proxy display metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRecord {
    pub plan: Plan,
    pub chat_title: Option<String>,
    pub paynow_proxy_type: ProxyKind,
    pub paynow_proxy_mask: String,
    /// Due date of the newest billing cycle, or `None` when the plan has never been billed.
    pub last_billed_date: Option<CivilDate>,
    /// The forum topic of the group that this plan's messages go to.
    pub topic_id: Option<i64>,
    /// The bill that the host skipped ahead to. Nothing goes out in the months before it.
    pub skipped_until: Option<CivilDate>,
}

impl PlanRecord {
    /// Returns whether the next bill is the one the host skipped ahead to.
    pub fn is_skipping(&self) -> bool {
        let next = self.plan.next_bill_date.cycle_key();
        self.skipped_until
            .is_some_and(|until| until.cycle_key() == next)
    }
}

/// Stored billing cycle record for a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingCycleRecord {
    pub id: String,
    pub plan_id: String,
    pub cycle_key: String,
    pub due_date: CivilDate,
    pub total_cents: u64,
    pub cycle_index: u64,
    pub summary_message_id: Option<i64>,
}

/// Input payload for creating a new recurring splitting plan.
#[derive(Debug, Clone)]
pub struct CreatePlanInput {
    pub id: String,
    pub chat_id: String,
    pub chat_title: Option<String>,
    pub name: String,
    pub host_user_id: String,
    pub proxy: PayNowProxy,
    pub total_cents: u64,
    pub cadence: Cadence,
    pub anchor_day: u8,
    pub rounding_mode: RoundingMode,
    pub host_participates: bool,
    pub split_seats: Option<u32>,
    pub reminder_days: Vec<u16>,
    pub next_bill_date: CivilDate,
    pub now_iso: String,
}

/// Partial update payload for modifying an existing plan.
#[derive(Debug, Clone, Default)]
pub struct PlanPatch {
    pub chat_title: Option<String>,
    pub name: Option<String>,
    pub proxy: Option<PayNowProxy>,
    pub total_cents: Option<u64>,
    pub cadence: Option<Cadence>,
    pub anchor_day: Option<u8>,
    pub rounding_mode: Option<RoundingMode>,
    pub host_participates: Option<bool>,
    pub split_seats: Option<Option<u32>>,
    pub reminder_days: Option<Vec<u16>>,
    pub next_bill_date: Option<CivilDate>,
    pub skipped_until: Option<Option<CivilDate>>,
    pub status: Option<PlanStatus>,
    /// Changes nothing unless this is the plan's next bill date, because the patch was worked out
    /// from it.
    pub only_if_next_bill_is: Option<CivilDate>,
}

/// Atomic input for recording a billing cycle, its member debits, and advancing the plan schedule.
#[derive(Debug, Clone)]
pub struct RecordCycleInput {
    pub cycle_id: String,
    pub plan_id: String,
    pub cycle_key: String,
    pub due_date: CivilDate,
    pub total_cents: u64,
    pub cycle_index: u64,
    pub next_bill_date: CivilDate,
    pub debits: Vec<LedgerEntry>,
    /// What the bill was worked out from. See [`CenvyRepository::billing_snapshot`].
    pub snapshot: String,
    /// The hand charges this bill covers. They become part of the cycle.
    pub charged_ahead_ids: Vec<String>,
    pub now_iso: String,
}

/// Stored Telegram outbound delivery message queued for idempotent processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxMessageRecord {
    pub id: String,
    pub dedupe_key: String,
    pub chat_id: String,
    pub method: String,
    pub payload_json: String,
    pub status: String,
    pub attempts: u32,
    /// How many of the attempts got no usable answer, so that each may have arrived.
    pub unsure: u32,
    pub next_attempt_at: String,
    pub last_error: Option<String>,
    pub created_at: String,
}

/// What came of [`CenvyRepository::record_cycle_with_messages`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordCycleOutcome {
    Recorded,
    /// The plan already has a bill for this month.
    AlreadyBilled,
    /// The plan or its charges changed since they were read. Nothing was saved, so read them again.
    Changed,
}

/// A reminder that counts as sent once it is queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderLogEntry {
    pub plan_id: String,
    pub cycle_id: String,
    pub member_user_id: String,
    pub offset_days: u16,
}

/// A Telegram message queued together with the billing cycle it announces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessage {
    pub id: String,
    pub dedupe_key: String,
    pub chat_id: String,
    pub method: String,
    pub payload_json: String,
    pub next_attempt_at: String,
}

/// Outcome for a single outbox message, applied by
/// [`CenvyRepository::apply_outbox_outcomes_and_disable_dms`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxOutcome {
    Sent {
        id: String,
        now_iso: String,
    },
    Reschedule {
        id: String,
        next_attempt_at: String,
        error: String,
        /// No usable answer came back, so the message may have arrived.
        unsure: bool,
        mark_failed: bool,
    },
    /// The message was not tried after all, so it goes back in the queue as it was.
    Release {
        id: String,
        next_attempt_at: String,
    },
    /// There is no reason to send the message any more, so it is deleted.
    Drop {
        id: String,
    },
    /// The group billing card for `cycle_key` was posted as `message_id`.
    BillingCardPosted {
        plan_id: String,
        cycle_key: String,
        message_id: i64,
    },
}

/// Stored ephemeral multi-step DM or group setup session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupSessionRecord {
    pub key: String,
    pub flow: String,
    pub state_json: String,
    pub expires_at: String,
}

/// Single anonymized/masked ledger row included in a PDPA chat export.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ExportedLedgerRow {
    pub plan_id: String,
    pub plan_name: String,
    pub proxy_mask: String,
    pub entry_id: String,
    pub cycle_id: Option<String>,
    pub member_user_id: String,
    pub kind: String,
    pub amount_cents: i64,
    pub note: Option<String>,
    pub created_at: String,
}

/// PDPA-safe ledger export for a single Telegram chat.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ChatLedgerExport {
    pub chat_id: String,
    pub rows: Vec<ExportedLedgerRow>,
}

impl ChatLedgerExport {
    /// Formats the exported ledger rows as RFC-4180 CSV with CRLF line endings.
    pub fn to_csv(&self) -> String {
        let mut out = String::from(
            "plan_id,plan_name,proxy_mask,entry_id,cycle_id,member_user_id,kind,amount_cents,note,created_at\r\n",
        );

        for row in &self.rows {
            push_csv_field(&mut out, &row.plan_id);
            out.push(',');
            push_csv_text_field(&mut out, &row.plan_name);
            out.push(',');
            push_csv_field(&mut out, &row.proxy_mask);
            out.push(',');
            push_csv_field(&mut out, &row.entry_id);
            out.push(',');
            push_csv_field(&mut out, row.cycle_id.as_deref().unwrap_or(""));
            out.push(',');
            push_csv_field(&mut out, &row.member_user_id);
            out.push(',');
            push_csv_field(&mut out, &row.kind);
            out.push(',');
            let _ = write!(out, "{}", row.amount_cents);
            out.push(',');
            push_csv_text_field(&mut out, row.note.as_deref().unwrap_or(""));
            out.push(',');
            push_csv_field(&mut out, &row.created_at);
            out.push_str("\r\n");
        }

        out
    }
}

/// Outcome of a PDPA `/forget` anonymization request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgetResult {
    Forgotten,
    BlockedByActivePlans { plan_names: Vec<String> },
}

/// Domain repository over a backend-agnostic [`SqlExecutor`] with AES-256-GCM PayNow proxy encryption.
#[derive(Debug, Clone)]
pub struct CenvyRepository<E: SqlExecutor> {
    exec: E,
    cipher: ProxyCipher,
}

impl<E: SqlExecutor> CenvyRepository<E> {
    /// Creates a new repository wrapping `exec` and `cipher`.
    pub fn new(exec: E, cipher: ProxyCipher) -> Self {
        Self { exec, cipher }
    }

    /// Returns a shared reference to the underlying [`SqlExecutor`].
    pub fn executor(&self) -> &E {
        &self.exec
    }

    /// Inserts or updates a Telegram user while preserving existing `dm_enabled` and
    /// `privacy_accepted_at` values when those optional arguments are `None`.
    pub async fn upsert_user(
        &self,
        telegram_user_id: &str,
        display_name: &str,
        username: Option<&str>,
        dm_enabled: Option<bool>,
        privacy_accepted_at: Option<&str>,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        let initial_dm = dm_enabled.map_or(0, bool_to_i64);
        let patch_dm = match dm_enabled {
            Some(flag) => SqlValue::Int(bool_to_i64(flag)),
            None => SqlValue::Null,
        };

        let insert = SqlStatement::new(
                "INSERT INTO users (
                    telegram_user_id, display_name, username, dm_enabled, privacy_accepted_at, created_at, updated_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(telegram_user_id) DO UPDATE SET
                    display_name = excluded.display_name,
                    username = excluded.username,
                    dm_enabled = COALESCE(?, users.dm_enabled),
                    privacy_accepted_at = COALESCE(excluded.privacy_accepted_at, users.privacy_accepted_at),
                    updated_at = excluded.updated_at
                 WHERE display_name != excluded.display_name
                    OR username IS NOT excluded.username
                    OR dm_enabled != COALESCE(?8, users.dm_enabled)
                    OR excluded.privacy_accepted_at IS NOT NULL",
                vec![
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(display_name.to_owned()),
                    opt_str_value(username),
                    SqlValue::Int(initial_dm),
                    opt_str_value(privacy_accepted_at),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                    patch_dm,
                ],
            );
        if username.is_some() {
            // A username someone else gave up now points here, so the old row must stop matching it.
            let release_username = SqlStatement::new(
                "UPDATE users SET username = NULL
                 WHERE LOWER(username) = LOWER(?) AND telegram_user_id != ?",
                vec![
                    opt_str_value(username),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            );
            self.exec.batch(&[insert, release_username]).await?;
        } else {
            self.exec.execute(&insert.sql, &insert.params).await?;
        }

        Ok(())
    }

    /// Updates a user's DM reachability flag.
    pub async fn set_user_dm_enabled(
        &self,
        telegram_user_id: &str,
        dm_enabled: bool,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "UPDATE users SET dm_enabled = ?, updated_at = ? WHERE telegram_user_id = ?",
                &[
                    SqlValue::Int(bool_to_i64(dm_enabled)),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Fetches a user record by Telegram user ID.
    pub async fn get_user(
        &self,
        telegram_user_id: &str,
    ) -> Result<Option<UserRecord>, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT telegram_user_id, display_name, username, dm_enabled, privacy_accepted_at
                 FROM users
                 WHERE telegram_user_id = ?",
                &[SqlValue::Text(telegram_user_id.to_owned())],
            )
            .await?;

        row.as_ref().map(parse_user_row).transpose()
    }

    /// Fetches multiple users in a single `json_each(?)` query keyed by Telegram user ID.
    pub async fn get_users_by_ids(
        &self,
        user_ids: &[&str],
    ) -> Result<BTreeMap<String, UserRecord>, StorageError> {
        if user_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        if let [single] = user_ids {
            let mut users = BTreeMap::new();
            if let Some(user) = self.get_user(single).await? {
                users.insert(user.telegram_user_id.clone(), user);
            }
            return Ok(users);
        }

        let unique_ids: BTreeSet<&str> = user_ids.iter().copied().collect();

        let ids_json = serde_json::to_string(&unique_ids).map_err(|err| {
            StorageError::InvalidData(format!("failed to serialize user_ids: {err}"))
        })?;

        let rows = self
            .exec
            .query_all(
                "SELECT telegram_user_id, display_name, username, dm_enabled, privacy_accepted_at
                 FROM users
                 WHERE telegram_user_id IN (SELECT value FROM json_each(?))",
                &[SqlValue::Text(ids_json)],
            )
            .await?;

        let mut users = BTreeMap::new();
        for row in &rows {
            let user = parse_user_row(row)?;
            users.insert(user.telegram_user_id.clone(), user);
        }

        Ok(users)
    }

    /// Fetches a user record by Telegram username (case-insensitive, optional leading `@`).
    pub async fn get_user_by_username(
        &self,
        username: &str,
    ) -> Result<Option<UserRecord>, StorageError> {
        let normalized = username.trim().trim_start_matches('@').trim();
        if normalized.is_empty() {
            return Ok(None);
        }

        let row = self
            .exec
            .query_one(
                "SELECT telegram_user_id, display_name, username, dm_enabled, privacy_accepted_at
                 FROM users
                 WHERE username IS NOT NULL AND LOWER(username) = LOWER(?)
                 ORDER BY updated_at DESC, telegram_user_id ASC
                 LIMIT 1",
                &[SqlValue::Text(normalized.to_owned())],
            )
            .await?;

        row.as_ref().map(parse_user_row).transpose()
    }

    /// Checks that the encryption key is the one the stored PayNow details were saved with.
    ///
    /// A wrong key would otherwise only show once someone asks for a QR, after new details may
    /// already have been saved with it. Passes when nothing is stored yet.
    pub async fn check_encryption_key(&self) -> Result<(), StorageError> {
        let mut rows = self
            .exec
            .query_all(
                "SELECT chat_id, paynow_proxy_enc FROM plans
                 WHERE paynow_proxy_enc != ''
                 ORDER BY created_at ASC, id ASC LIMIT 50",
                &[],
            )
            .await?;
        if rows.len() == 50 {
            let newest = self
                .exec
                .query_all(
                    "SELECT chat_id, paynow_proxy_enc FROM plans
                     WHERE paynow_proxy_enc != ''
                     ORDER BY created_at DESC, id DESC LIMIT 50",
                    &[],
                )
                .await?;
            rows.extend(newest);
        }
        for row in &rows {
            self.cipher
                .verify_ciphertext(row.get_str(1)?, row.get_str(0)?)?;
        }
        Ok(())
    }

    /// Saves or replaces a short-lived interactive setup session.
    pub async fn save_setup_session(
        &self,
        key: &str,
        flow: &str,
        state_json: &str,
        expires_at: &str,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "INSERT INTO setup_sessions (key, flow, state_json, expires_at)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT(key) DO UPDATE SET
                     flow = excluded.flow,
                     state_json = excluded.state_json,
                     expires_at = excluded.expires_at",
                &[
                    SqlValue::Text(key.to_owned()),
                    SqlValue::Text(flow.to_owned()),
                    SqlValue::Text(state_json.to_owned()),
                    SqlValue::Text(expires_at.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Fetches a setup session if it exists and has not expired (`expires_at > now_iso`).
    pub async fn get_setup_session(
        &self,
        key: &str,
        now_iso: &str,
    ) -> Result<Option<SetupSessionRecord>, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT key, flow, state_json, expires_at
                 FROM setup_sessions
                 WHERE key = ? AND expires_at > ?",
                &[
                    SqlValue::Text(key.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                ],
            )
            .await?;

        row.as_ref().map(parse_setup_session_row).transpose()
    }

    /// Deletes a setup session by key.
    ///
    /// Returns whether there was one, so that only one of two answers to a question counts.
    pub async fn delete_setup_session(&self, key: &str) -> Result<bool, StorageError> {
        let deleted = self
            .exec
            .execute(
                "DELETE FROM setup_sessions WHERE key = ?",
                &[SqlValue::Text(key.to_owned())],
            )
            .await?;
        Ok(deleted > 0)
    }

    /// Claims `key` until `expires_at`, returning `true` only for the first caller.
    ///
    /// A key whose previous claim has expired at `now_iso` can be claimed again, so the same table
    /// backs both "handle this update once" and "at most once per cooldown" rules.
    pub async fn claim_idempotency_key(
        &self,
        key: &str,
        expires_at: &str,
        now_iso: &str,
    ) -> Result<bool, StorageError> {
        let changed = self
            .exec
            .execute(
                "INSERT INTO idempotency_keys (key, expires_at) VALUES (?, ?)
                 ON CONFLICT(key) DO UPDATE SET expires_at = excluded.expires_at
                 WHERE idempotency_keys.expires_at <= ?",
                &[
                    SqlValue::Text(key.to_owned()),
                    SqlValue::Text(expires_at.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                ],
            )
            .await?;
        Ok(changed == 1)
    }

    /// Releases a claimed key early, e.g. when the guarded action turned out to do nothing.
    pub async fn release_idempotency_key(&self, key: &str) -> Result<(), StorageError> {
        self.exec
            .execute(
                "DELETE FROM idempotency_keys WHERE key = ?",
                &[SqlValue::Text(key.to_owned())],
            )
            .await?;
        Ok(())
    }

    /// Deletes what is no longer needed: expired setup sessions and idempotency keys, the text of
    /// reminders that were cut off while sending, and, from before `old_iso`, finished outbox rows,
    /// the reminder log of bills that a newer one has replaced, and the PayNow details of plans
    /// that were archived with nothing left to pay.
    pub async fn purge_expired(&self, now_iso: &str, old_iso: &str) -> Result<(), StorageError> {
        let now = || vec![SqlValue::Text(now_iso.to_owned())];
        let old = || vec![SqlValue::Text(old_iso.to_owned())];
        self.exec
            .batch(&[
                SqlStatement::new(
                    "UPDATE outbox_messages SET payload_json = ''
                     WHERE status = 'failed' AND next_attempt_at <= ? AND payload_json != ''",
                    now(),
                ),
                SqlStatement::new(
                    "DELETE FROM outbox_messages WHERE status IN ('sent', 'failed') AND created_at <= ?",
                    old(),
                ),
                SqlStatement::new(
                    "DELETE FROM reminder_logs WHERE sent_at <= ? AND cycle_id NOT IN (
                         SELECT id FROM billing_cycles latest
                         WHERE cycle_index = (
                             SELECT MAX(cycle_index) FROM billing_cycles
                             WHERE plan_id = latest.plan_id
                         )
                     )",
                    old(),
                ),
                SqlStatement::new("DELETE FROM setup_sessions WHERE expires_at <= ?", now()),
                SqlStatement::new("DELETE FROM idempotency_keys WHERE expires_at <= ?", now()),
                SqlStatement::new(
                    "DELETE FROM group_presence WHERE checked_at <= ? AND user_id != 'bot'",
                    old(),
                ),
                SqlStatement::new(
                    format!(
                        "UPDATE plans SET paynow_proxy_enc = '', paynow_proxy_mask = 'REDACTED'
                         WHERE status = 'archived' AND updated_at <= ? AND paynow_proxy_enc != ''
                           AND NOT EXISTS ({OWING_MEMBERS})"
                    ),
                    old(),
                ),
            ])
            .await?;
        Ok(())
    }
}
