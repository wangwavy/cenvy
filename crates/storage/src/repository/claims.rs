//! Payments that members say they made, until the host confirms them.

use ledger_core::{ClaimStatus, LedgerEntry, PaymentClaim};

use super::bills::{ledger_entry_insert_params, validate_ledger_entry};
use super::rows::{claim_status_to_str, opt_str_value, parse_claim_row, u64_to_i64};
use super::{CenvyRepository, SELECT_CLAIM_COLUMNS};
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement, SqlValue};

impl<E: SqlExecutor> CenvyRepository<E> {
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

    /// Replaces a waiting claim with a larger one from the same member, who has paid some more.
    /// Returns `Ok(false)` if the old one was no longer waiting, in which case nothing is saved.
    pub async fn replace_pending_claim(
        &self,
        old: &PaymentClaim,
        new: &PaymentClaim,
    ) -> Result<bool, StorageError> {
        if new.status != ClaimStatus::Pending {
            return Err(StorageError::InvalidData(
                "replace_pending_claim requires Pending status".into(),
            ));
        }
        if new.amount_cents == 0 {
            return Err(StorageError::InvalidData(
                "claim amount_cents must be greater than zero".into(),
            ));
        }
        let amount_cents = u64_to_i64(new.amount_cents, "amount_cents")?;
        let counts = self
            .exec
            .batch(&[
                SqlStatement::new(
                    "UPDATE payment_claims
                     SET status = 'cancelled', reviewed_by = member_user_id, reviewed_at = ?
                     WHERE id = ? AND status = 'pending'",
                    vec![
                        SqlValue::Text(new.created_at.clone()),
                        SqlValue::Text(old.id.clone()),
                    ],
                )
                .require_affected(),
                SqlStatement::new(
                    "INSERT INTO payment_claims (
                        id, plan_id, member_user_id, amount_cents, proof_file_id, status, created_at
                     )
                     SELECT ?, plan_id, member_user_id, ?, proof_file_id, 'pending', ?
                     FROM payment_claims
                     WHERE id = ?",
                    vec![
                        SqlValue::Text(new.id.clone()),
                        SqlValue::Int(amount_cents),
                        SqlValue::Text(new.created_at.clone()),
                        SqlValue::Text(old.id.clone()),
                    ],
                ),
            ])
            .await;
        match counts {
            Ok(counts) => Ok(counts == [1, 1]),
            // Another tap in the same second was first.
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

    /// Counts all pending payment claims across `plan_ids` in a single `json_each(?)` query.
    pub async fn count_pending_claims_for_plans(
        &self,
        plan_ids: &[&str],
    ) -> Result<usize, StorageError> {
        if plan_ids.is_empty() {
            return Ok(0);
        }
        let row = if let [single] = plan_ids {
            self.exec
                .query_one(
                    "SELECT COUNT(*) FROM payment_claims
                     WHERE status = 'pending' AND plan_id = ?",
                    &[SqlValue::Text((*single).to_owned())],
                )
                .await?
        } else {
            let ids_json = serde_json::to_string(plan_ids).map_err(|err| {
                StorageError::InvalidData(format!("failed to serialize plan_ids: {err}"))
            })?;
            self.exec
                .query_one(
                    "SELECT COUNT(*) FROM payment_claims
                     WHERE status = 'pending'
                       AND plan_id IN (SELECT value FROM json_each(?))",
                    &[SqlValue::Text(ids_json)],
                )
                .await?
        };
        let Some(row) = row else {
            return Ok(0);
        };
        let count = row.get_i64(0)?;
        usize::try_from(count)
            .map_err(|_| StorageError::InvalidData(format!("invalid pending claim count: {count}")))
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
        validate_ledger_entry(entry)?;

        let statements = [
            SqlStatement::new(update_sql, update_params).require_affected(),
            SqlStatement::new(
                super::INSERT_LEDGER_ENTRY_SQL,
                ledger_entry_insert_params(entry),
            ),
        ];

        let counts = self.exec.batch(&statements).await?;
        Ok(counts == [1, 1])
    }
}
