use std::borrow::Cow;
use std::future::Future;

use crate::error::StorageError;

/// A parameter or column value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlValue {
    Null,
    Int(i64),
    Text(String),
}

/// A single result row returned by [`SqlExecutor::query_all`] or [`SqlExecutor::query_one`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlRow(Vec<SqlValue>);

impl SqlRow {
    /// Creates a row from an ordered list of column values.
    pub fn new(cols: Vec<SqlValue>) -> Self {
        Self(cols)
    }

    /// Returns the number of columns in this row.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if this row has no columns.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn col(&self, idx: usize) -> Result<&SqlValue, StorageError> {
        self.0.get(idx).ok_or_else(|| {
            StorageError::InvalidData(format!(
                "column index {idx} out of bounds (len {})",
                self.0.len()
            ))
        })
    }

    /// Returns a required text column at `idx`.
    pub fn get_str(&self, idx: usize) -> Result<&str, StorageError> {
        match self.col(idx)? {
            SqlValue::Text(s) => Ok(s.as_str()),
            other => Err(StorageError::InvalidData(format!(
                "expected TEXT at column {idx}, got {}",
                sql_value_kind(other)
            ))),
        }
    }

    /// Returns an optional text column at `idx`.
    pub fn get_opt_str(&self, idx: usize) -> Result<Option<&str>, StorageError> {
        match self.col(idx)? {
            SqlValue::Null => Ok(None),
            SqlValue::Text(s) => Ok(Some(s.as_str())),
            other => Err(StorageError::InvalidData(format!(
                "expected NULL or TEXT at column {idx}, got {}",
                sql_value_kind(other)
            ))),
        }
    }

    /// Returns a required integer column at `idx`.
    pub fn get_i64(&self, idx: usize) -> Result<i64, StorageError> {
        match self.col(idx)? {
            SqlValue::Int(v) => Ok(*v),
            other => Err(StorageError::InvalidData(format!(
                "expected INT at column {idx}, got {}",
                sql_value_kind(other)
            ))),
        }
    }

    /// Returns an optional integer column at `idx`.
    pub fn get_opt_i64(&self, idx: usize) -> Result<Option<i64>, StorageError> {
        match self.col(idx)? {
            SqlValue::Null => Ok(None),
            SqlValue::Int(v) => Ok(Some(*v)),
            other => Err(StorageError::InvalidData(format!(
                "expected NULL or INT at column {idx}, got {}",
                sql_value_kind(other)
            ))),
        }
    }
}

fn sql_value_kind(v: &SqlValue) -> &'static str {
    match v {
        SqlValue::Null => "NULL",
        SqlValue::Int(_) => "INT",
        SqlValue::Text(_) => "TEXT",
    }
}

/// Parameterized SQL statement used in [`SqlExecutor::batch`].
#[derive(Debug, Clone)]
pub struct SqlStatement {
    pub sql: Cow<'static, str>,
    pub params: Vec<SqlValue>,
    /// When `true`, a batch aborts and rolls back if this statement affects `0` rows.
    pub require_affected: bool,
}

impl SqlStatement {
    /// Creates a parameterized statement for batch execution.
    pub fn new(sql: impl Into<Cow<'static, str>>, params: Vec<SqlValue>) -> Self {
        Self {
            sql: sql.into(),
            params,
            require_affected: false,
        }
    }

    /// Marks this statement as a transaction guard: if it affects `0` rows, the batch rolls back.
    pub fn require_affected(mut self) -> Self {
        self.require_affected = true;
        self
    }
}

/// Requires `Send` on native multi-threaded targets, and is unconstrained on single-threaded WASM.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSend: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + ?Sized> MaybeSend for T {}

/// Requires `Send` on native multi-threaded targets, and is unconstrained on single-threaded WASM.
#[cfg(target_arch = "wasm32")]
pub trait MaybeSend {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSend for T {}

/// Requires `Sync` on native multi-threaded targets, and is unconstrained on single-threaded WASM.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSync: Sync {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Sync + ?Sized> MaybeSync for T {}

/// Requires `Sync` on native multi-threaded targets, and is unconstrained on single-threaded WASM.
#[cfg(target_arch = "wasm32")]
pub trait MaybeSync {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSync for T {}

/// Runs SQL statements. Everything that needs the database goes through this.
pub trait SqlExecutor: MaybeSend + MaybeSync {
    /// Executes a query and returns all matching rows.
    fn query_all(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<Vec<SqlRow>, StorageError>> + MaybeSend;

    /// Executes a query and returns the first row, if any.
    fn query_one(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<Option<SqlRow>, StorageError>> + MaybeSend;

    /// Executes a mutating statement and returns the affected row count.
    fn execute(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<u64, StorageError>> + MaybeSend;

    /// Executes all statements atomically inside a single transaction and returns
    /// the per-statement affected row counts.
    fn batch(
        &self,
        statements: &[SqlStatement],
    ) -> impl Future<Output = Result<Vec<u64>, StorageError>> + MaybeSend;
}
