#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use storage::ProxyCipher;
use worker::{Error as WorkerError, SqlStorageValue, Storage};

/// Tables imported in foreign-key-safe parent-before-child order.
const IMPORT_TABLES: [&str; 12] = [
    "users",
    "plans",
    "plan_members",
    "billing_cycles",
    "ledger_entries",
    "payment_claims",
    "reminder_logs",
    "outbox_messages",
    "setup_sessions",
    "activity_logs",
    "group_presence",
    "idempotency_keys",
];

#[derive(Debug, Deserialize)]
pub struct TableSnapshot {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
pub struct DbSnapshot {
    pub tables: BTreeMap<String, TableSnapshot>,
}

#[derive(Debug, Serialize)]
pub struct ImportSummary {
    pub ok: bool,
    pub imported: BTreeMap<String, usize>,
}

/// Atomically replaces all Cenvy tables with a JSON snapshot exported from a local `cenvy.db`,
/// verifying `cipher` can decrypt imported PayNow proxies before committing.
pub fn import_snapshot(
    storage: &Storage,
    cipher: &ProxyCipher,
    snapshot: &DbSnapshot,
) -> Result<ImportSummary, String> {
    if snapshot.tables.is_empty() {
        return Err("snapshot must contain at least one table".to_owned());
    }
    for table_name in snapshot.tables.keys() {
        if !IMPORT_TABLES.contains(&table_name.as_str()) {
            return Err(format!("unknown table in snapshot: {table_name}"));
        }
    }

    let sql = storage.sql();
    let imported = storage
        .transaction_sync(|| {
            // Clear existing tables child-before-parent so re-imports never leave stale/orphaned rows.
            for table in IMPORT_TABLES.iter().rev() {
                let cursor = sql.exec(&format!("DELETE FROM \"{table}\""), None)?;
                for r in cursor.raw() {
                    let _ = r?;
                }
            }

            let mut counts = BTreeMap::new();
            for table in IMPORT_TABLES {
                let Some(data) = snapshot.tables.get(table) else {
                    continue;
                };
                if data.rows.is_empty() {
                    counts.insert(table.to_owned(), 0);
                    continue;
                }
                let allowed_cols = table_columns(&sql, table)?;
                if data.columns.is_empty() || !data.columns.iter().all(|c| allowed_cols.contains(c))
                {
                    return Err(WorkerError::RustError(format!(
                        "invalid column list for table {table}"
                    )));
                }
                let cols_sql = data
                    .columns
                    .iter()
                    .map(|c| format!("\"{c}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                let placeholders = vec!["?"; data.columns.len()].join(", ");
                let stmt = format!("INSERT INTO \"{table}\" ({cols_sql}) VALUES ({placeholders})");

                let mut inserted = 0usize;
                for row in &data.rows {
                    if row.len() != data.columns.len() {
                        return Err(WorkerError::RustError(format!(
                            "row column count mismatch in table {table}"
                        )));
                    }
                    let bindings: Vec<SqlStorageValue> = row
                        .iter()
                        .map(json_to_sql_value)
                        .collect::<Result<_, _>>()
                        .map_err(WorkerError::RustError)?;
                    let cursor = sql.exec(&stmt, Some(bindings))?;
                    for r in cursor.raw() {
                        let _ = r?;
                    }
                    inserted += 1;
                }
                counts.insert(table.to_owned(), inserted);
            }

            // Verify PROXY_ENCRYPTION_KEY_B64 decrypts stored plans before committing (matches
            // CenvyRepository::check_encryption_key: oldest 50 + newest 50 non-redacted rows).
            for order in ["ASC", "DESC"] {
                let check = sql.exec(
                    &format!(
                        "SELECT chat_id, paynow_proxy_enc FROM plans
                             WHERE paynow_proxy_enc != ''
                             ORDER BY created_at {order}, id {order} LIMIT 50"
                    ),
                    None,
                )?;
                let mut checked = 0usize;
                for row in check.raw() {
                    let cols = row?;
                    if let (
                        Some(SqlStorageValue::String(chat_id)),
                        Some(SqlStorageValue::String(enc)),
                    ) = (cols.first(), cols.get(1))
                    {
                        cipher.decrypt(enc, chat_id).map_err(|_| {
                            WorkerError::RustError(
                                "PROXY_ENCRYPTION_KEY_B64 cannot decrypt imported plans".to_owned(),
                            )
                        })?;
                    }
                    checked += 1;
                }
                if checked < 50 {
                    break;
                }
            }

            Ok(counts)
        })
        .map_err(|e| e.to_string())?;

    Ok(ImportSummary { ok: true, imported })
}

fn table_columns(sql: &worker::SqlStorage, table: &str) -> worker::Result<BTreeSet<String>> {
    let cursor = sql.exec(&format!("PRAGMA table_info(\"{table}\")"), None)?;
    let mut cols = BTreeSet::new();
    for row in cursor.raw() {
        let vals = row?;
        if let Some(SqlStorageValue::String(name)) = vals.get(1) {
            cols.insert(name.clone());
        }
    }
    Ok(cols)
}

fn json_to_sql_value(v: &Value) -> Result<SqlStorageValue, String> {
    match v {
        Value::Null => Ok(SqlStorageValue::Null),
        Value::Bool(b) => Ok(SqlStorageValue::Integer(i64::from(*b))),
        Value::Number(n) => n
            .as_i64()
            .map(SqlStorageValue::Integer)
            .ok_or_else(|| format!("unsupported non-integer number in snapshot: {n}")),
        Value::String(s) => Ok(SqlStorageValue::String(s.clone())),
        other => Err(format!("unsupported JSON value in snapshot: {other}")),
    }
}
