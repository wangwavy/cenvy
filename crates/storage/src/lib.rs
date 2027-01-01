#![forbid(unsafe_code)]

mod crypto;
mod error;
mod executor;
mod migrations;
#[cfg(feature = "sqlite")]
mod sqlite;

pub use crypto::ProxyCipher;
pub use error::StorageError;
pub use executor::{SqlExecutor, SqlRow, SqlStatement, SqlValue};
pub use migrations::{INITIAL_MIGRATION_STATEMENTS, run_migrations};
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteExecutor;
