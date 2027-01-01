use std::collections::BTreeSet;

use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement};

/// Full raw SQL contents of `migrations/0001_initial.sql`.
pub const INITIAL_MIGRATION_SQL: &str = include_str!("../migrations/0001_initial.sql");

/// Idempotent DDL statements from `migrations/0001_initial.sql`.
pub const INITIAL_MIGRATION_STATEMENTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS users (
    telegram_user_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    username TEXT,
    dm_enabled INTEGER NOT NULL DEFAULT 0,
    privacy_accepted_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
)",
    "CREATE TABLE IF NOT EXISTS plans (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL,
    name TEXT NOT NULL,
    host_user_id TEXT NOT NULL,
    paynow_proxy_type TEXT NOT NULL CHECK(paynow_proxy_type IN ('mobile','uen')),
    paynow_proxy_enc TEXT NOT NULL,
    paynow_proxy_mask TEXT NOT NULL,
    total_cents INTEGER NOT NULL CHECK(total_cents > 0),
    cadence TEXT NOT NULL,
    anchor_day INTEGER NOT NULL CHECK(anchor_day BETWEEN 1 AND 31),
    rounding_mode TEXT NOT NULL,
    host_participates INTEGER NOT NULL DEFAULT 1,
    reminder_days_json TEXT NOT NULL,
    next_bill_date TEXT NOT NULL,
    cycle_count INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'active',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
)",
    "CREATE TABLE IF NOT EXISTS plan_members (
    plan_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','paused','removed')),
    snoozed_until TEXT,
    joined_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (plan_id, user_id)
)",
    "CREATE TABLE IF NOT EXISTS billing_cycles (
    id TEXT PRIMARY KEY,
    plan_id TEXT NOT NULL,
    cycle_key TEXT NOT NULL,
    due_date TEXT NOT NULL,
    total_cents INTEGER NOT NULL,
    cycle_index INTEGER NOT NULL,
    summary_message_id INTEGER,
    created_at TEXT NOT NULL,
    UNIQUE(plan_id, cycle_key)
)",
    "CREATE TABLE IF NOT EXISTS ledger_entries (
    id TEXT PRIMARY KEY,
    plan_id TEXT NOT NULL,
    cycle_id TEXT,
    member_user_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('debit','payment_confirmed','credit_prepay','adjustment','one_off_debit')),
    amount_cents INTEGER NOT NULL,
    note TEXT,
    actor_user_id TEXT NOT NULL,
    created_at TEXT NOT NULL
)",
    "CREATE TABLE IF NOT EXISTS payment_claims (
    id TEXT PRIMARY KEY,
    plan_id TEXT NOT NULL,
    member_user_id TEXT NOT NULL,
    amount_cents INTEGER NOT NULL CHECK(amount_cents > 0),
    proof_file_id TEXT,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','confirmed','rejected','cancelled')),
    reviewed_by TEXT,
    created_at TEXT NOT NULL,
    reviewed_at TEXT
)",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_claims_one_pending
    ON payment_claims(plan_id, member_user_id)
    WHERE status = 'pending'",
    "CREATE TABLE IF NOT EXISTS reminder_logs (
    plan_id TEXT NOT NULL,
    cycle_id TEXT NOT NULL,
    member_user_id TEXT NOT NULL,
    offset_days INTEGER NOT NULL,
    sent_at TEXT NOT NULL,
    PRIMARY KEY (cycle_id, member_user_id, offset_days)
)",
    "CREATE TABLE IF NOT EXISTS outbox_messages (
    id TEXT PRIMARY KEY,
    dedupe_key TEXT NOT NULL UNIQUE,
    chat_id TEXT NOT NULL,
    method TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','sent','failed')),
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT NOT NULL,
    last_error TEXT,
    created_at TEXT NOT NULL,
    sent_at TEXT
)",
    "CREATE TABLE IF NOT EXISTS setup_sessions (
    key TEXT PRIMARY KEY,
    flow TEXT NOT NULL,
    state_json TEXT NOT NULL,
    expires_at TEXT NOT NULL
)",
    "CREATE INDEX IF NOT EXISTS idx_plans_chat_status
    ON plans(chat_id, status)",
    "CREATE INDEX IF NOT EXISTS idx_plans_due
    ON plans(status, next_bill_date)",
    "CREATE INDEX IF NOT EXISTS idx_ledger_plan
    ON ledger_entries(plan_id, created_at)",
    "CREATE INDEX IF NOT EXISTS idx_outbox_due
    ON outbox_messages(status, next_attempt_at)",
    "CREATE INDEX IF NOT EXISTS idx_plans_host_status
    ON plans(host_user_id, status)",
    "CREATE INDEX IF NOT EXISTS idx_plan_members_user
    ON plan_members(user_id)",
    "CREATE INDEX IF NOT EXISTS idx_billing_cycles_plan_idx
    ON billing_cycles(plan_id, cycle_index DESC)",
    "CREATE INDEX IF NOT EXISTS idx_setup_sessions_expires
    ON setup_sessions(expires_at)",
];

/// Runs all initial and additive schema migrations atomically and idempotently.
pub async fn run_migrations<E: SqlExecutor>(exec: &E) -> Result<(), StorageError> {
    let statements: Vec<SqlStatement> = INITIAL_MIGRATION_STATEMENTS
        .iter()
        .map(|&sql| SqlStatement::new(sql, Vec::new()))
        .collect();
    exec.batch(&statements).await?;

    let columns = exec.query_all("PRAGMA table_info(plans)", &[]).await?;
    let existing: BTreeSet<String> = columns
        .iter()
        .map(|row| row.get_str(1).map(str::to_owned))
        .collect::<Result<_, _>>()?;

    let mut additive_statements = Vec::new();
    if !existing.contains("chat_title") {
        additive_statements.push(SqlStatement::new(
            "ALTER TABLE plans ADD COLUMN chat_title TEXT",
            Vec::new(),
        ));
    }
    if !existing.contains("split_seats") {
        additive_statements.push(SqlStatement::new(
            "ALTER TABLE plans ADD COLUMN split_seats INTEGER",
            Vec::new(),
        ));
    }

    let member_columns = exec
        .query_all("PRAGMA table_info(plan_members)", &[])
        .await?;
    let existing_member_cols: BTreeSet<String> = member_columns
        .iter()
        .map(|row| row.get_str(1).map(str::to_owned))
        .collect::<Result<_, _>>()?;
    if !existing_member_cols.contains("nickname") {
        additive_statements.push(SqlStatement::new(
            "ALTER TABLE plan_members ADD COLUMN nickname TEXT",
            Vec::new(),
        ));
    }

    additive_statements.push(SqlStatement::new(
        "CREATE TABLE IF NOT EXISTS activity_logs (
    id TEXT PRIMARY KEY,
    plan_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    actor_user_id TEXT,
    target_user_id TEXT,
    amount_cents INTEGER,
    detail TEXT,
    created_at TEXT NOT NULL
)",
        Vec::new(),
    ));
    additive_statements.push(SqlStatement::new(
        "CREATE INDEX IF NOT EXISTS idx_activity_logs_plan_time
    ON activity_logs(plan_id, created_at DESC)",
        Vec::new(),
    ));

    if !additive_statements.is_empty() {
        exec.batch(&additive_statements).await?;
    }

    Ok(())
}
