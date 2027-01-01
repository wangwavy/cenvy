#![forbid(unsafe_code)]

mod crypto;
mod error;
mod executor;
mod migrations;
mod repository;
#[cfg(feature = "sqlite")]
mod sqlite;

pub use crypto::ProxyCipher;
pub use error::StorageError;
pub use executor::{SqlExecutor, SqlRow, SqlStatement, SqlValue};
pub use migrations::{INITIAL_MIGRATION_SQL, INITIAL_MIGRATION_STATEMENTS, run_migrations};
pub use repository::{
    BillingCycleRecord, CenvyRepository, ChatLedgerExport, CreatePlanInput, ExportedLedgerRow,
    ForgetResult, OutboxMessageRecord, OutboxOutcome, PlanPatch, PlanRecord, RecordCycleInput,
    SetupSessionRecord, UserRecord,
};
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteExecutor;
