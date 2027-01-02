//! Bills, and the ledger of who owes what.

use ledger_core::{CivilDate, LedgerEntry, LedgerEntryKind};

use super::outbox::queue_message_statement;
use super::rows::{
    ledger_entry_kind_to_str, opt_str_value, parse_billing_cycle_row, parse_ledger_entry_row,
    u64_to_i64,
};
use super::{
    BILLING_SNAPSHOT, BillingCycleRecord, CenvyRepository, INSERT_LEDGER_ENTRY_SQL, QueuedMessage,
    RecordCycleInput, RecordCycleOutcome,
};
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement, SqlValue};

impl<E: SqlExecutor> CenvyRepository<E> {
    /// Returns everything the next bill depends on as one value, or `None` if the plan is gone.
    ///
    /// Read it before the plan and its members, and pass it to [`Self::record_cycle_with_messages`],
    /// which saves nothing if any of it has changed by then.
    pub async fn billing_snapshot(&self, plan_id: &str) -> Result<Option<String>, StorageError> {
        let row = self
            .exec
            .query_one(
                &format!("SELECT {BILLING_SNAPSHOT} FROM plans WHERE id = ?"),
                &[SqlValue::Text(plan_id.to_owned())],
            )
            .await?;
        row.map(|row| row.get_str(0).map(str::to_owned)).transpose()
    }

    /// Atomically saves a billing cycle, its member debits and the `messages` that announce it, and
    /// advances the plan schedule.
    ///
    /// Everything hangs on the cycle row, which is only inserted while the plan is active and its
    /// [`Self::billing_snapshot`] is still the one the bill was worked out from. A tap that lands in
    /// between can therefore never charge someone who left, or anyone twice.
    pub async fn record_cycle_with_messages(
        &self,
        input: &RecordCycleInput,
        messages: &[QueuedMessage],
    ) -> Result<RecordCycleOutcome, StorageError> {
        let total_cents_i64 = u64_to_i64(input.total_cents, "total_cents")?;
        let cycle_index_i64 = u64_to_i64(input.cycle_index, "cycle_index")?;
        for entry in &input.debits {
            validate_ledger_entry(entry)?;
        }
        let text = |value: &str| SqlValue::Text(value.to_owned());

        let mut statements = Vec::with_capacity(input.debits.len() + messages.len() + 3);
        let params = vec![
            text(&input.cycle_id),
            text(&input.plan_id),
            text(&input.cycle_key),
            SqlValue::Text(input.due_date.to_string()),
            SqlValue::Int(total_cents_i64),
            SqlValue::Int(cycle_index_i64),
            text(&input.now_iso),
            text(&input.plan_id),
            text(&input.snapshot),
        ];
        statements.push(
            SqlStatement::new(
                format!(
                    "INSERT INTO billing_cycles (
                    id, plan_id, cycle_key, due_date, total_cents, cycle_index, summary_message_id, created_at
                )
                SELECT ?, ?, ?, ?, ?, ?, NULL, ?
                WHERE EXISTS (
                    SELECT 1 FROM plans
                    WHERE id = ? AND status = 'active' AND {BILLING_SNAPSHOT} = ?
                )"
                ),
                params,
            )
            .require_affected(),
        );

