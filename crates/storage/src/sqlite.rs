use std::path::Path;
use std::sync::{Mutex, PoisonError};

use rusqlite::types::{Assign, Null, ValueRef};
use rusqlite::{Connection, ErrorCode, Row, ToSql, TransactionBehavior, ffi, params_from_iter};

use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlRow, SqlStatement, SqlValue};

/// Enough to keep every statement this crate uses, so none is parsed twice.
const CACHED_STATEMENTS: usize = 128;

/// Bundled SQLite implementation of [`SqlExecutor`].
#[derive(Debug)]
pub struct SqliteExecutor {
    conn: Mutex<Connection>,
}

impl SqliteExecutor {
    /// Opens an isolated in-memory SQLite database with foreign keys enabled.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory().map_err(map_sqlite_err)?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;")
            .map_err(map_sqlite_err)?;
        Ok(Self::with_connection(conn))
    }

    /// Opens or creates a file-backed SQLite database configured with WAL mode and busy timeout.
    ///
    /// On Unix, a new file is readable by its owner only, because it holds names and balances.
    pub fn open_file(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
            // Create with 0o600 if missing, and tighten permissions on an existing file.
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path.as_ref());
            let _ = std::fs::set_permissions(path.as_ref(), std::fs::Permissions::from_mode(0o600));
        }
        let conn = Connection::open(path).map_err(map_sqlite_err)?;
        // Set busy_timeout first so switching to WAL waits instead of failing with SQLITE_BUSY.
        // With `secure_delete`, an erased name is overwritten in the file and not only unlinked.
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;
             PRAGMA secure_delete = ON;",
        )
        .map_err(map_sqlite_err)?;
        Ok(Self::with_connection(conn))
    }

    fn with_connection(conn: Connection) -> Self {
        conn.set_prepared_statement_cache_capacity(CACHED_STATEMENTS);
        Self {
            conn: Mutex::new(conn),
        }
    }

    fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StorageError> {
        // A panic while the lock was held has rolled its transaction back, so the connection is
        // still good.
        Ok(self.conn.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl SqlExecutor for SqliteExecutor {
    async fn query_all(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StorageError> {
        let conn = self.lock_conn()?;
        query_rows_sync(&conn, sql, params)
    }

    async fn query_one(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> Result<Option<SqlRow>, StorageError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(sql).map_err(map_sqlite_err)?;
        let col_count = stmt.column_count();
        let mut rows = stmt
            .query(params_from_iter(params.iter().map(SqlParam)))
            .map_err(map_sqlite_err)?;
        match rows.next().map_err(map_sqlite_err)? {
            Some(row) => Ok(Some(row_to_sql_row(row, col_count)?)),
            None => Ok(None),
        }
    }

    async fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<u64, StorageError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(sql).map_err(map_sqlite_err)?;
        let affected = stmt
            .execute(params_from_iter(params.iter().map(SqlParam)))
            .map_err(map_sqlite_err)?;
        Ok(affected as u64)
    }

    async fn batch(&self, statements: &[SqlStatement]) -> Result<Vec<u64>, StorageError> {
        if statements.is_empty() {
            return Ok(Vec::new());
        }

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)?;

        let mut counts = Vec::with_capacity(statements.len());
        for stmt in statements {
            let mut cached = tx.prepare_cached(&stmt.sql).map_err(map_sqlite_err)?;
            let affected = cached
                .execute(params_from_iter(stmt.params.iter().map(SqlParam)))
                .map_err(map_sqlite_err)?;
            counts.push(affected as u64);
            if stmt.require_affected && affected == 0 {
                // Dropping `tx` without commit rolls back the whole batch.
                return Ok(counts);
            }
        }

        tx.commit().map_err(map_sqlite_err)?;
        Ok(counts)
    }
}

struct SqlParam<'a>(&'a SqlValue);

impl ToSql for SqlParam<'_> {
    fn to_sql(&self, target: Assign<'_>) -> rusqlite::Result<()> {
        match self.0 {
            SqlValue::Null => Null.to_sql(target),
            SqlValue::Int(number) => number.to_sql(target),
            SqlValue::Text(text) => text.to_sql(target),
        }
    }
}

fn query_rows_sync(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<Vec<SqlRow>, StorageError> {
    let mut stmt = conn.prepare_cached(sql).map_err(map_sqlite_err)?;
    let col_count = stmt.column_count();
    let mut rows = stmt
        .query(params_from_iter(params.iter().map(SqlParam)))
        .map_err(map_sqlite_err)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map_sqlite_err)? {
        out.push(row_to_sql_row(row, col_count)?);
    }
    Ok(out)
}

fn row_to_sql_row(row: &Row<'_>, col_count: usize) -> Result<SqlRow, StorageError> {
    let mut cols = Vec::with_capacity(col_count);
    for idx in 0..col_count {
        let val = match row.get_ref(idx).map_err(map_sqlite_err)? {
            ValueRef::Null => SqlValue::Null,
            ValueRef::Integer(n) => SqlValue::Int(n),
            ValueRef::Text(bytes) => {
                let s = std::str::from_utf8(bytes).map_err(|err| {
                    StorageError::InvalidData(format!("non-utf8 text column {idx}: {err}"))
                })?;
                SqlValue::Text(s.to_owned())
            }
            ValueRef::Real(_) => {
                return Err(StorageError::InvalidData(format!(
                    "unsupported REAL column {idx}"
                )));
            }
            ValueRef::Blob(b) => {
                return Err(StorageError::InvalidData(format!(
                    "unsupported BLOB column {idx} ({} bytes)",
                    b.len()
                )));
            }
        };
        cols.push(val);
    }
    Ok(SqlRow::new(cols))
}

fn map_sqlite_err(err: rusqlite::Error) -> StorageError {
    match &err {
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if ffi_err.code == ErrorCode::ConstraintViolation
                && matches!(
                    ffi_err.extended_code.get(),
                    ffi::SQLITE_CONSTRAINT_UNIQUE | ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                ) =>
        {
            StorageError::UniqueViolation
        }
        _ => StorageError::Database(err.to_string()),
    }
}
