#![forbid(unsafe_code)]

use storage::{SqlExecutor, SqlRow, SqlStatement, SqlValue, StorageError};
use worker::{Error as WorkerError, SqlStorage, SqlStorageValue, Storage};

const ROLLBACK_SENTINEL: &str = "__cenvy_rollback";

/// Cloudflare Durable Object SQLite implementation of [`SqlExecutor`].
pub struct DoSqlExecutor {
    storage: Storage,
}

impl DoSqlExecutor {
    pub fn new(storage: Storage) -> Self {
        Self { storage }
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }
}

impl SqlExecutor for DoSqlExecutor {
    async fn query_all(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StorageError> {
        let sql_api = self.storage.sql();
        let cursor = sql_api
            .exec(sql, to_bindings(params))
            .map_err(map_sql_err)?;
        let mut rows = Vec::new();
        for row in cursor.raw() {
            let vals = row.map_err(map_sql_err)?;
            rows.push(to_sql_row(vals)?);
        }
        Ok(rows)
    }

    async fn query_one(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> Result<Option<SqlRow>, StorageError> {
        let sql_api = self.storage.sql();
        let cursor = sql_api
            .exec(sql, to_bindings(params))
            .map_err(map_sql_err)?;
        let mut iter = cursor.raw();
        match iter.next() {
            Some(row) => {
                let vals = row.map_err(map_sql_err)?;
                for rest in iter {
                    let _ = rest.map_err(map_sql_err)?;
                }
                Ok(Some(to_sql_row(vals)?))
            }
            None => Ok(None),
        }
    }

    async fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<u64, StorageError> {
        // Single-statement SQLite execution is atomic and synchronous in a Durable Object.
        let sql_api = self.storage.sql();
        exec_and_count(&sql_api, sql, params)
    }

    async fn batch(&self, statements: &[SqlStatement]) -> Result<Vec<u64>, StorageError> {
        if statements.is_empty() {
            return Ok(Vec::new());
        }
        let sql_api = self.storage.sql();
        let mut rolled_back_counts: Option<Vec<u64>> = None;
        let mut captured_err: Option<StorageError> = None;
        let result = self.storage.transaction_sync(|| {
            let mut counts = Vec::with_capacity(statements.len());
            for stmt in statements {
                let affected = match exec_and_count(&sql_api, &stmt.sql, &stmt.params) {
                    Ok(n) => n,
                    Err(err) => {
                        captured_err = Some(err);
                        return Err(WorkerError::RustError(ROLLBACK_SENTINEL.to_owned()));
                    }
                };
                counts.push(affected);
                if stmt.require_affected && affected == 0 {
                    rolled_back_counts = Some(counts);
                    return Err(WorkerError::RustError(ROLLBACK_SENTINEL.to_owned()));
                }
            }
            Ok(counts)
        });

        match result {
            Ok(counts) => Ok(counts),
            Err(_) if rolled_back_counts.is_some() => Ok(rolled_back_counts.unwrap_or_default()),
            Err(_) if captured_err.is_some() => {
                Err(captured_err.unwrap_or_else(|| StorageError::Database("batch failed".into())))
            }
            Err(err) => Err(map_sql_err(err)),
        }
    }
}

/// Runs one statement to completion and returns exact SQLite `changes()` for DML statements
/// (matching `rusqlite::Statement::execute` rather than Cloudflare's index-inclusive `rows_written`).
fn exec_and_count(
    sql_api: &SqlStorage,
    sql: &str,
    params: &[SqlValue],
) -> Result<u64, StorageError> {
    let cursor = sql_api
        .exec(sql, to_bindings(params))
        .map_err(map_sql_err)?;
    for row in cursor.raw() {
        let _ = row.map_err(map_sql_err)?;
    }

    if cursor.rows_written() == 0 || !is_dml(sql) {
        return Ok(0);
    }

    let changes_cursor = sql_api
        .exec("SELECT changes()", None)
        .map_err(map_sql_err)?;
    let mut iter = changes_cursor.raw();
    let first = iter.next().transpose().map_err(map_sql_err)?;
    for rest in iter {
        let _ = rest.map_err(map_sql_err)?;
    }
    match first.and_then(|mut cols| cols.drain(..).next()) {
        Some(SqlStorageValue::Integer(n)) if n >= 0 => Ok(n as u64),
        _ => Ok(0),
    }
}

/// Strips leading whitespace and SQL line/block comments before inspecting the first keyword.
fn is_dml(mut sql: &str) -> bool {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            sql = rest.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(rest) = sql.strip_prefix("/*") {
            sql = rest.split_once("*/").map_or("", |(_, after)| after);
        } else {
            break;
        }
    }
    let word = sql
        .split(|c: char| c.is_ascii_whitespace() || c == '(')
        .next()
        .unwrap_or_default();
    word.eq_ignore_ascii_case("INSERT")
        || word.eq_ignore_ascii_case("UPDATE")
        || word.eq_ignore_ascii_case("DELETE")
        || word.eq_ignore_ascii_case("REPLACE")
        || word.eq_ignore_ascii_case("WITH")
}

pub(crate) fn to_bindings(params: &[SqlValue]) -> Option<Vec<SqlStorageValue>> {
    if params.is_empty() {
        return None;
    }
    Some(
        params
            .iter()
            .map(|v| match v {
                SqlValue::Null => SqlStorageValue::Null,
                SqlValue::Int(n) => SqlStorageValue::Integer(*n),
                SqlValue::Text(s) => SqlStorageValue::String(s.clone()),
            })
            .collect(),
    )
}

fn to_sql_row(vals: Vec<SqlStorageValue>) -> Result<SqlRow, StorageError> {
    let mut cols = Vec::with_capacity(vals.len());
    for (idx, v) in vals.into_iter().enumerate() {
        let converted = match v {
            SqlStorageValue::Null => SqlValue::Null,
            SqlStorageValue::Integer(n) => SqlValue::Int(n),
            SqlStorageValue::Boolean(b) => SqlValue::Int(i64::from(b)),
            SqlStorageValue::String(s) => SqlValue::Text(s),
            SqlStorageValue::Float(f) => {
                return Err(StorageError::InvalidData(format!(
                    "unsupported REAL column {idx} ({f})"
                )));
            }
            SqlStorageValue::Blob(b) => {
                return Err(StorageError::InvalidData(format!(
                    "unsupported BLOB column {idx} ({} bytes)",
                    b.len()
                )));
            }
        };
        cols.push(converted);
    }
    Ok(SqlRow::new(cols))
}

pub(crate) fn map_sql_err(err: WorkerError) -> StorageError {
    let msg = err.to_string();
    if msg.contains("UNIQUE constraint failed") || msg.contains("PRIMARY KEY constraint failed") {
        StorageError::UniqueViolation
    } else {
        StorageError::Database(msg)
    }
}