        for entry in &input.debits {
            let mut params = ledger_entry_insert_params(entry);
            params.push(text(&input.cycle_id));
            statements.push(SqlStatement::new(
                "INSERT INTO ledger_entries (
                    id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
                )
                SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?
                WHERE EXISTS (SELECT 1 FROM billing_cycles WHERE id = ?)",
                params,
            ));
        }

        // Shares charged ahead of this bill become part of it.
        if !input.charged_ahead_ids.is_empty() {
            let ids_json = serde_json::to_string(&input.charged_ahead_ids).map_err(|err| {
                StorageError::InvalidData(format!("failed to serialize charged_ahead_ids: {err}"))
            })?;
            statements.push(SqlStatement::new(
                "UPDATE ledger_entries SET cycle_id = ?
                 WHERE plan_id = ? AND id IN (SELECT value FROM json_each(?))
                   AND cycle_id IS NULL
                   AND EXISTS (SELECT 1 FROM billing_cycles WHERE id = ?)",
                vec![
                    text(&input.cycle_id),
                    text(&input.plan_id),
                    SqlValue::Text(ids_json),
                    text(&input.cycle_id),
                ],
            ));
        }

        let guard = Some(input.cycle_id.as_str());
        statements.extend(
            messages
                .iter()
                .map(|msg| queue_message_statement(msg, &input.now_iso, guard)),
        );

        statements.push(SqlStatement::new(
            "UPDATE plans SET next_bill_date = ?, cycle_count = cycle_count + 1, updated_at = ?
             WHERE id = ? AND EXISTS (SELECT 1 FROM billing_cycles WHERE id = ?)",
            vec![
                SqlValue::Text(input.next_bill_date.to_string()),
                text(&input.now_iso),
                text(&input.plan_id),
                text(&input.cycle_id),
            ],
        ));

        match self.exec.batch(&statements).await {
            Ok(counts) if counts.first() == Some(&1) => Ok(RecordCycleOutcome::Recorded),
            Ok(_) => Ok(RecordCycleOutcome::Changed),
            Err(StorageError::UniqueViolation) => {
                let exists = self
                    .exec
                    .query_one(
                        "SELECT 1 FROM billing_cycles WHERE plan_id = ? AND cycle_key = ?",
                        &[text(&input.plan_id), text(&input.cycle_key)],
                    )
                    .await?
                    .is_some();
                if exists {
                    Ok(RecordCycleOutcome::AlreadyBilled)
                } else {
                    Err(StorageError::UniqueViolation)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Charges one member their share of a bill that has not gone out yet.
    ///
    /// Such a charge is a debit that has no cycle and names the bill's month in `note`. The bill
    /// then leaves the member out and takes the charge into its cycle. `same_bill_keys` are the
    /// months that belong to the same bill. Returns `false` if that bill went out already or the
    /// member already has a charge for it.
    pub async fn charge_ahead_of_cycle(
        &self,
        entry: &LedgerEntry,
        same_bill_keys: &[String],
    ) -> Result<bool, StorageError> {
        validate_ledger_entry(entry)?;
        if same_bill_keys.is_empty() {
            return Err(StorageError::InvalidData(
                "same_bill_keys must not be empty".into(),
            ));
        }
        let keys_json = serde_json::to_string(same_bill_keys).map_err(|err| {
            StorageError::InvalidData(format!("failed to serialize same_bill_keys: {err}"))
        })?;
        let mut params = ledger_entry_insert_params(entry);
        params.push(SqlValue::Text(entry.plan_id.clone()));
        params.push(SqlValue::Text(entry.member_user_id.clone()));
        params.push(SqlValue::Text(keys_json));
        let inserted = self
            .exec
            .execute(
                "INSERT INTO ledger_entries (
                    id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
                )
                SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9
                WHERE NOT EXISTS (
                    SELECT 1 FROM ledger_entries
                    WHERE plan_id = ?10 AND member_user_id = ?11 AND kind = 'debit'
                      AND note IN (SELECT value FROM json_each(?12))
                ) AND NOT EXISTS (
                    SELECT 1 FROM billing_cycles
                    WHERE plan_id = ?10 AND cycle_key IN (SELECT value FROM json_each(?12))
                )",
                &params,
            )
            .await?;
        Ok(inserted > 0)
    }

    /// Fetches the most recent billing cycle for a plan.
    ///
    /// As in [`Self::list_reminder_candidate_plans_and_cycles`], a bill sent late is due on the day
    /// it was sent.
    pub async fn get_latest_cycle(
        &self,
        plan_id: &str,
    ) -> Result<Option<BillingCycleRecord>, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT id, plan_id, cycle_key,
                        MAX(due_date, COALESCE(date(created_at, '+8 hours'), due_date)),
                        total_cents, cycle_index, summary_message_id
                 FROM billing_cycles
                 WHERE plan_id = ?
                 ORDER BY cycle_index DESC, created_at DESC, id DESC
                 LIMIT 1",
                &[SqlValue::Text(plan_id.to_owned())],
            )
            .await?;

        row.as_ref().map(parse_billing_cycle_row).transpose()
    }

    /// Appends a single immutable ledger entry.
    pub async fn append_ledger_entry(&self, entry: &LedgerEntry) -> Result<(), StorageError> {
        validate_ledger_entry(entry)?;
        let params = ledger_entry_insert_params(entry);
        self.exec.execute(INSERT_LEDGER_ENTRY_SQL, &params).await?;
        Ok(())
    }

    /// Saves money the host says a member paid, and closes that member's waiting payment, if any.
    ///
    /// The host logs what arrived, and a waiting payment is about the same transfer. Left open, it
    /// could be confirmed later and count twice. Returns whether there was one.
    pub async fn log_payment(&self, entry: &LedgerEntry) -> Result<bool, StorageError> {
        validate_ledger_entry(entry)?;
        let counts = self
            .exec
            .batch(&[
                SqlStatement::new(INSERT_LEDGER_ENTRY_SQL, ledger_entry_insert_params(entry)),
                SqlStatement::new(
                    "UPDATE payment_claims
                     SET status = 'cancelled', reviewed_at = ?, reviewed_by = ?
                     WHERE plan_id = ? AND member_user_id = ? AND status = 'pending'",
                    vec![
                        SqlValue::Text(entry.created_at.clone()),
                        SqlValue::Text(entry.actor_user_id.clone()),
                        SqlValue::Text(entry.plan_id.clone()),
                        SqlValue::Text(entry.member_user_id.clone()),
                    ],
                ),
            ])
            .await?;
        Ok(counts.last() == Some(&1))
    }

    /// Saves an entry only if the member has exactly `known_entries` in this plan, so that it can't
    /// answer something that has changed since. Returns whether it was saved.
    pub async fn append_entry_if_unchanged(
        &self,
        entry: &LedgerEntry,
        known_entries: usize,
    ) -> Result<bool, StorageError> {
        validate_ledger_entry(entry)?;
        let mut params = ledger_entry_insert_params(entry);
        params.extend([
            SqlValue::Text(entry.plan_id.clone()),
            SqlValue::Text(entry.member_user_id.clone()),
            SqlValue::Int(i64::try_from(known_entries).unwrap_or(i64::MAX)),
        ]);
        let sql = "INSERT INTO ledger_entries (
                id, plan_id, cycle_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at
             ) SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?
             WHERE (SELECT COUNT(*) FROM ledger_entries WHERE plan_id = ? AND member_user_id = ?) = ?";
        Ok(self.exec.execute(sql, &params).await? == 1)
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
        )
        .require_affected();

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
}

