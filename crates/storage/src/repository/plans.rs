//! Plans: creating, finding, changing and moving them.

use super::presence::BOT;
use std::collections::BTreeSet;

use ledger_core::{CivilDate, Plan, PlanStatus};
use paynow_qr::PayNowProxy;

use super::bills::carry_hand_charges;
use super::rows::{
    bool_to_i64, cadence_to_str, normalize_non_empty, opt_date_value, opt_str_value,
    parse_billing_cycle_row_at, parse_plan_row, parse_proxy_kind, plan_status_to_str,
    proxy_kind_to_str, rounding_mode_to_str, u64_to_i64,
};
use super::{
    BillingCycleRecord, CenvyRepository, CreatePlanInput, OWING_MEMBERS, PlanPatch, PlanRecord,
    SELECT_PLAN_COLUMNS,
};
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement, SqlValue};

impl<E: SqlExecutor> CenvyRepository<E> {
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
            last_billed_date: None,
            topic_id: None,
            skipped_until: None,
        })
    }

    /// Sets the forum topic a plan's messages go to. `None` is the group's main chat.
    pub async fn set_plan_topic(
        &self,
        plan_id: &str,
        topic_id: Option<i64>,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "UPDATE plans SET topic_id = ? WHERE id = ?",
                &[
                    topic_id.map_or(SqlValue::Null, SqlValue::Int),
                    SqlValue::Text(plan_id.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Sends a plan's messages to the group's main chat from now on, unless the plan has left
    /// `old_topic_id` already.
    pub async fn leave_plan_topic(
        &self,
        plan_id: &str,
        old_topic_id: i64,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "UPDATE plans SET topic_id = NULL WHERE id = ? AND topic_id = ?",
                &[
                    SqlValue::Text(plan_id.to_owned()),
                    SqlValue::Int(old_topic_id),
                ],
            )
            .await?;
        Ok(())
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

        let plaintext = self.cipher.decrypt_zeroizing(encrypted, chat_id)?;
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

    /// Returns the PayNow details of the newest plan someone hosts, so they need not type them in
    /// again, with the form that is safe to show. `None` if there are none that can be read.
    pub async fn latest_paynow_of_host(
        &self,
        host_user_id: &str,
    ) -> Result<Option<(PayNowProxy, String)>, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT chat_id, paynow_proxy_type, paynow_proxy_enc, paynow_proxy_mask FROM plans
                 WHERE host_user_id = ? AND paynow_proxy_enc != ''
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                &[SqlValue::Text(host_user_id.to_owned())],
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let chat_id = row.get_str(0)?;
        let expected_kind = parse_proxy_kind(row.get_str(1)?)?;
        let encrypted = row.get_str(2)?;
        let mask = row.get_str(3)?.to_owned();
        let Ok(plaintext) = self.cipher.decrypt_zeroizing(encrypted, chat_id) else {
            return Ok(None);
        };
        let Ok(proxy) = PayNowProxy::parse(&plaintext) else {
            return Ok(None);
        };
        if proxy.kind() != expected_kind {
            return Ok(None);
        }
        Ok(Some((proxy, mask)))
    }

    /// Returns only the masked PayNow proxy of the newest plan someone hosts, without running
    /// AEAD decryption (used for preview/review screens).
    pub async fn latest_paynow_mask_of_host(
        &self,
        host_user_id: &str,
    ) -> Result<Option<String>, StorageError> {
        let row = self
            .exec
            .query_one(
                "SELECT paynow_proxy_mask FROM plans
                 WHERE host_user_id = ? AND paynow_proxy_enc != ''
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                &[SqlValue::Text(host_user_id.to_owned())],
            )
            .await?;
        row.map(|r| r.get_str(0).map(str::to_owned)).transpose()
    }

    /// Lists all group plans that have a posted billing card (`summary_message_id IS NOT NULL`)
    /// where `user_id` is the host, a member (including removed), or appears in `ledger_entries`.
    /// Used by `/forget` to scrub erased names and masked proxies from every live or archived card.
    pub async fn list_group_plans_for_card_refresh(
        &self,
        user_id: &str,
    ) -> Result<Vec<PlanRecord>, StorageError> {
        let sql = format!(
            "{SELECT_PLAN_COLUMNS} \
             WHERE substr(chat_id, 1, 1) = '-' \
               AND EXISTS (SELECT 1 FROM billing_cycles \
                           WHERE billing_cycles.plan_id = plans.id \
                             AND billing_cycles.summary_message_id IS NOT NULL) \
               AND id IN (SELECT id FROM plans WHERE host_user_id = ?1 \
                          UNION SELECT plan_id FROM plan_members WHERE user_id = ?1 \
                          UNION SELECT plan_id FROM ledger_entries WHERE member_user_id = ?1) \
             ORDER BY created_at ASC, id ASC"
        );
        let rows = self
            .exec
            .query_all(&sql, &[SqlValue::Text(user_id.to_owned())])
            .await?;
        rows.iter().map(parse_plan_row).collect()
    }

    /// Moves everything from a group to the new chat ID it got when it became a supergroup.
    ///
    /// PayNow details are encrypted for one chat ID, so they are encrypted again for the new one.
    /// Billing cards stay behind in the old chat, so they are forgotten and the next one is new.
    /// Returns how many plans moved.
    pub async fn migrate_chat(
        &self,
        old_chat_id: &str,
        new_chat_id: &str,
        now_iso: &str,
    ) -> Result<usize, StorageError> {
        if old_chat_id == new_chat_id {
            return Ok(0);
        }
        let text = |value: &str| SqlValue::Text(value.to_owned());
        let old_int = old_chat_id.parse::<i64>().ok();
        let new_int = new_chat_id.parse::<i64>().ok();

        let mut total_moved = 0usize;
        for _attempt in 0..3 {
            let plans = self
                .exec
                .query_all(
                    "SELECT id, paynow_proxy_enc FROM plans WHERE chat_id = ?",
                    &[text(old_chat_id)],
                )
                .await?;

            let mut statements = Vec::with_capacity(plans.len() * 2 + 4);
            let mut plan_stmt_indices = Vec::with_capacity(plans.len());
            for plan in &plans {
                let (plan_id, stored) = (plan.get_str(0)?, plan.get_str(1)?);
                // Archived forgotten plans have an empty ciphertext; any non-empty ciphertext must
                // decrypt cleanly so moving chat_id never strands a proxy under the old AAD.
                let encrypted = if stored.is_empty() {
                    String::new()
                } else {
                    let proxy = self.cipher.decrypt_zeroizing(stored, old_chat_id)?;
                    self.cipher.encrypt(&proxy, new_chat_id)?
                };
                plan_stmt_indices.push(statements.len());
                statements.push(
                    SqlStatement::new(
                        "UPDATE plans SET chat_id = ?, paynow_proxy_enc = ?, updated_at = ?
                         WHERE id = ? AND chat_id = ? AND paynow_proxy_enc = ?",
                        vec![
                            text(new_chat_id),
                            SqlValue::Text(encrypted),
                            text(now_iso),
                            text(plan_id),
                            text(old_chat_id),
                            text(stored),
                        ],
                    )
                    .require_affected(),
                );
                statements.push(SqlStatement::new(
                    "UPDATE billing_cycles SET summary_message_id = NULL WHERE plan_id = ?",
                    vec![text(plan_id)],
                ));
            }
            // Rewrite queued outbox rows via SQLite JSON1 so concurrent PDPA wipes (`''`) are
            // preserved and numeric prefixes cannot collide.
            statements.push(SqlStatement::new(
                "UPDATE outbox_messages
                 SET chat_id = ?1,
                     payload_json = CASE
                         WHEN payload_json = '' THEN ''
                         WHEN json_valid(payload_json)
                              AND json_type(payload_json, '$.chat_id') = 'text'
                              AND json_extract(payload_json, '$.chat_id') = ?2
                         THEN json_set(payload_json, '$.chat_id', ?1)
                         WHEN json_valid(payload_json)
                              AND json_type(payload_json, '$.chat_id') = 'integer'
                              AND ?3 IS NOT NULL AND ?4 IS NOT NULL
                              AND json_extract(payload_json, '$.chat_id') = ?3
                         THEN json_set(payload_json, '$.chat_id', ?4)
                         ELSE payload_json
                     END
                 WHERE chat_id = ?2 AND status IN ('pending', 'failed')",
                vec![
                    text(new_chat_id),
                    text(old_chat_id),
                    old_int.map_or(SqlValue::Null, SqlValue::Int),
                    new_int.map_or(SqlValue::Null, SqlValue::Int),
                ],
            ));
            // The same people are in the new chat, and what was known about them is as good.
            // Whether the bot can write there is another matter.
            statements.push(SqlStatement::new(
                "DELETE FROM group_presence WHERE chat_id = ? AND user_id = ?",
                vec![text(old_chat_id), text(BOT)],
            ));
            statements.push(SqlStatement::new(
                "UPDATE OR REPLACE group_presence SET chat_id = ? WHERE chat_id = ?",
                vec![text(new_chat_id), text(old_chat_id)],
            ));
            // A half-finished prompt points at a message in the old chat.
            statements.push(SqlStatement::new(
                "DELETE FROM setup_sessions
                 WHERE key >= ?1 || ':' AND key < ?1 || ';'",
                vec![text(old_chat_id)],
            ));
            let counts = self.exec.batch(&statements).await?;
            let committed_all = counts.len() == statements.len();
            if committed_all {
                total_moved += plan_stmt_indices.len();
                // Re-check for any plan created on old_chat_id concurrently before commit.
                let leftover = self
                    .exec
                    .query_one(
                        "SELECT 1 FROM plans WHERE chat_id = ? LIMIT 1",
                        &[text(old_chat_id)],
                    )
                    .await?;
                if leftover.is_none() {
                    return Ok(total_moved);
                }
            }
        }
        Ok(total_moved)
    }

    /// Lists plans belonging to a chat. Archived ones come along if `include_archived` is set, or
    /// if someone still owes money on them.
    pub async fn list_plans_by_chat(
        &self,
        chat_id: &str,
        include_archived: bool,
    ) -> Result<Vec<PlanRecord>, StorageError> {
        let sql = if include_archived {
            format!("{SELECT_PLAN_COLUMNS} WHERE chat_id = ? ORDER BY created_at ASC, id ASC")
        } else {
            format!(
                "{SELECT_PLAN_COLUMNS} WHERE chat_id = ? AND (status != 'archived' OR EXISTS ({OWING_MEMBERS})) ORDER BY created_at ASC, id ASC"
            )
        };

        let rows = self
            .exec
            .query_all(&sql, &[SqlValue::Text(chat_id.to_owned())])
            .await?;
        rows.iter().map(parse_plan_row).collect()
    }

    /// Lists the plans `user_id` hosts or is a member of, leaving out archived ones.
    ///
    /// A plan they still owe money on, or a hosted one where someone else does, is always there,
    /// even after it was archived or they left it.
    pub async fn list_plans_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<PlanRecord>, StorageError> {
        let sql = format!(
            "{SELECT_PLAN_COLUMNS} \
             WHERE id IN (SELECT id FROM plans WHERE host_user_id = ?1 \
                          UNION SELECT plan_id FROM plan_members WHERE user_id = ?1 \
                          UNION SELECT plan_id FROM ledger_entries WHERE member_user_id = ?1) \
               AND ((host_user_id = ?1 AND (status != 'archived' OR EXISTS ({OWING_MEMBERS}))) \
                OR (status != 'archived' \
                    AND EXISTS (SELECT 1 FROM plan_members \
                                WHERE plan_members.plan_id = plans.id \
                                  AND plan_members.user_id = ?1 \
                                  AND plan_members.status != 'removed')) \
                OR EXISTS (SELECT 1 FROM ledger_entries \
                           WHERE ledger_entries.plan_id = plans.id \
                             AND ledger_entries.member_user_id = ?1 \
                           GROUP BY member_user_id \
                           HAVING SUM(CASE WHEN kind IN ('payment_confirmed', 'credit_prepay') \
                                           THEN -amount_cents ELSE amount_cents END) > 0)) \
             ORDER BY created_at ASC, id ASC"
        );
        let rows = self
            .exec
            .query_all(&sql, &[SqlValue::Text(user_id.to_owned())])
            .await?;
        rows.iter().map(parse_plan_row).collect()
    }

    /// Lists active plans whose `next_bill_date` is on or before `today_sgt`.
    ///
    /// A plan whose row cannot be read comes back as its own error, so it cannot hold up the others.
    pub async fn list_due_active_plans(
        &self,
        today_sgt: CivilDate,
    ) -> Result<Vec<Result<PlanRecord, StorageError>>, StorageError> {
        let sql = format!(
            "{SELECT_PLAN_COLUMNS} WHERE status = 'active' AND next_bill_date <= ? ORDER BY next_bill_date ASC, id ASC"
        );
        let rows = self
            .exec
            .query_all(&sql, &[SqlValue::Text(today_sgt.to_string())])
            .await?;
        Ok(rows.iter().map(parse_plan_row).collect())
    }

    /// Lists non-archived plans eligible for reminder evaluation paired with their latest billing cycle.
    ///
    /// Excludes archived plans, plans without cycles, plans with empty `reminder_days`, cycles with
    /// `due_date > today_sgt`, and plans where no member currently has a positive net ledger balance.
    ///
    /// The returned cycle's `due_date` is never earlier than the SGT day the cycle was actually
    /// billed, so a bill sent late (e.g. after downtime) starts its reminder clock on that day.
    ///
    /// A plan whose row cannot be read comes back as its own error, so it cannot hold up the others.
    pub async fn list_reminder_candidate_plans_and_cycles(
        &self,
        today_sgt: CivilDate,
    ) -> Result<Vec<Result<(PlanRecord, BillingCycleRecord), StorageError>>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT p.id, p.chat_id, p.name, p.host_user_id, p.paynow_proxy_type, p.paynow_proxy_mask,
                        p.total_cents, p.cadence, p.anchor_day, p.rounding_mode, p.host_participates,
                        p.reminder_days_json, p.next_bill_date, p.cycle_count, p.status,
                        p.chat_title, p.split_seats, bc.due_date, p.topic_id, p.skipped_until,
                        bc.id, bc.plan_id, bc.cycle_key,
                        MAX(bc.due_date, COALESCE(date(bc.created_at, '+8 hours'), bc.due_date)),
                        bc.total_cents, bc.cycle_index, bc.summary_message_id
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
                 WHERE p.status IN ('active', 'paused')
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

        Ok(rows
            .iter()
            .map(|row| Ok((parse_plan_row(row)?, parse_billing_cycle_row_at(row, 20)?)))
            .collect())
    }

    /// Applies partial updates to an existing plan, re-encrypting the proxy when changed. Returns
    /// `false` if `only_if_next_bill_is` didn't hold, and then nothing is changed.
    pub async fn update_plan(
        &self,
        plan_id: &str,
        patch: &PlanPatch,
        now_iso: &str,
    ) -> Result<bool, StorageError> {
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

        let (proxy_chat_id, proxy_type_val, proxy_enc_val, proxy_mask_val) = match &patch.proxy {
            Some(proxy) => {
                let chat_row = self
                    .exec
                    .query_one(
                        "SELECT chat_id FROM plans WHERE id = ?",
                        &[SqlValue::Text(plan_id.to_owned())],
                    )
                    .await?
                    .ok_or(StorageError::NotFound)?;
                let chat_id = chat_row.get_str(0)?.to_owned();
                let enc = self.cipher.encrypt(proxy.value(), &chat_id)?;
                (
                    Some(chat_id),
                    SqlValue::Text(proxy_kind_to_str(proxy.kind()).to_owned()),
                    SqlValue::Text(enc),
                    SqlValue::Text(proxy.mask()),
                )
            }
            None => (None, SqlValue::Null, SqlValue::Null, SqlValue::Null),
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

        let mut statements = Vec::new();
        if let Some(new_date) = patch.next_bill_date {
            let expected = patch.only_if_next_bill_is;
            statements.push(carry_hand_charges(plan_id, expected, new_date));
        }
        statements.push(
            SqlStatement::new(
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
                    skipped_until = CASE WHEN ? = 1 THEN ? ELSE skipped_until END,
                    status = COALESCE(?, status),
                    updated_at = ?
                 WHERE id = ? AND next_bill_date = COALESCE(?, next_bill_date)
                   AND chat_id = COALESCE(?, chat_id)",
                vec![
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
                    opt_date_value(patch.next_bill_date),
                    SqlValue::Int(bool_to_i64(patch.skipped_until.is_some())),
                    opt_date_value(patch.skipped_until.flatten()),
                    opt_str_value(patch.status.map(plan_status_to_str)),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(plan_id.to_owned()),
                    opt_date_value(patch.only_if_next_bill_is),
                    opt_str_value(proxy_chat_id.as_deref()),
                ],
            )
            .require_affected(),
        );

        let is_changed = self.exec.batch(&statements).await?.last() == Some(&1);
        if !is_changed && patch.only_if_next_bill_is.is_none() && proxy_chat_id.is_none() {
            return Err(StorageError::NotFound);
        }
        Ok(is_changed)
    }

    /// Moves `next_bill_date` from `expected` to `new_date`, returning `Ok(false)` without writing
    /// when another tap or tick has already changed it. Charges made by hand move along.
    pub async fn move_next_bill_date(
        &self,
        plan_id: &str,
        expected: CivilDate,
        new_date: CivilDate,
        now_iso: &str,
    ) -> Result<bool, StorageError> {
        let counts = self
            .exec
            .batch(&[
                carry_hand_charges(plan_id, Some(expected), new_date),
                SqlStatement::new(
                    "UPDATE plans SET next_bill_date = ?, updated_at = ?
                     WHERE id = ? AND next_bill_date = ?",
                    vec![
                        SqlValue::Text(new_date.to_string()),
                        SqlValue::Text(now_iso.to_owned()),
                        SqlValue::Text(plan_id.to_owned()),
                        SqlValue::Text(expected.to_string()),
                    ],
                )
                .require_affected(),
            ])
            .await?;
        Ok(counts.last() == Some(&1))
    }

    /// Lists every `YYYY-MM` cycle key already billed for a plan.
    pub async fn list_billed_cycle_keys(
        &self,
        plan_id: &str,
    ) -> Result<BTreeSet<String>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT cycle_key FROM billing_cycles WHERE plan_id = ?",
                &[SqlValue::Text(plan_id.to_owned())],
            )
            .await?;
        rows.iter()
            .map(|row| row.get_str(0).map(str::to_owned))
            .collect()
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
}
