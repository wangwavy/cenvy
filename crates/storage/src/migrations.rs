use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement};

/// Full raw SQL contents of `migrations/0001_initial.sql`.
pub const INITIAL_MIGRATION_SQL: &str = include_str!("../migrations/0001_initial.sql");

/// Later migrations that are safe to run again.
const REPEATABLE_MIGRATIONS: [&str; 6] = [
    include_str!("../migrations/0004_activity_logs.sql"),
    include_str!("../migrations/0005_idempotency_keys.sql"),
    include_str!("../migrations/0006_lookup_indexes.sql"),
    include_str!("../migrations/0007_group_presence.sql"),
    include_str!("../migrations/0009_member_ledger_index.sql"),
    include_str!("../migrations/0011_hot_path_indexes.sql"),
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

/// Splits a migration file into statements. None of them may hold a `;` of its own, as a trigger
/// or a text would.
fn statements(sql: &'static str) -> impl Iterator<Item = SqlStatement> {
    sql.split(';')
        .map(str::trim)
        .filter(|sql| !sql.is_empty())
        .map(|sql| SqlStatement::new(sql, Vec::new()))
}

/// Brings the database up to date. Runs at every start.
pub async fn run_migrations<E: SqlExecutor>(exec: &E) -> Result<(), StorageError> {
    let initial: Vec<SqlStatement> = statements(INITIAL_MIGRATION_SQL).collect();
    exec.batch(&initial).await?;

    for (table, column, kind) in ADDED_COLUMNS {
        let has_column = || async {
            let rows = exec
                .query_all(&format!("PRAGMA table_info({table})"), &[])
                .await?;
            Ok::<_, StorageError>(rows.iter().any(|row| row.get_str(1) == Ok(column)))
        };
        if has_column().await? {
            continue;
        }
        let sql = format!("ALTER TABLE {table} ADD COLUMN {column} {kind}");
        let added = exec.execute(&sql, &[]).await;
        // Another copy of the bot may have added it at this very moment.
        if added.is_err() && !has_column().await? {
            added?;
        }
    }

    let later: Vec<SqlStatement> = REPEATABLE_MIGRATIONS
        .into_iter()
        .flat_map(statements)
        .collect();
    exec.batch(&later).await?;
    Ok(())
}