/// Gives the charges a host made by hand for the next bill the month of its new date, before the
/// plan gets that date. They pay for the next bill that goes out, whichever month that is in. With
/// `expected`, it does nothing unless that is the plan's date now.
pub(super) fn carry_hand_charges(
    plan_id: &str,
    expected: Option<CivilDate>,
    new_date: CivilDate,
) -> SqlStatement {
    SqlStatement::new(
        "UPDATE ledger_entries SET note = ?1
         WHERE plan_id = ?2 AND kind = 'debit' AND cycle_id IS NULL AND note = (
             SELECT substr(next_bill_date, 1, 7) FROM plans
             WHERE id = ?2 AND next_bill_date = COALESCE(?3, next_bill_date)
         )",
        vec![
            SqlValue::Text(new_date.cycle_key()),
            SqlValue::Text(plan_id.to_owned()),
            expected.map_or(SqlValue::Null, |date| SqlValue::Text(date.to_string())),
        ],
    )
}

/// Matches `ledger_core::compute_member_balances`: zero entries and negative non-adjustment
/// entries would make the whole ledger unreadable, so they must never be saved.
pub(super) fn validate_ledger_entry(entry: &LedgerEntry) -> Result<(), StorageError> {
    if entry.amount_cents == 0 {
        return Err(StorageError::InvalidData(
            "ledger amount_cents must not be zero".into(),
        ));
    }
    if entry.amount_cents < 0 && entry.kind != LedgerEntryKind::Adjustment {
        return Err(StorageError::InvalidData(
            "non-adjustment ledger amount_cents must be positive".into(),
        ));
    }
    Ok(())
}

pub(super) fn ledger_entry_insert_params(entry: &LedgerEntry) -> Vec<SqlValue> {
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
