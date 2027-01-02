#![forbid(unsafe_code)]

mod crypto;
mod error;
mod executor;
mod migrations;
mod repository;
mod sqlite;

pub use crypto::ProxyCipher;
pub use error::StorageError;
pub use executor::{SqlExecutor, SqlRow, SqlStatement, SqlValue};
pub use migrations::{INITIAL_MIGRATION_SQL, run_migrations};
pub use repository::{
    ActivityLogInput, ActivityLogRecord, BillingCycleRecord, CenvyRepository, ChatLedgerExport,
    CreatePlanInput, ERASED_NAME, ExportedLedgerRow, ForgetResult, GroupPeople, GroupPresence,
    MAX_ACTIVITY_LOGS_PER_PLAN, OutboxMessageRecord, OutboxOutcome, PlanPatch, PlanRecord,
    QueuedMessage, RecordCycleInput, RecordCycleOutcome, ReminderLogEntry, SetupSessionRecord,
    UserRecord,
};
pub use sqlite::SqliteExecutor;
