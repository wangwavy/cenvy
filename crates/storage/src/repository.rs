use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use ledger_core::{
    Cadence, CivilDate, ClaimStatus, LedgerEntry, LedgerEntryKind, MemberStatus, PaymentClaim,
    Plan, PlanMember, PlanStatus, RoundingMode,
};
use paynow_qr::{PayNowProxy, ProxyKind};

use crate::crypto::ProxyCipher;
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlRow, SqlStatement, SqlValue};

const INSERT_LEDGER_ENTRY_SQL: &str = "INSERT INTO ledger_entries (
    id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)";

const SELECT_PLAN_COLUMNS: &str =
    "SELECT id, chat_id, name, host_user_id, paynow_proxy_type, paynow_proxy_mask,
    total_cents, cadence, anchor_day, rounding_mode, host_participates,
    reminder_days_json, next_bill_date, cycle_count, status,
    chat_title, split_seats
FROM plans";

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
    pub status: Option<PlanStatus>,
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
    pub next_attempt_at: String,
    pub last_error: Option<String>,
}

/// Outcome for a single outbox message applied via [`CenvyRepository::apply_outbox_outcomes`].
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
        mark_failed: bool,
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

        self.exec
            .execute(
                "INSERT INTO users (
                    telegram_user_id, display_name, username, dm_enabled, privacy_accepted_at, created_at, updated_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(telegram_user_id) DO UPDATE SET
                    display_name = excluded.display_name,
                    username = excluded.username,
                    dm_enabled = COALESCE(?, users.dm_enabled),
                    privacy_accepted_at = COALESCE(excluded.privacy_accepted_at, users.privacy_accepted_at),
                    updated_at = excluded.updated_at",
                &[
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(display_name.to_owned()),
                    opt_str_value(username),
                    SqlValue::Int(initial_dm),
                    opt_str_value(privacy_accepted_at),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                    patch_dm,
                ],
            )
            .await?;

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

        let unique_ids: Vec<&str> = user_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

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

    /// Creates a new active plan with its PayNow proxy encrypted under `chat:{chat_id}` AAD.
    pub async fn create_plan(&self, input: &CreatePlanInput) -> Result<PlanRecord, StorageError> {
        if input.name.trim().is_empty() {
            return Err(StorageError::InvalidData(
                "plan name must not be blank".into(),
            ));
        }
        if input.chat_id.trim().is_empty() {
            return Err(StorageError::InvalidData(
                "plan chat_id must not be blank".into(),
            ));
        }
        if input.host_user_id.trim().is_empty() {
            return Err(StorageError::InvalidData(
                "plan host_user_id must not be blank".into(),
            ));
        }
        if input.total_cents == 0 {
            return Err(StorageError::InvalidData(
                "plan total_cents must be greater than zero".into(),
            ));
        }
        if !(1..=31).contains(&input.anchor_day) {
            return Err(StorageError::InvalidData(
                "plan anchor_day must be in 1..=31".into(),
            ));
        }
        if let Some(seats) = input.split_seats
            && seats == 0
        {
            return Err(StorageError::InvalidData(
                "plan split_seats must be at least 1".into(),
            ));
        }

        let chat_title = input.chat_title.as_deref().and_then(normalize_non_empty);
        let proxy_type = input.proxy.kind();
        let proxy_enc = self.cipher.encrypt(input.proxy.value(), &input.chat_id)?;
        let proxy_mask = input.proxy.mask();
        let total_cents_i64 = u64_to_i64(input.total_cents, "total_cents")?;
        let reminder_days_json = serde_json::to_string(&input.reminder_days).map_err(|err| {
            StorageError::InvalidData(format!("failed to serialize reminder_days: {err}"))
        })?;

        self.exec
            .execute(
                "INSERT INTO plans (
                    id, chat_id, chat_title, name, host_user_id,
                    paynow_proxy_type, paynow_proxy_enc, paynow_proxy_mask,
                    total_cents, cadence, anchor_day, rounding_mode, host_participates,
                    split_seats, reminder_days_json, next_bill_date, cycle_count, status,
                    created_at, updated_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 'active', ?, ?)",
                &[
                    SqlValue::Text(input.id.clone()),
                    SqlValue::Text(input.chat_id.clone()),
                    opt_str_value(chat_title.as_deref()),
                    SqlValue::Text(input.name.clone()),
                    SqlValue::Text(input.host_user_id.clone()),
                    SqlValue::Text(proxy_kind_to_str(proxy_type).to_owned()),
                    SqlValue::Text(proxy_enc),
                    SqlValue::Text(proxy_mask.clone()),
                    SqlValue::Int(total_cents_i64),
                    SqlValue::Text(cadence_to_str(input.cadence).to_owned()),
                    SqlValue::Int(i64::from(input.anchor_day)),
                    SqlValue::Text(rounding_mode_to_str(input.rounding_mode).to_owned()),
                    SqlValue::Int(bool_to_i64(input.host_participates)),
                    input
                        .split_seats
                        .map_or(SqlValue::Null, |s| SqlValue::Int(i64::from(s))),
                    SqlValue::Text(reminder_days_json),
                    SqlValue::Text(input.next_bill_date.to_string()),
                    SqlValue::Text(input.now_iso.clone()),
                    SqlValue::Text(input.now_iso.clone()),
                ],
            )
            .await?;

        Ok(PlanRecord {
            plan: Plan {
                id: input.id.clone(),
                chat_id: input.chat_id.clone(),
                name: input.name.clone(),
                host_user_id: input.host_user_id.clone(),
                total_cents: input.total_cents,
                cadence: input.cadence,
                anchor_day: input.anchor_day,
                rounding_mode: input.rounding_mode,
                host_participates: input.host_participates,
                split_seats: input.split_seats,
                reminder_days: input.reminder_days.clone(),
                next_bill_date: input.next_bill_date,
                cycle_count: 0,
                status: PlanStatus::Active,
            },
            chat_title,
            paynow_proxy_type: proxy_type,
            paynow_proxy_mask: proxy_mask,
        })
    }

    /// Fetches a plan by ID without decrypting its stored PayNow proxy.
    pub async fn get_plan(&self, plan_id: &str) -> Result<Option<PlanRecord>, StorageError> {
        let sql = format!("{SELECT_PLAN_COLUMNS} WHERE id = ?");
        let row = self
            .exec
            .query_one(&sql, &[SqlValue::Text(plan_id.to_owned())])
            .await?;

        row.as_ref().map(parse_plan_row).transpose()
    }

    /// Decrypts and validates a plan's PayNow proxy bound to the plan's `chat_id`.
    pub async fn get_decrypted_plan_proxy(
        &self,
        plan_id: &str,
    ) -> Result<Option<PayNowProxy>, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT chat_id, paynow_proxy_type, paynow_proxy_enc FROM plans WHERE id = ?",
                &[SqlValue::Text(plan_id.to_owned())],
            )
            .await?;

        let Some(row) = row else {
            return Ok(None);
        };

        let chat_id = row.get_str(0)?;
        let expected_kind = parse_proxy_kind(row.get_str(1)?)?;
        let encrypted = row.get_str(2)?;

        let plaintext = self.cipher.decrypt(encrypted, chat_id)?;
        let proxy = PayNowProxy::parse(&plaintext).map_err(|_| {
            StorageError::InvalidData("decrypted PayNow proxy failed validation".into())
        })?;
        if proxy.kind() != expected_kind {
            return Err(StorageError::InvalidData(
                "decrypted PayNow proxy kind does not match stored type".into(),
            ));
        }

        Ok(Some(proxy))
    }

    /// Lists plans belonging to a chat, optionally including archived plans.
    pub async fn list_plans_by_chat(
        &self,
        chat_id: &str,
        include_archived: bool,
    ) -> Result<Vec<PlanRecord>, StorageError> {
        let sql = if include_archived {
            format!("{SELECT_PLAN_COLUMNS} WHERE chat_id = ? ORDER BY created_at ASC, id ASC")
        } else {
            format!(
                "{SELECT_PLAN_COLUMNS} WHERE chat_id = ? AND status != 'archived' ORDER BY created_at ASC, id ASC"
            )
        };

        let rows = self
            .exec
            .query_all(&sql, &[SqlValue::Text(chat_id.to_owned())])
            .await?;
        rows.iter().map(parse_plan_row).collect()
    }

    /// Lists all non-archived plans where `user_id` is the host or a non-removed member.
    pub async fn list_plans_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<PlanRecord>, StorageError> {
        let sql = format!(
            "{SELECT_PLAN_COLUMNS} \
             WHERE status != 'archived' \
               AND (host_user_id = ? \
                    OR EXISTS (SELECT 1 FROM plan_members \
                               WHERE plan_members.plan_id = plans.id \
                                 AND plan_members.user_id = ? \
                                 AND plan_members.status != 'removed')) \
             ORDER BY created_at ASC, id ASC"
        );
        let rows = self
            .exec
            .query_all(
                &sql,
                &[
                    SqlValue::Text(user_id.to_owned()),
                    SqlValue::Text(user_id.to_owned()),
                ],
            )
            .await?;
        rows.iter().map(parse_plan_row).collect()
    }

    /// Lists all active plans across all chats ordered by next bill date.
    pub async fn list_active_plans_all(&self) -> Result<Vec<PlanRecord>, StorageError> {
        let sql = format!(
            "{SELECT_PLAN_COLUMNS} WHERE status = 'active' ORDER BY next_bill_date ASC, id ASC"
        );
        let rows = self.exec.query_all(&sql, &[]).await?;
        rows.iter().map(parse_plan_row).collect()
    }

    /// Lists all non-archived (`'active'` and `'paused'`) plans across all chats ordered by next bill date.
    pub async fn list_non_archived_plans_all(&self) -> Result<Vec<PlanRecord>, StorageError> {
        let sql = format!(
            "{SELECT_PLAN_COLUMNS} WHERE status != 'archived' ORDER BY next_bill_date ASC, id ASC"
        );
        let rows = self.exec.query_all(&sql, &[]).await?;
        rows.iter().map(parse_plan_row).collect()
    }

    /// Lists active plans whose `next_bill_date` is on or before `today_sgt`.
    pub async fn list_due_active_plans(
        &self,
        today_sgt: CivilDate,
    ) -> Result<Vec<PlanRecord>, StorageError> {
        let sql = format!(
            "{SELECT_PLAN_COLUMNS} WHERE status = 'active' AND next_bill_date <= ? ORDER BY next_bill_date ASC, id ASC"
        );
        let rows = self
            .exec
            .query_all(&sql, &[SqlValue::Text(today_sgt.to_string())])
            .await?;
        rows.iter().map(parse_plan_row).collect()
    }

    /// Lists non-archived plans eligible for reminder evaluation paired with their latest billing cycle.
    ///
    /// Excludes archived plans, plans without cycles, plans with empty `reminder_days`, cycles with
    /// `due_date > today_sgt`, and plans where no member currently has a positive net ledger balance.
    pub async fn list_reminder_candidate_plans_and_cycles(
        &self,
        today_sgt: CivilDate,
    ) -> Result<Vec<(PlanRecord, BillingCycleRecord)>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT p.id, p.chat_id, p.name, p.host_user_id, p.paynow_proxy_type, p.paynow_proxy_mask,
                        p.total_cents, p.cadence, p.anchor_day, p.rounding_mode, p.host_participates,
                        p.reminder_days_json, p.next_bill_date, p.cycle_count, p.status,
                        p.chat_title, p.split_seats,
                        bc.id, bc.plan_id, bc.cycle_key, bc.due_date, bc.total_cents, bc.cycle_index, bc.summary_message_id
                 FROM plans p
                 INNER JOIN billing_cycles bc
                   ON bc.plan_id = p.id
                  AND bc.id = (
                      SELECT bc2.id
                      FROM billing_cycles bc2
                      WHERE bc2.plan_id = p.id
                      ORDER BY bc2.cycle_index DESC, bc2.created_at DESC, bc2.id DESC
                      LIMIT 1
                  )
                 WHERE p.status != 'archived'
                   AND p.reminder_days_json != '[]'
                   AND bc.due_date <= ?
                   AND EXISTS (
                       SELECT 1
                       FROM ledger_entries le
                       WHERE le.plan_id = p.id
                       GROUP BY le.member_user_id
                       HAVING SUM(
                           CASE
                               WHEN le.kind IN ('payment_confirmed', 'credit_prepay') THEN -le.amount_cents
                               ELSE le.amount_cents
                           END
                       ) > 0
                   )
                 ORDER BY p.created_at ASC, p.id ASC",
                &[SqlValue::Text(today_sgt.format())],
            )
            .await?;

        rows.iter()
            .map(|row| Ok((parse_plan_row(row)?, parse_billing_cycle_row_at(row, 17)?)))
            .collect()
    }

    /// Applies partial updates to an existing plan, re-encrypting the proxy when changed.
    pub async fn update_plan(
        &self,
        plan_id: &str,
        patch: &PlanPatch,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        if let Some(name) = &patch.name
            && name.trim().is_empty()
        {
            return Err(StorageError::InvalidData(
                "plan name must not be blank".into(),
            ));
        }
        if let Some(total) = patch.total_cents
            && total == 0
        {
            return Err(StorageError::InvalidData(
                "plan total_cents must be greater than zero".into(),
            ));
        }
        if let Some(day) = patch.anchor_day
            && !(1..=31).contains(&day)
        {
            return Err(StorageError::InvalidData(
                "plan anchor_day must be in 1..=31".into(),
            ));
        }
        if let Some(Some(seats)) = patch.split_seats
            && seats == 0
        {
            return Err(StorageError::InvalidData(
                "plan split_seats must be at least 1".into(),
            ));
        }

        let (proxy_type_val, proxy_enc_val, proxy_mask_val) = match &patch.proxy {
            Some(proxy) => {
                let chat_row = self
                    .exec
                    .query_one(
                        "SELECT chat_id FROM plans WHERE id = ?",
                        &[SqlValue::Text(plan_id.to_owned())],
                    )
                    .await?
                    .ok_or(StorageError::NotFound)?;
                let chat_id = chat_row.get_str(0)?;
                let enc = self.cipher.encrypt(proxy.value(), chat_id)?;
                (
                    SqlValue::Text(proxy_kind_to_str(proxy.kind()).to_owned()),
                    SqlValue::Text(enc),
                    SqlValue::Text(proxy.mask()),
                )
            }
            None => (SqlValue::Null, SqlValue::Null, SqlValue::Null),
        };

        let total_cents_val = match patch.total_cents {
            Some(v) => SqlValue::Int(u64_to_i64(v, "total_cents")?),
            None => SqlValue::Null,
        };
        let chat_title_norm = patch.chat_title.as_deref().and_then(normalize_non_empty);
        let (set_split_seats, split_seats_val) = match patch.split_seats {
            None => (0_i64, SqlValue::Null),
            Some(None) => (1_i64, SqlValue::Null),
            Some(Some(seats)) => (1_i64, SqlValue::Int(i64::from(seats))),
        };
        let reminder_days_json_val = match &patch.reminder_days {
            Some(days) => SqlValue::Text(serde_json::to_string(days).map_err(|err| {
                StorageError::InvalidData(format!("failed to serialize reminder_days: {err}"))
            })?),
            None => SqlValue::Null,
        };

        let affected = self
            .exec
            .execute(
                "UPDATE plans SET
                    chat_title = COALESCE(?, chat_title),
                    name = COALESCE(?, name),
                    paynow_proxy_type = COALESCE(?, paynow_proxy_type),
                    paynow_proxy_enc = COALESCE(?, paynow_proxy_enc),
                    paynow_proxy_mask = COALESCE(?, paynow_proxy_mask),
                    total_cents = COALESCE(?, total_cents),
                    cadence = COALESCE(?, cadence),
                    anchor_day = COALESCE(?, anchor_day),
                    rounding_mode = COALESCE(?, rounding_mode),
                    host_participates = COALESCE(?, host_participates),
                    split_seats = CASE WHEN ? = 1 THEN ? ELSE split_seats END,
                    reminder_days_json = COALESCE(?, reminder_days_json),
                    next_bill_date = COALESCE(?, next_bill_date),
                    status = COALESCE(?, status),
                    updated_at = ?
                 WHERE id = ?",
                &[
                    opt_str_value(chat_title_norm.as_deref()),
                    opt_str_value(patch.name.as_deref()),
                    proxy_type_val,
                    proxy_enc_val,
                    proxy_mask_val,
                    total_cents_val,
                    opt_str_value(patch.cadence.map(cadence_to_str)),
                    patch
                        .anchor_day
                        .map_or(SqlValue::Null, |d| SqlValue::Int(i64::from(d))),
                    opt_str_value(patch.rounding_mode.map(rounding_mode_to_str)),
                    patch
                        .host_participates
                        .map_or(SqlValue::Null, |b| SqlValue::Int(bool_to_i64(b))),
                    SqlValue::Int(set_split_seats),
                    split_seats_val,
                    reminder_days_json_val,
                    patch
                        .next_bill_date
                        .map_or(SqlValue::Null, |d| SqlValue::Text(d.to_string())),
                    opt_str_value(patch.status.map(plan_status_to_str)),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(plan_id.to_owned()),
                ],
            )
            .await?;

        if affected == 0 {
            return Err(StorageError::NotFound);
        }

        Ok(())
    }

    /// Backfills or refreshes `chat_title` for all plans in `chat_id` where `chat_title` is `NULL`
    /// or differs from the trimmed `chat_title`.
    pub async fn backfill_chat_title(
        &self,
        chat_id: &str,
        chat_title: &str,
        now_iso: &str,
    ) -> Result<u64, StorageError> {
        let Some(trimmed) = normalize_non_empty(chat_title) else {
            return Ok(0);
        };

        let affected = self
            .exec
            .execute(
                "UPDATE plans
                 SET chat_title = ?, updated_at = ?
                 WHERE chat_id = ?
                   AND (chat_title IS NULL OR chat_title != ?)",
                &[
                    SqlValue::Text(trimmed.clone()),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(chat_id.to_owned()),
                    SqlValue::Text(trimmed),
                ],
            )
            .await?;

        Ok(affected)
    }

    /// Enrolls a member in a plan or updates their participation status while preserving snooze state.
    pub async fn upsert_plan_member(
        &self,
        plan_id: &str,
        user_id: &str,
        status: MemberStatus,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "INSERT INTO plan_members (plan_id, user_id, status, snoozed_until, joined_at, updated_at)
                 VALUES (?, ?, ?, NULL, ?, ?)
                 ON CONFLICT(plan_id, user_id) DO UPDATE SET
                     status = excluded.status,
                     updated_at = excluded.updated_at",
                &[
                    SqlValue::Text(plan_id.to_owned()),
                    SqlValue::Text(user_id.to_owned()),
                    SqlValue::Text(member_status_to_str(status).to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Sets the SGT date until which reminders are snoozed for a plan member.
    pub async fn set_member_snooze(
        &self,
        plan_id: &str,
        user_id: &str,
        snoozed_until_sgt: CivilDate,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "UPDATE plan_members
                 SET snoozed_until = ?, updated_at = ?
                 WHERE plan_id = ? AND user_id = ?",
                &[
                    SqlValue::Text(snoozed_until_sgt.to_string()),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(plan_id.to_owned()),
                    SqlValue::Text(user_id.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Sets the SGT date until which reminders are snoozed for an active plan member.
    ///
    /// Returns `Ok(true)` if an `'active'` membership row was updated, or `Ok(false)` otherwise.
    pub async fn set_member_snooze_if_active(
        &self,
        plan_id: &str,
        user_id: &str,
        snoozed_until_sgt: CivilDate,
        now_iso: &str,
    ) -> Result<bool, StorageError> {
        let affected = self
            .exec
            .execute(
                "UPDATE plan_members
                 SET snoozed_until = ?, updated_at = ?
                 WHERE plan_id = ? AND user_id = ? AND status = 'active'",
                &[
                    SqlValue::Text(snoozed_until_sgt.to_string()),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(plan_id.to_owned()),
                    SqlValue::Text(user_id.to_owned()),
                ],
            )
            .await?;
        Ok(affected > 0)
    }

    /// Lists all members of a plan ordered deterministically by join time then user ID.
    pub async fn list_plan_members(&self, plan_id: &str) -> Result<Vec<PlanMember>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT plan_id, user_id, status, snoozed_until
                 FROM plan_members
                 WHERE plan_id = ?
                 ORDER BY joined_at ASC, user_id ASC",
                &[SqlValue::Text(plan_id.to_owned())],
            )
            .await?;
        rows.iter().map(parse_plan_member_row).collect()
    }

    /// Sets or clears a host-assigned display nickname for a non-removed plan member.
    ///
    /// Trims non-empty nicknames and maps blank/whitespace-only inputs to `NULL`.
    /// Returns `Ok(true)` if a non-removed membership row was updated, or `Ok(false)` otherwise.
    pub async fn set_member_nickname(
        &self,
        plan_id: &str,
        user_id: &str,
        nickname: Option<&str>,
        now_iso: &str,
    ) -> Result<bool, StorageError> {
        let normalized = nickname.and_then(normalize_non_empty);
        let affected = self
            .exec
            .execute(
                "UPDATE plan_members
                 SET nickname = ?, updated_at = ?
                 WHERE plan_id = ? AND user_id = ? AND status != 'removed'",
                &[
                    opt_str_value(normalized.as_deref()),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(plan_id.to_owned()),
                    SqlValue::Text(user_id.to_owned()),
                ],
            )
            .await?;
        Ok(affected > 0)
    }

    /// Lists host-assigned nicknames for all non-removed members of a plan.
    pub async fn list_plan_member_nicknames(
        &self,
        plan_id: &str,
    ) -> Result<BTreeMap<String, String>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT user_id, nickname
                 FROM plan_members
                 WHERE plan_id = ? AND nickname IS NOT NULL AND status != 'removed'",
                &[SqlValue::Text(plan_id.to_owned())],
            )
            .await?;
        let mut nicknames = BTreeMap::new();
        for row in &rows {
            let user_id = row.get_str(0)?.to_owned();
            if let Some(nick) = normalize_non_empty(row.get_str(1)?) {
                nicknames.insert(user_id, nick);
            }
        }
        Ok(nicknames)
    }

    /// Atomically inserts a billing cycle, its member debit ledger entries, and advances the plan schedule.
    ///
    /// Returns `Ok(true)` if the cycle was newly created, or `Ok(false)` if a cycle with the same
    /// `(plan_id, cycle_key)` (or `cycle_id`) already existed.
    pub async fn record_cycle_with_debits(
        &self,
        input: &RecordCycleInput,
    ) -> Result<bool, StorageError> {
        let total_cents_i64 = u64_to_i64(input.total_cents, "total_cents")?;
        let cycle_index_i64 = u64_to_i64(input.cycle_index, "cycle_index")?;

        let mut statements = Vec::with_capacity(input.debits.len() + 2);
        statements.push(SqlStatement::new(
            "INSERT INTO billing_cycles (
                id, plan_id, cycle_key, due_date, total_cents, cycle_index, summary_message_id, created_at
            )
            SELECT ?, ?, ?, ?, ?, ?, NULL, ?
            WHERE EXISTS (SELECT 1 FROM plans WHERE id = ?)",
            vec![
                SqlValue::Text(input.cycle_id.clone()),
                SqlValue::Text(input.plan_id.clone()),
                SqlValue::Text(input.cycle_key.clone()),
                SqlValue::Text(input.due_date.to_string()),
                SqlValue::Int(total_cents_i64),
                SqlValue::Int(cycle_index_i64),
                SqlValue::Text(input.now_iso.clone()),
                SqlValue::Text(input.plan_id.clone()),
            ],
        ));

        for entry in &input.debits {
            let mut params = ledger_entry_insert_params(entry);
            params.push(SqlValue::Text(input.plan_id.clone()));
            statements.push(SqlStatement::new(
                "INSERT INTO ledger_entries (
                    id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
                )
                SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?
                WHERE EXISTS (SELECT 1 FROM plans WHERE id = ?)",
                params,
            ));
        }

        statements.push(SqlStatement::new(
            "UPDATE plans SET next_bill_date = ?, cycle_count = cycle_count + 1, updated_at = ? WHERE id = ?",
            vec![
                SqlValue::Text(input.next_bill_date.to_string()),
                SqlValue::Text(input.now_iso.clone()),
                SqlValue::Text(input.plan_id.clone()),
            ],
        ));

        match self.exec.batch(&statements).await {
            Ok(counts) => {
                if counts.last().copied().unwrap_or(0) == 0 {
                    return Err(StorageError::InvalidData("plan not found".into()));
                }
                Ok(true)
            }
            Err(StorageError::UniqueViolation) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Fetches the most recent billing cycle for a plan.
    pub async fn get_latest_cycle(
        &self,
        plan_id: &str,
    ) -> Result<Option<BillingCycleRecord>, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT id, plan_id, cycle_key, due_date, total_cents, cycle_index, summary_message_id
                 FROM billing_cycles
                 WHERE plan_id = ?
                 ORDER BY cycle_index DESC, created_at DESC, id DESC
                 LIMIT 1",
                &[SqlValue::Text(plan_id.to_owned())],
            )
            .await?;

        row.as_ref().map(parse_billing_cycle_row).transpose()
    }

    /// Records the Telegram group summary message ID associated with a billing cycle.
    pub async fn set_cycle_summary_message_id(
        &self,
        cycle_id: &str,
        message_id: i64,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "UPDATE billing_cycles SET summary_message_id = ? WHERE id = ?",
                &[
                    SqlValue::Int(message_id),
                    SqlValue::Text(cycle_id.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Appends a single immutable ledger entry.
    pub async fn append_ledger_entry(&self, entry: &LedgerEntry) -> Result<(), StorageError> {
        let params = ledger_entry_insert_params(entry);
        self.exec.execute(INSERT_LEDGER_ENTRY_SQL, &params).await?;
        Ok(())
    }

    /// Atomically records a `payment_confirmed` ledger entry iff the member still owes at least
    /// `entry.amount_cents`, and cancels any pending payment claims for that member on the plan
    /// in the same transaction.
    ///
    /// Returns `Ok(true)` if the payment entry was inserted, or `Ok(false)` if the member's net
    /// balance had already dropped below `entry.amount_cents` (e.g., double-tap or concurrent confirm).
    pub async fn mark_member_paid_atomic(
        &self,
        entry: &LedgerEntry,
        resolved_by_user_id: &str,
        now_iso: &str,
    ) -> Result<bool, StorageError> {
        if entry.kind != LedgerEntryKind::PaymentConfirmed {
            return Err(StorageError::InvalidData(
                "mark_member_paid_atomic requires PaymentConfirmed entry kind".into(),
            ));
        }
        if entry.amount_cents <= 0 {
            return Err(StorageError::InvalidData(
                "mark_member_paid_atomic requires positive amount_cents".into(),
            ));
        }

        let insert_stmt = SqlStatement::new(
            "INSERT INTO ledger_entries (
                id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
            )
            SELECT ?, ?, ?, ?, 'payment_confirmed', ?, ?, ?, ?
            WHERE (
                SELECT COALESCE(SUM(
                    CASE
                        WHEN kind IN ('payment_confirmed', 'credit_prepay') THEN -amount_cents
                        ELSE amount_cents
                    END
                ), 0)
                FROM ledger_entries
                WHERE plan_id = ? AND member_user_id = ?
            ) >= ?",
            vec![
                SqlValue::Text(entry.id.clone()),
                SqlValue::Text(entry.plan_id.clone()),
                opt_str_value(entry.cycle_id.as_deref()),
                SqlValue::Text(entry.member_user_id.clone()),
                SqlValue::Int(entry.amount_cents),
                opt_str_value(entry.note.as_deref()),
                SqlValue::Text(entry.actor_user_id.clone()),
                SqlValue::Text(entry.created_at.clone()),
                SqlValue::Text(entry.plan_id.clone()),
                SqlValue::Text(entry.member_user_id.clone()),
                SqlValue::Int(entry.amount_cents),
            ],
        );

        let cancel_stmt = SqlStatement::new(
            "UPDATE payment_claims
             SET status = 'cancelled', reviewed_at = ?, reviewed_by = ?
             WHERE plan_id = ? AND member_user_id = ? AND status = 'pending'
               AND EXISTS (SELECT 1 FROM ledger_entries WHERE id = ?)",
            vec![
                SqlValue::Text(now_iso.to_owned()),
                SqlValue::Text(resolved_by_user_id.to_owned()),
                SqlValue::Text(entry.plan_id.clone()),
                SqlValue::Text(entry.member_user_id.clone()),
                SqlValue::Text(entry.id.clone()),
            ],
        );

        let counts = self.exec.batch(&[insert_stmt, cancel_stmt]).await?;
        Ok(counts.first().copied().unwrap_or(0) == 1)
    }

    /// Lists all ledger entries for a plan in chronological insertion order.
    pub async fn list_ledger_entries(
        &self,
        plan_id: &str,
    ) -> Result<Vec<LedgerEntry>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
                 FROM ledger_entries
                 WHERE plan_id = ?
                 ORDER BY created_at ASC, rowid ASC",
                &[SqlValue::Text(plan_id.to_owned())],
            )
            .await?;
        rows.iter().map(parse_ledger_entry_row).collect()
    }

    /// Lists up to `limit` most recent ledger entries for a plan in reverse chronological order.
    pub async fn list_recent_ledger_entries(
        &self,
        plan_id: &str,
        limit: usize,
    ) -> Result<Vec<LedgerEntry>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).map_err(|_| {
            StorageError::InvalidData("list_recent_ledger_entries limit overflows i64".into())
        })?;

        let rows = self
            .exec
            .query_all(
                "SELECT id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
                 FROM ledger_entries
                 WHERE plan_id = ?
                 ORDER BY created_at DESC, rowid DESC
                 LIMIT ?",
                &[
                    SqlValue::Text(plan_id.to_owned()),
                    SqlValue::Int(limit_i64),
                ],
            )
            .await?;
        rows.iter().map(parse_ledger_entry_row).collect()
    }

    /// Lists distinct sorted member user IDs who were debited in the given billing cycle.
    pub async fn list_billed_member_ids_for_cycle(
        &self,
        cycle_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT DISTINCT member_user_id
                 FROM ledger_entries
                 WHERE cycle_id = ? AND kind = 'debit'
                 ORDER BY member_user_id ASC",
                &[SqlValue::Text(cycle_id.to_owned())],
            )
            .await?;
        rows.iter()
            .map(|row| row.get_str(0).map(str::to_owned))
            .collect()
    }

    /// Inserts a new pending payment claim, returning `Ok(false)` when a pending claim already exists
    /// for the same `(plan_id, member_user_id)` or duplicate `claim.id`.
    pub async fn create_pending_claim(&self, claim: &PaymentClaim) -> Result<bool, StorageError> {
        if claim.status != ClaimStatus::Pending {
            return Err(StorageError::InvalidData(
                "create_pending_claim requires Pending status".into(),
            ));
        }
        if claim.amount_cents == 0 {
            return Err(StorageError::InvalidData(
                "claim amount_cents must be greater than zero".into(),
            ));
        }
        let amount_i64 = u64_to_i64(claim.amount_cents, "amount_cents")?;

        let result = self
            .exec
            .execute(
                "INSERT INTO payment_claims (
                    id, plan_id, member_user_id, amount_cents, proof_file_id,
                    status, reviewed_by, created_at, reviewed_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                &[
                    SqlValue::Text(claim.id.clone()),
                    SqlValue::Text(claim.plan_id.clone()),
                    SqlValue::Text(claim.member_user_id.clone()),
                    SqlValue::Int(amount_i64),
                    opt_str_value(claim.proof_file_id.as_deref()),
                    SqlValue::Text(claim_status_to_str(claim.status).to_owned()),
                    opt_str_value(claim.reviewed_by.as_deref()),
                    SqlValue::Text(claim.created_at.clone()),
                    opt_str_value(claim.reviewed_at.as_deref()),
                ],
            )
            .await;

        match result {
            Ok(_) => Ok(true),
            Err(StorageError::UniqueViolation) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Fetches a payment claim by ID.
    pub async fn get_claim(&self, claim_id: &str) -> Result<Option<PaymentClaim>, StorageError> {
        let sql = format!("{SELECT_CLAIM_COLUMNS} WHERE id = ?");
        let row = self
            .exec
            .query_one(&sql, &[SqlValue::Text(claim_id.to_owned())])
            .await?;

        row.as_ref().map(parse_claim_row).transpose()
    }

    /// Lists all pending payment claims for a plan ordered by creation timestamp.
    pub async fn list_pending_claims(
        &self,
        plan_id: &str,
    ) -> Result<Vec<PaymentClaim>, StorageError> {
        let sql = format!(
            "{SELECT_CLAIM_COLUMNS} WHERE plan_id = ? AND status = 'pending' ORDER BY created_at ASC, id ASC"
        );
        let rows = self
            .exec
            .query_all(&sql, &[SqlValue::Text(plan_id.to_owned())])
            .await?;
        rows.iter().map(parse_claim_row).collect()
    }

    /// Attaches a payment proof file ID to a pending claim owned by `member_user_id`.
    ///
    /// Returns `Ok(true)` if the matching pending claim was updated, or `Ok(false)` otherwise.
    pub async fn attach_claim_proof(
        &self,
        claim_id: &str,
        member_user_id: &str,
        proof_file_id: &str,
    ) -> Result<bool, StorageError> {
        let trimmed = proof_file_id.trim();
        if trimmed.is_empty() {
            return Err(StorageError::InvalidData(
                "proof_file_id must not be blank".into(),
            ));
        }

        let affected = self
            .exec
            .execute(
                "UPDATE payment_claims
                 SET proof_file_id = ?
                 WHERE id = ? AND member_user_id = ? AND status = 'pending'",
                &[
                    SqlValue::Text(trimmed.to_owned()),
                    SqlValue::Text(claim_id.to_owned()),
                    SqlValue::Text(member_user_id.to_owned()),
                ],
            )
            .await?;

        Ok(affected == 1)
    }

    /// Atomically transitions a `'pending'` claim to its new review state and optionally appends
    /// a corresponding ledger entry.
    ///
    /// Returns `Ok(true)` if the claim was still `'pending'` and transitioned, or `Ok(false)` if
    /// it had already been transitioned (e.g., by a racing host tap), in which case no ledger entry
    /// is written.
    pub async fn apply_claim_transition(
        &self,
        updated_claim: &PaymentClaim,
        ledger_entry: Option<&LedgerEntry>,
    ) -> Result<bool, StorageError> {
        if updated_claim.status == ClaimStatus::Pending {
            return Err(StorageError::InvalidData(
                "claim transition target cannot be pending".into(),
            ));
        }

        let update_sql = "UPDATE payment_claims
             SET status = ?, reviewed_by = ?, reviewed_at = ?
             WHERE id = ? AND status = 'pending'";
        let update_params = vec![
            SqlValue::Text(claim_status_to_str(updated_claim.status).to_owned()),
            opt_str_value(updated_claim.reviewed_by.as_deref()),
            opt_str_value(updated_claim.reviewed_at.as_deref()),
            SqlValue::Text(updated_claim.id.clone()),
        ];

        let Some(entry) = ledger_entry else {
            let affected = self.exec.execute(update_sql, &update_params).await?;
            return Ok(affected == 1);
        };

        let mut insert_params = ledger_entry_insert_params(entry);
        insert_params.push(SqlValue::Text(updated_claim.id.clone()));

        let statements = [
            SqlStatement::new(
                "INSERT INTO ledger_entries (
                    id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
                )
                SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?
                WHERE EXISTS (SELECT 1 FROM payment_claims WHERE id = ? AND status = 'pending')",
                insert_params,
            ),
            SqlStatement::new(update_sql, update_params),
        ];

        let counts = self.exec.batch(&statements).await?;
        Ok(counts.get(1).copied().unwrap_or(0) == 1)
    }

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
                "SELECT id, dedupe_key, chat_id, method, payload_json, status, attempts, next_attempt_at, last_error
                 FROM outbox_messages
                 WHERE status = 'pending' AND next_attempt_at <= ?
                 ORDER BY next_attempt_at ASC, created_at ASC, id ASC
                 LIMIT ?",
                &[SqlValue::Text(now_iso.to_owned()), SqlValue::Int(limit_i64)],
            )
            .await?;

        rows.iter().map(parse_outbox_row).collect()
    }

    /// Claims due pending outbox messages and atomically leases them until `lease_until_iso`
    /// by advancing `next_attempt_at` inside a single conditional batch.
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
                     WHERE id = ? AND status = 'pending' AND next_attempt_at <= ?",
                    vec![
                        SqlValue::Text(lease_until_iso.to_owned()),
                        SqlValue::Text(msg.id.clone()),
                        SqlValue::Text(now_iso.to_owned()),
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

    /// Marks a pending outbox message as delivered.
    pub async fn mark_outbox_sent(&self, id: &str, now_iso: &str) -> Result<(), StorageError> {
        self.exec
            .execute(
                "UPDATE outbox_messages SET status = 'sent', sent_at = ? WHERE id = ? AND status = 'pending'",
                &[
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(id.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Increments a pending outbox message's attempt counter and either reschedules it or marks it failed.
    pub async fn reschedule_outbox(
        &self,
        id: &str,
        next_attempt_at: &str,
        error: &str,
        mark_failed: bool,
    ) -> Result<(), StorageError> {
        let next_status = if mark_failed { "failed" } else { "pending" };
        self.exec
            .execute(
                "UPDATE outbox_messages
                 SET attempts = attempts + 1,
                     next_attempt_at = ?,
                     last_error = ?,
                     status = ?
                 WHERE id = ? AND status = 'pending'",
                &[
                    SqlValue::Text(next_attempt_at.to_owned()),
                    SqlValue::Text(error.to_owned()),
                    SqlValue::Text(next_status.to_owned()),
                    SqlValue::Text(id.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Applies multiple outbox delivery outcomes atomically in a single batch call.
    pub async fn apply_outbox_outcomes(
        &self,
        outcomes: &[OutboxOutcome],
    ) -> Result<(), StorageError> {
        self.apply_outbox_outcomes_and_disable_dms(outcomes, &[], "")
            .await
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
                        "UPDATE outbox_messages SET status = 'sent', sent_at = ? WHERE id = ? AND status = 'pending'",
                        vec![SqlValue::Text(now_iso.clone()), SqlValue::Text(id.clone())],
                    ));
                }
                OutboxOutcome::Reschedule {
                    id,
                    next_attempt_at,
                    error,
                    mark_failed,
                } => {
                    let next_status = if *mark_failed { "failed" } else { "pending" };
                    statements.push(SqlStatement::new(
                        "UPDATE outbox_messages
                         SET attempts = attempts + 1,
                             next_attempt_at = ?,
                             last_error = ?,
                             status = ?
                         WHERE id = ? AND status = 'pending'",
                        vec![
                            SqlValue::Text(next_attempt_at.clone()),
                            SqlValue::Text(error.clone()),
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

    /// Idempotently records that a billing reminder was sent for `(cycle_id, member_user_id, offset_days)`.
    pub async fn record_reminder_sent(
        &self,
        plan_id: &str,
        cycle_id: &str,
        member_user_id: &str,
        offset_days: u16,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        let result = self
            .exec
            .execute(
                "INSERT INTO reminder_logs (plan_id, cycle_id, member_user_id, offset_days, sent_at)
                 VALUES (?, ?, ?, ?, ?)",
                &[
                    SqlValue::Text(plan_id.to_owned()),
                    SqlValue::Text(cycle_id.to_owned()),
                    SqlValue::Text(member_user_id.to_owned()),
                    SqlValue::Int(i64::from(offset_days)),
                    SqlValue::Text(now_iso.to_owned()),
                ],
            )
            .await;

        match result {
            Ok(_) | Err(StorageError::UniqueViolation) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Idempotently records multiple `(plan_id, cycle_id, member_user_id, offset_days, sent_at)`
    /// reminder log rows in a single batch.
    pub async fn record_reminders_sent_batch(
        &self,
        entries: &[(&str, &str, &str, u16, &str)],
    ) -> Result<(), StorageError> {
        if entries.is_empty() {
            return Ok(());
        }

        let statements: Vec<SqlStatement> = entries
            .iter()
            .map(|&(plan_id, cycle_id, member_user_id, offset_days, sent_at)| {
                SqlStatement::new(
                    "INSERT OR IGNORE INTO reminder_logs (plan_id, cycle_id, member_user_id, offset_days, sent_at)
                     VALUES (?, ?, ?, ?, ?)",
                    vec![
                        SqlValue::Text(plan_id.to_owned()),
                        SqlValue::Text(cycle_id.to_owned()),
                        SqlValue::Text(member_user_id.to_owned()),
                        SqlValue::Int(i64::from(offset_days)),
                        SqlValue::Text(sent_at.to_owned()),
                    ],
                )
            })
            .collect();

        self.exec.batch(&statements).await?;
        Ok(())
    }

    /// Lists all `(member_user_id, offset_days)` reminder pairs already recorded for `cycle_id`.
    pub async fn list_sent_reminder_offsets(
        &self,
        cycle_id: &str,
    ) -> Result<BTreeSet<(String, u16)>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT member_user_id, offset_days
                 FROM reminder_logs
                 WHERE cycle_id = ?",
                &[SqlValue::Text(cycle_id.to_owned())],
            )
            .await?;

        let mut sent = BTreeSet::new();
        for row in &rows {
            let member_user_id = row.get_str(0)?.to_owned();
            let offset_days = i64_to_u16(row.get_i64(1)?, "offset_days")?;
            sent.insert((member_user_id, offset_days));
        }
        Ok(sent)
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
    pub async fn delete_setup_session(&self, key: &str) -> Result<(), StorageError> {
        self.exec
            .execute(
                "DELETE FROM setup_sessions WHERE key = ?",
                &[SqlValue::Text(key.to_owned())],
            )
            .await?;
        Ok(())
    }

    /// Deletes all setup sessions whose `expires_at` is at or before `now_iso`.
    pub async fn purge_expired_setup_sessions(&self, now_iso: &str) -> Result<u64, StorageError> {
        self.exec
            .execute(
                "DELETE FROM setup_sessions WHERE expires_at <= ?",
                &[SqlValue::Text(now_iso.to_owned())],
            )
            .await
    }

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
                   LIMIT 100
               )",
            vec![
                SqlValue::Text(input.plan_id.clone()),
                SqlValue::Text(input.plan_id.clone()),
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
                 SET status = 'removed', nickname = NULL, updated_at = ?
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
                 WHERE status = 'pending' AND chat_id = ?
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
                "UPDATE users
                 SET display_name = 'Former Member', username = NULL, dm_enabled = 0, updated_at = ?
                 WHERE telegram_user_id = ?
                   AND NOT EXISTS (SELECT 1 FROM plans WHERE host_user_id = ? AND status != 'archived')",
                vec![
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                    SqlValue::Text(telegram_user_id.to_owned()),
                ],
            ),
        ];

        let counts = self.exec.batch(&statements).await?;
        if counts.last().copied().unwrap_or(0) == 0 {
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
        }
        Ok(ForgetResult::Forgotten)
    }
}

fn ledger_entry_insert_params(entry: &LedgerEntry) -> Vec<SqlValue> {
    vec![
        SqlValue::Text(entry.id.clone()),
        SqlValue::Text(entry.plan_id.clone()),
        opt_str_value(entry.cycle_id.as_deref()),
        SqlValue::Text(entry.member_user_id.clone()),
        SqlValue::Text(ledger_entry_kind_to_str(entry.kind).to_owned()),
        SqlValue::Int(entry.amount_cents),
        opt_str_value(entry.note.as_deref()),
        SqlValue::Text(entry.actor_user_id.clone()),
        SqlValue::Text(entry.created_at.clone()),
    ]
}

fn parse_user_row(row: &SqlRow) -> Result<UserRecord, StorageError> {
    Ok(UserRecord {
        telegram_user_id: row.get_str(0)?.to_owned(),
        display_name: row.get_str(1)?.to_owned(),
        username: row.get_opt_str(2)?.map(str::to_owned),
        dm_enabled: i64_to_bool(row.get_i64(3)?, "dm_enabled")?,
        privacy_accepted_at: row.get_opt_str(4)?.map(str::to_owned),
    })
}

fn parse_plan_row(row: &SqlRow) -> Result<PlanRecord, StorageError> {
    let reminder_days_raw = row.get_str(11)?;
    let reminder_days: Vec<u16> = serde_json::from_str(reminder_days_raw)
        .map_err(|err| StorageError::InvalidData(format!("invalid reminder_days_json: {err}")))?;
    let split_seats = match row.get_opt_i64(16)? {
        Some(v) => {
            let seats = i64_to_u32(v, "split_seats")?;
            if seats == 0 {
                return Err(StorageError::InvalidData(
                    "plan split_seats must be at least 1".into(),
                ));
            }
            Some(seats)
        }
        None => None,
    };

    Ok(PlanRecord {
        plan: Plan {
            id: row.get_str(0)?.to_owned(),
            chat_id: row.get_str(1)?.to_owned(),
            name: row.get_str(2)?.to_owned(),
            host_user_id: row.get_str(3)?.to_owned(),
            total_cents: i64_to_u64(row.get_i64(6)?, "total_cents")?,
            cadence: parse_cadence(row.get_str(7)?)?,
            anchor_day: i64_to_u8(row.get_i64(8)?, "anchor_day")?,
            rounding_mode: parse_rounding_mode(row.get_str(9)?)?,
            host_participates: i64_to_bool(row.get_i64(10)?, "host_participates")?,
            split_seats,
            reminder_days,
            next_bill_date: parse_civil_date(row.get_str(12)?, "next_bill_date")?,
            cycle_count: i64_to_u64(row.get_i64(13)?, "cycle_count")?,
            status: parse_plan_status(row.get_str(14)?)?,
        },
        chat_title: row.get_opt_str(15)?.and_then(normalize_non_empty),
        paynow_proxy_type: parse_proxy_kind(row.get_str(4)?)?,
        paynow_proxy_mask: row.get_str(5)?.to_owned(),
    })
}

fn parse_plan_member_row(row: &SqlRow) -> Result<PlanMember, StorageError> {
    let snoozed_until_sgt = match row.get_opt_str(3)? {
        Some(s) => Some(parse_civil_date(s, "snoozed_until")?),
        None => None,
    };

    Ok(PlanMember {
        plan_id: row.get_str(0)?.to_owned(),
        user_id: row.get_str(1)?.to_owned(),
        status: parse_member_status(row.get_str(2)?)?,
        snoozed_until_sgt,
    })
}

fn parse_billing_cycle_row(row: &SqlRow) -> Result<BillingCycleRecord, StorageError> {
    parse_billing_cycle_row_at(row, 0)
}

fn parse_billing_cycle_row_at(
    row: &SqlRow,
    offset: usize,
) -> Result<BillingCycleRecord, StorageError> {
    Ok(BillingCycleRecord {
        id: row.get_str(offset)?.to_owned(),
        plan_id: row.get_str(offset + 1)?.to_owned(),
        cycle_key: row.get_str(offset + 2)?.to_owned(),
        due_date: parse_civil_date(row.get_str(offset + 3)?, "due_date")?,
        total_cents: i64_to_u64(row.get_i64(offset + 4)?, "total_cents")?,
        cycle_index: i64_to_u64(row.get_i64(offset + 5)?, "cycle_index")?,
        summary_message_id: row.get_opt_i64(offset + 6)?,
    })
}

fn parse_ledger_entry_row(row: &SqlRow) -> Result<LedgerEntry, StorageError> {
    Ok(LedgerEntry {
        id: row.get_str(0)?.to_owned(),
        plan_id: row.get_str(1)?.to_owned(),
        cycle_id: row.get_opt_str(2)?.map(str::to_owned),
        member_user_id: row.get_str(3)?.to_owned(),
        kind: parse_ledger_entry_kind(row.get_str(4)?)?,
        amount_cents: row.get_i64(5)?,
        note: row.get_opt_str(6)?.map(str::to_owned),
        actor_user_id: row.get_str(7)?.to_owned(),
        created_at: row.get_str(8)?.to_owned(),
    })
}

fn parse_claim_row(row: &SqlRow) -> Result<PaymentClaim, StorageError> {
    Ok(PaymentClaim {
        id: row.get_str(0)?.to_owned(),
        plan_id: row.get_str(1)?.to_owned(),
        member_user_id: row.get_str(2)?.to_owned(),
        amount_cents: i64_to_u64(row.get_i64(3)?, "amount_cents")?,
        proof_file_id: row.get_opt_str(4)?.map(str::to_owned),
        status: parse_claim_status(row.get_str(5)?)?,
        reviewed_by: row.get_opt_str(6)?.map(str::to_owned),
        created_at: row.get_str(7)?.to_owned(),
        reviewed_at: row.get_opt_str(8)?.map(str::to_owned),
    })
}

fn parse_outbox_row(row: &SqlRow) -> Result<OutboxMessageRecord, StorageError> {
    Ok(OutboxMessageRecord {
        id: row.get_str(0)?.to_owned(),
        dedupe_key: row.get_str(1)?.to_owned(),
        chat_id: row.get_str(2)?.to_owned(),
        method: row.get_str(3)?.to_owned(),
        payload_json: row.get_str(4)?.to_owned(),
        status: row.get_str(5)?.to_owned(),
        attempts: i64_to_u32(row.get_i64(6)?, "attempts")?,
        next_attempt_at: row.get_str(7)?.to_owned(),
        last_error: row.get_opt_str(8)?.map(str::to_owned),
    })
}

fn parse_setup_session_row(row: &SqlRow) -> Result<SetupSessionRecord, StorageError> {
    Ok(SetupSessionRecord {
        key: row.get_str(0)?.to_owned(),
        flow: row.get_str(1)?.to_owned(),
        state_json: row.get_str(2)?.to_owned(),
        expires_at: row.get_str(3)?.to_owned(),
    })
}

fn parse_activity_log_row(row: &SqlRow) -> Result<ActivityLogRecord, StorageError> {
    Ok(ActivityLogRecord {
        id: row.get_str(0)?.to_owned(),
        plan_id: row.get_str(1)?.to_owned(),
        event_type: row.get_str(2)?.to_owned(),
        actor_user_id: row.get_opt_str(3)?.map(str::to_owned),
        target_user_id: row.get_opt_str(4)?.map(str::to_owned),
        amount_cents: row.get_opt_i64(5)?,
        detail: row.get_opt_str(6)?.map(str::to_owned),
        created_at: row.get_str(7)?.to_owned(),
    })
}

fn parse_exported_ledger_row(row: &SqlRow) -> Result<ExportedLedgerRow, StorageError> {
    Ok(ExportedLedgerRow {
        plan_id: row.get_str(0)?.to_owned(),
        plan_name: row.get_str(1)?.to_owned(),
        proxy_mask: row.get_str(2)?.to_owned(),
        entry_id: row.get_str(3)?.to_owned(),
        cycle_id: row.get_opt_str(4)?.map(str::to_owned),
        member_user_id: row.get_str(5)?.to_owned(),
        kind: row.get_str(6)?.to_owned(),
        amount_cents: row.get_i64(7)?,
        note: row.get_opt_str(8)?.map(str::to_owned),
        created_at: row.get_str(9)?.to_owned(),
    })
}

fn push_csv_text_field(out: &mut String, field: &str) {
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

fn push_csv_field(out: &mut String, field: &str) {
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

fn bool_to_i64(v: bool) -> i64 {
    i64::from(v)
}

fn i64_to_bool(v: i64, field: &str) -> Result<bool, StorageError> {
    match v {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(StorageError::InvalidData(format!(
            "invalid boolean value {other} for {field}"
        ))),
    }
}

fn u64_to_i64(v: u64, field: &str) -> Result<i64, StorageError> {
    i64::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} overflows signed 64-bit integer")))
}

fn i64_to_u64(v: i64, field: &str) -> Result<u64, StorageError> {
    u64::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} must be non-negative (got {v})")))
}

fn i64_to_u8(v: i64, field: &str) -> Result<u8, StorageError> {
    u8::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} out of u8 range (got {v})")))
}

fn i64_to_u16(v: i64, field: &str) -> Result<u16, StorageError> {
    u16::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} out of u16 range (got {v})")))
}

fn i64_to_u32(v: i64, field: &str) -> Result<u32, StorageError> {
    u32::try_from(v)
        .map_err(|_| StorageError::InvalidData(format!("{field} out of u32 range (got {v})")))
}

fn opt_str_value(val: Option<&str>) -> SqlValue {
    match val {
        Some(s) => SqlValue::Text(s.to_owned()),
        None => SqlValue::Null,
    }
}

fn normalize_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn parse_civil_date(s: &str, field: &str) -> Result<CivilDate, StorageError> {
    CivilDate::parse(s)
        .map_err(|_| StorageError::InvalidData(format!("invalid CivilDate for {field}: {s}")))
}

fn proxy_kind_to_str(kind: ProxyKind) -> &'static str {
    match kind {
        ProxyKind::Mobile => "mobile",
        ProxyKind::Uen => "uen",
    }
}

fn parse_proxy_kind(s: &str) -> Result<ProxyKind, StorageError> {
    match s {
        "mobile" => Ok(ProxyKind::Mobile),
        "uen" => Ok(ProxyKind::Uen),
        other => Err(StorageError::InvalidData(format!(
            "invalid paynow_proxy_type: {other}"
        ))),
    }
}

fn cadence_to_str(cadence: Cadence) -> &'static str {
    match cadence {
        Cadence::Monthly => "monthly",
        Cadence::Quarterly => "quarterly",
        Cadence::Semiannual => "semiannual",
        Cadence::Yearly => "yearly",
    }
}

fn parse_cadence(s: &str) -> Result<Cadence, StorageError> {
    match s {
        "monthly" => Ok(Cadence::Monthly),
        "quarterly" => Ok(Cadence::Quarterly),
        "semiannual" => Ok(Cadence::Semiannual),
        "yearly" => Ok(Cadence::Yearly),
        other => Err(StorageError::InvalidData(format!(
            "invalid cadence: {other}"
        ))),
    }
}

fn rounding_mode_to_str(mode: RoundingMode) -> &'static str {
    match mode {
        RoundingMode::HostSafeCeil => "host_safe_ceil",
        RoundingMode::FairRotation => "fair_rotation",
    }
}

fn parse_rounding_mode(s: &str) -> Result<RoundingMode, StorageError> {
    match s {
        "host_safe_ceil" => Ok(RoundingMode::HostSafeCeil),
        "fair_rotation" => Ok(RoundingMode::FairRotation),
        other => Err(StorageError::InvalidData(format!(
            "invalid rounding_mode: {other}"
        ))),
    }
}

fn plan_status_to_str(status: PlanStatus) -> &'static str {
    match status {
        PlanStatus::Active => "active",
        PlanStatus::Paused => "paused",
        PlanStatus::Archived => "archived",
    }
}

fn parse_plan_status(s: &str) -> Result<PlanStatus, StorageError> {
    match s {
        "active" => Ok(PlanStatus::Active),
        "paused" => Ok(PlanStatus::Paused),
        "archived" => Ok(PlanStatus::Archived),
        other => Err(StorageError::InvalidData(format!(
            "invalid plan status: {other}"
        ))),
    }
}

fn member_status_to_str(status: MemberStatus) -> &'static str {
    match status {
        MemberStatus::Active => "active",
        MemberStatus::Paused => "paused",
        MemberStatus::Removed => "removed",
    }
}

fn parse_member_status(s: &str) -> Result<MemberStatus, StorageError> {
    match s {
        "active" => Ok(MemberStatus::Active),
        "paused" => Ok(MemberStatus::Paused),
        "removed" => Ok(MemberStatus::Removed),
        other => Err(StorageError::InvalidData(format!(
            "invalid member status: {other}"
        ))),
    }
}

fn ledger_entry_kind_to_str(kind: LedgerEntryKind) -> &'static str {
    match kind {
        LedgerEntryKind::Debit => "debit",
        LedgerEntryKind::PaymentConfirmed => "payment_confirmed",
        LedgerEntryKind::CreditPrepay => "credit_prepay",
        LedgerEntryKind::Adjustment => "adjustment",
        LedgerEntryKind::OneOffDebit => "one_off_debit",
    }
}

