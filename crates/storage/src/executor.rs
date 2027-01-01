use std::future::Future;

use crate::error::StorageError;

/// Typed parameter and column value supported across SQLite and D1 executors.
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
                "expected TEXT at column {idx}, got {other:?}"
            ))),
        }
    }

    /// Returns an optional text column at `idx`.
    pub fn get_opt_str(&self, idx: usize) -> Result<Option<&str>, StorageError> {
        match self.col(idx)? {
            SqlValue::Null => Ok(None),
            SqlValue::Text(s) => Ok(Some(s.as_str())),
            other => Err(StorageError::InvalidData(format!(
                "expected NULL or TEXT at column {idx}, got {other:?}"
            ))),
        }
    }

    /// Returns a required integer column at `idx`.
    pub fn get_i64(&self, idx: usize) -> Result<i64, StorageError> {
        match self.col(idx)? {
            SqlValue::Int(v) => Ok(*v),
            other => Err(StorageError::InvalidData(format!(
                "expected INT at column {idx}, got {other:?}"
            ))),
        }
    }

    /// Returns an optional integer column at `idx`.
    pub fn get_opt_i64(&self, idx: usize) -> Result<Option<i64>, StorageError> {
        match self.col(idx)? {
            SqlValue::Null => Ok(None),
            SqlValue::Int(v) => Ok(Some(*v)),
            other => Err(StorageError::InvalidData(format!(
                "expected NULL or INT at column {idx}, got {other:?}"
            ))),
        }
    }
}

/// Parameterized SQL statement used in [`SqlExecutor::batch`].
#[derive(Debug, Clone)]
pub struct SqlStatement {
    pub sql: &'static str,
    pub params: Vec<SqlValue>,
}

impl SqlStatement {
    /// Creates a parameterized statement for batch execution.
    pub fn new(sql: &'static str, params: Vec<SqlValue>) -> Self {
        Self { sql, params }
    }
}

/// Backend-agnostic async SQL execution trait implemented by SQLite and future D1 adapters.
#[cfg(not(target_arch = "wasm32"))]
pub trait SqlExecutor: Send + Sync {
    /// Executes a query and returns all matching rows.
    fn query_all(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<Vec<SqlRow>, StorageError>> + Send;

    /// Executes a query and returns the first row, if any.
    fn query_one(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<Option<SqlRow>, StorageError>> + Send;

    /// Executes a mutating statement and returns the affected row count.
    fn execute(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<u64, StorageError>> + Send;

    /// Executes all statements atomically inside a single transaction and returns
    /// the per-statement affected row counts.
    fn batch(
        &self,
        statements: &[SqlStatement],
    ) -> impl Future<Output = Result<Vec<u64>, StorageError>> + Send;
}

/// Backend-agnostic async SQL execution trait for single-threaded `wasm32` targets
/// (such as Cloudflare Workers D1).
#[cfg(target_arch = "wasm32")]
pub trait SqlExecutor {
    /// Executes a query and returns all matching rows.
    fn query_all(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<Vec<SqlRow>, StorageError>>;

    /// Executes a query and returns the first row, if any.
    fn query_one(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<Option<SqlRow>, StorageError>>;

    /// Executes a mutating statement and returns the affected row count.
    fn execute(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> impl Future<Output = Result<u64, StorageError>>;

    /// Executes all statements atomically inside a single transaction and returns
    /// the per-statement affected row counts.
    fn batch(
        &self,
        statements: &[SqlStatement],
    ) -> impl Future<Output = Result<Vec<u64>, StorageError>>;
}
