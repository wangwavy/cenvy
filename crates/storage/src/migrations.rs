use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement};

/// Full raw SQL contents of `migrations/0001_initial.sql`.
pub const INITIAL_MIGRATION_SQL: &str = include_str!("../migrations/0001_initial.sql");

/// Later migrations that are safe to run again.
const REPEATABLE_MIGRATIONS: [&str; 7] = [
    include_str!("../migrations/0004_activity_logs.sql"),
    include_str!("../migrations/0005_idempotency_keys.sql"),
    include_str!("../migrations/0006_lookup_indexes.sql"),
    include_str!("../migrations/0007_group_presence.sql"),
    include_str!("../migrations/0009_member_ledger_index.sql"),
    include_str!("../migrations/0011_hot_path_indexes.sql"),
    include_str!("../migrations/0012_closeout_indexes.sql"),
];

/// Columns added after the first release, as `(table, column, type)`. SQLite cannot add one "if
/// not exists", so the files 0002, 0003, 0008 and 0010 are only for reading and this list does the work.
const ADDED_COLUMNS: [(&str, &str, &str); 7] = [
    ("plans", "chat_title", "TEXT"),
    ("plans", "split_seats", "INTEGER"),
    ("plan_members", "nickname", "TEXT"),
    ("plans", "topic_id", "INTEGER"),
    (
        "plan_members",
        "removed_by_host",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("outbox_messages", "unsure", "INTEGER NOT NULL DEFAULT 0"),
    ("plans", "skipped_until", "TEXT"),
];

/// Splits a migration file into statements, skipping `--` comment lines.
/// None of the statements may hold a `;` of its own, as a trigger or string literal would.
fn statements(sql: &'static str) -> Vec<SqlStatement> {
    let cleaned: String = sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    cleaned
        .split(';')
        .map(str::trim)
        .filter(|stmt| !stmt.is_empty())
        .map(|stmt| SqlStatement::new(stmt.to_owned(), Vec::new()))
        .collect()
}

/// Brings the database up to date. Runs at every start.
pub async fn run_migrations<E: SqlExecutor>(exec: &E) -> Result<(), StorageError> {
    // Fast path for already-migrated databases: avoids re-running ~39 DDL statements and the
    // one-time 0005 outbox scrub on every startup or Durable Object wake.
    let latest_indexes = exec
        .query_one(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index'
               AND name IN ('idx_idempotency_keys_expires', 'idx_outbox_chat_status', 'idx_ledger_plan_member_amt', 'idx_reminder_logs_sent')",
            &[],
        )
        .await?;
    if latest_indexes.and_then(|r| r.get_i64(0).ok()) == Some(4) {
        let plan_cols = exec.query_all("PRAGMA table_info(plans)", &[]).await?;
        if plan_cols
            .iter()
            .any(|row| row.get_str(1) == Ok("skipped_until"))
        {
            return Ok(());
        }
    }

    let initial = statements(INITIAL_MIGRATION_SQL);
    exec.batch(&initial).await?;

    let mut cols_by_table =
        std::collections::BTreeMap::<&str, std::collections::BTreeSet<String>>::new();
    for (table, column, kind) in ADDED_COLUMNS {
        if !cols_by_table.contains_key(table) {
            let rows = exec
                .query_all(&format!("PRAGMA table_info({table})"), &[])
                .await?;
            let cols = rows
                .iter()
                .filter_map(|row| row.get_str(1).ok().map(str::to_owned))
                .collect();
            cols_by_table.insert(table, cols);
        }
        if cols_by_table
            .get(table)
            .is_some_and(|cols| cols.contains(column))
        {
            continue;
        }
        let sql = format!("ALTER TABLE {table} ADD COLUMN {column} {kind}");
        let added = exec.execute(&sql, &[]).await;
        if added.is_err() {
            // Another copy of the bot may have added it at this very moment.
            let rows = exec
                .query_all(&format!("PRAGMA table_info({table})"), &[])
                .await?;
            if !rows.iter().any(|row| row.get_str(1) == Ok(column)) {
                added?;
            }
        }
        if let Some(cols) = cols_by_table.get_mut(table) {
            cols.insert(column.to_owned());
        }
    }

    let later: Vec<SqlStatement> = REPEATABLE_MIGRATIONS
        .into_iter()
        .flat_map(statements)
        .collect();
    exec.batch(&later).await?;
    Ok(())
}