fn parse_ledger_entry_kind(s: &str) -> Result<LedgerEntryKind, StorageError> {
    match s {
        "debit" => Ok(LedgerEntryKind::Debit),
        "payment_confirmed" => Ok(LedgerEntryKind::PaymentConfirmed),
        "credit_prepay" => Ok(LedgerEntryKind::CreditPrepay),
        "adjustment" => Ok(LedgerEntryKind::Adjustment),
        "one_off_debit" => Ok(LedgerEntryKind::OneOffDebit),
        other => Err(StorageError::InvalidData(format!(
            "invalid ledger entry kind: {other}"
        ))),
    }
}

fn claim_status_to_str(status: ClaimStatus) -> &'static str {
    match status {
        ClaimStatus::Pending => "pending",
        ClaimStatus::Confirmed => "confirmed",
        ClaimStatus::Rejected => "rejected",
        ClaimStatus::Cancelled => "cancelled",
    }
}

fn parse_claim_status(s: &str) -> Result<ClaimStatus, StorageError> {
    match s {
        "pending" => Ok(ClaimStatus::Pending),
        "confirmed" => Ok(ClaimStatus::Confirmed),
        "rejected" => Ok(ClaimStatus::Rejected),
        "cancelled" => Ok(ClaimStatus::Cancelled),
        other => Err(StorageError::InvalidData(format!(
            "invalid claim status: {other}"
        ))),
    }
}
