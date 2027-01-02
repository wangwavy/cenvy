//! The people in a plan.

use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{CivilDate, MemberStatus, PlanMember};

use super::CenvyRepository;
use super::rows::{
    member_status_to_str, normalize_non_empty, opt_str_value, parse_plan_member_row,
};
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlValue};

impl<E: SqlExecutor> CenvyRepository<E> {
    /// Enrolls a member in a plan or updates their participation status while preserving snooze state.
    /// Someone the host had removed is welcome again after this.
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
                     removed_by_host = CASE WHEN excluded.status = 'removed'
                                            THEN removed_by_host ELSE 0 END,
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

    /// Takes someone out of a plan on the host's word. They can't join again by themselves.
    pub async fn remove_member_by_host(
        &self,
        plan_id: &str,
        user_id: &str,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "UPDATE plan_members SET status = 'removed', removed_by_host = 1, updated_at = ?
                 WHERE plan_id = ? AND user_id = ?",
                &[
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(plan_id.to_owned()),
                    SqlValue::Text(user_id.to_owned()),
                ],
            )
            .await?;
        Ok(())
    }

    /// Lists the plans whose host removed this person.
    pub async fn list_plans_closed_to(
        &self,
        user_id: &str,
    ) -> Result<BTreeSet<String>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT plan_id FROM plan_members
                 WHERE user_id = ? AND status = 'removed' AND removed_by_host = 1",
                &[SqlValue::Text(user_id.to_owned())],
            )
            .await?;
        rows.iter()
            .map(|row| row.get_str(0).map(str::to_owned))
            .collect()
    }

    /// Sets the SGT date until which reminders are snoozed for a member.
    ///
    /// Paused members, and people who left while owing money, get reminders too, so they can snooze
    /// them. Returns `Ok(false)` for anyone else.
    pub async fn set_member_snooze(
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
                 WHERE plan_id = ? AND user_id = ? AND (
                     status != 'removed'
                     OR (SELECT COALESCE(SUM(CASE
                             WHEN kind IN ('payment_confirmed', 'credit_prepay') THEN -amount_cents
                             ELSE amount_cents END), 0)
                         FROM ledger_entries
                         WHERE ledger_entries.plan_id = plan_members.plan_id
                           AND member_user_id = plan_members.user_id) > 0
                 )",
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
}
