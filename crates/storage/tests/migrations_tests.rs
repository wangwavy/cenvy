use std::collections::BTreeSet;
use storage::{
    INITIAL_MIGRATION_SQL, SqlExecutor, SqlRow, SqlStatement, SqlValue, SqliteExecutor,
    StorageError, run_migrations,
};

#[tokio::test]
async fn run_migrations_is_idempotent_and_creates_all_tables_and_indexes() {
    let exec = SqliteExecutor::open_in_memory().expect("open in-memory sqlite");

    run_migrations(&exec)
        .await
        .expect("first migration run should succeed");
    run_migrations(&exec)
        .await
        .expect("second migration run must be idempotent");

    let table_rows = exec
        .query_all(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            &[],
        )
        .await
        .expect("query tables");

    let tables: BTreeSet<String> = table_rows
        .iter()
        .map(|row| row.get_str(0).expect("table name").to_owned())
        .collect();

    let expected_tables: BTreeSet<String> = [
        "users",
        "plans",
        "plan_members",
        "billing_cycles",
        "ledger_entries",
        "payment_claims",
        "reminder_logs",
        "outbox_messages",
        "setup_sessions",
        "activity_logs",
        "idempotency_keys",
        "group_presence",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    assert_eq!(tables, expected_tables);

    let index_rows = exec
        .query_all(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%'",
            &[],
        )
        .await
        .expect("query indexes");

    let indexes: BTreeSet<String> = index_rows
        .iter()
        .map(|row| row.get_str(0).expect("index name").to_owned())
        .collect();

    for expected_idx in [
        "idx_claims_one_pending",
        "idx_plans_chat_status",
        "idx_plans_due",
        "idx_ledger_plan",
        "idx_outbox_due",
        "idx_plans_host_status",
        "idx_plan_members_user",
        "idx_billing_cycles_plan_idx",
        "idx_setup_sessions_expires",
        "idx_activity_logs_plan_time",
        "idx_idempotency_keys_expires",
        "idx_group_presence_user",
        "idx_group_presence_checked",
        "idx_claims_member",
        "idx_billing_cycles_plan_due",
        "idx_ledger_plan_member_amt",
        "idx_reminder_logs_sent",
        "idx_outbox_chat_status",
    ] {
        assert!(
            indexes.contains(expected_idx),
            "missing expected index {expected_idx}, got {indexes:?}"
        );
    }
}

/// The statements of the first release, for building a database as it was then.
fn first_release() -> Vec<SqlStatement> {
    INITIAL_MIGRATION_SQL
        .split(';')
        .map(str::trim)
        .filter(|sql| !sql.is_empty())
        .map(|sql| SqlStatement::new(sql, Vec::new()))
        .collect()
}

#[tokio::test]
async fn batch_rolls_back_atomically_on_unique_violation() {
    let exec = SqliteExecutor::open_in_memory().expect("open in-memory sqlite");
    run_migrations(&exec).await.expect("migrations");

    let insert_sql = "INSERT INTO users (telegram_user_id, display_name, username, dm_enabled, privacy_accepted_at, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";
    exec.execute(
        insert_sql,
        &[
            SqlValue::Text("u1".into()),
            SqlValue::Text("Alice".into()),
            SqlValue::Null,
            SqlValue::Int(0),
            SqlValue::Null,
            SqlValue::Text("2026-01-01T00:00:00Z".into()),
            SqlValue::Text("2026-01-01T00:00:00Z".into()),
        ],
    )
    .await
    .expect("seed u1");

    let batch_err = exec
        .batch(&[
            SqlStatement::new(
                insert_sql,
                vec![
                    SqlValue::Text("u2".into()),
                    SqlValue::Text("Bob".into()),
                    SqlValue::Text("bob".into()),
                    SqlValue::Int(1),
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                ],
            ),
            SqlStatement::new(
                insert_sql,
                vec![
                    SqlValue::Text("u1".into()),
                    SqlValue::Text("Duplicate Alice".into()),
                    SqlValue::Null,
                    SqlValue::Int(0),
                    SqlValue::Null,
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                ],
            ),
        ])
        .await
        .expect_err("duplicate primary key in batch must fail");

    assert_eq!(batch_err, StorageError::UniqueViolation);

    let u2 = exec
        .query_one(
            "SELECT telegram_user_id FROM users WHERE telegram_user_id = ?1",
            &[SqlValue::Text("u2".into())],
        )
        .await
        .expect("query u2");
    assert!(u2.is_none(), "u2 must have been rolled back by batch()");

    let counts = exec
        .batch(&[
            SqlStatement::new(
                insert_sql,
                vec![
                    SqlValue::Text("u2".into()),
                    SqlValue::Text("Bob".into()),
                    SqlValue::Text("bob".into()),
                    SqlValue::Int(1),
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                ],
            ),
            SqlStatement::new(
                "UPDATE users SET display_name = ?1 WHERE telegram_user_id = ?2",
                vec![
                    SqlValue::Text("Nobody".into()),
                    SqlValue::Text("missing_user".into()),
                ],
            ),
        ])
        .await
        .expect("valid batch returns per-statement affected counts");
    assert_eq!(counts, vec![1, 0]);
}

#[tokio::test]
async fn partial_unique_index_allows_multiple_confirmed_but_rejects_second_pending() {
    let exec = SqliteExecutor::open_in_memory().expect("open in-memory sqlite");
    run_migrations(&exec).await.expect("migrations");

    let insert_claim = "INSERT INTO payment_claims (id, plan_id, member_user_id, amount_cents, proof_file_id, status, reviewed_by, created_at, reviewed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)";

    for (id, status) in [
        ("c1", "confirmed"),
        ("c2", "confirmed"),
        ("c3", "rejected"),
        ("c4", "cancelled"),
        ("c5", "pending"),
    ] {
        exec.execute(
            insert_claim,
            &[
                SqlValue::Text(id.into()),
                SqlValue::Text("plan_1".into()),
                SqlValue::Text("user_1".into()),
                SqlValue::Int(1500),
                SqlValue::Null,
                SqlValue::Text(status.into()),
                SqlValue::Null,
                SqlValue::Text("2026-01-01T00:00:00Z".into()),
                SqlValue::Null,
            ],
        )
        .await
        .unwrap_or_else(|e| panic!("insert {id} ({status}) failed: {e}"));
    }

    let second_pending_err = exec
        .execute(
            insert_claim,
            &[
                SqlValue::Text("c6".into()),
                SqlValue::Text("plan_1".into()),
                SqlValue::Text("user_1".into()),
                SqlValue::Int(1500),
                SqlValue::Null,
                SqlValue::Text("pending".into()),
                SqlValue::Null,
                SqlValue::Text("2026-01-01T00:01:00Z".into()),
                SqlValue::Null,
            ],
        )
        .await
        .expect_err("second pending claim for same plan+member must fail");

    assert_eq!(second_pending_err, StorageError::UniqueViolation);
}

#[tokio::test]
async fn sql_row_accessors_and_sqlite_file_open_work() {
    let row = SqlRow::new(vec![
        SqlValue::Text("hello".into()),
        SqlValue::Int(42),
        SqlValue::Null,
    ]);
    assert_eq!(row.len(), 3);
    assert!(!row.is_empty());
    assert_eq!(row.get_str(0).expect("str"), "hello");
    assert_eq!(row.get_opt_str(0).expect("opt str"), Some("hello"));
    assert_eq!(row.get_opt_str(2).expect("null opt str"), None);
    assert_eq!(row.get_i64(1).expect("i64"), 42);
    assert_eq!(row.get_opt_i64(1).expect("opt i64"), Some(42));
    assert_eq!(row.get_opt_i64(2).expect("null opt i64"), None);
    assert!(matches!(row.get_str(1), Err(StorageError::InvalidData(_))));
    assert!(matches!(row.get_i64(0), Err(StorageError::InvalidData(_))));
    assert!(matches!(row.get_str(9), Err(StorageError::InvalidData(_))));

    let empty = SqlRow::new(vec![]);
    assert!(empty.is_empty());

    let dir = std::env::temp_dir().join(format!("cenvy_storage_test_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db_path = dir.join("test.db");

    {
        let exec = SqliteExecutor::open_file(&db_path).expect("open file sqlite");

        let fk = exec
            .query_one("PRAGMA foreign_keys", &[])
            .await
            .expect("pragma foreign_keys")
            .expect("fk row");
        assert_eq!(fk.get_i64(0).expect("fk value"), 1);

        let jm = exec
            .query_one("PRAGMA journal_mode", &[])
            .await
            .expect("pragma journal_mode")
            .expect("jm row");
        assert_eq!(jm.get_str(0).expect("jm value").to_lowercase(), "wal");

        let bt = exec
            .query_one("PRAGMA busy_timeout", &[])
            .await
            .expect("pragma busy_timeout")
            .expect("bt row");
        assert_eq!(bt.get_i64(0).expect("bt value"), 5000);

        run_migrations(&exec).await.expect("migrations on file db");
        let affected = exec
            .execute(
                "INSERT INTO setup_sessions (key, flow, state_json, expires_at) VALUES (?1, ?2, ?3, ?4)",
                &[
                    SqlValue::Text("k1".into()),
                    SqlValue::Text("newplan".into()),
                    SqlValue::Text("{}".into()),
                    SqlValue::Text("2026-01-02T00:00:00Z".into()),
                ],
            )
            .await
            .expect("insert setup session");
        assert_eq!(affected, 1);

        let check_err = exec
            .execute(
                "INSERT INTO payment_claims (id, plan_id, member_user_id, amount_cents, status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                &[
                    SqlValue::Text("bad".into()),
                    SqlValue::Text("p1".into()),
                    SqlValue::Text("u1".into()),
                    SqlValue::Int(0),
                    SqlValue::Text("pending".into()),
                    SqlValue::Text("2026-01-01T00:00:00Z".into()),
                ],
            )
            .await
            .expect_err("CHECK(amount_cents > 0) violation should fail");
        assert!(matches!(check_err, StorageError::Database(_)));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn migrations_upgrade_legacy_v1_plans_table_idempotently_and_preserve_rows() {
    let exec = SqliteExecutor::open_in_memory().expect("open in-memory sqlite");

    // Seed an existing v1 database WITHOUT chat_title or split_seats on plans.
    let initial_stmts: Vec<SqlStatement> = first_release();
    exec.batch(&initial_stmts)
        .await
        .expect("create v1 base schema");

    let key = [0x42u8; 32];
    let cipher = storage::ProxyCipher::from_raw_key(&key);
    let enc_proxy = cipher
        .encrypt("+6591234567", "-100999")
        .expect("encrypt legacy proxy");

    exec.execute(
        "INSERT INTO plans (
            id, chat_id, name, host_user_id, paynow_proxy_type, paynow_proxy_enc,
            paynow_proxy_mask, total_cents, cadence, anchor_day, rounding_mode,
            host_participates, reminder_days_json, next_bill_date, cycle_count,
            status, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        &[
            SqlValue::Text("pln_v1".into()),
            SqlValue::Text("-100999".into()),
            SqlValue::Text("Legacy Plan".into()),
            SqlValue::Text("host_v1".into()),
            SqlValue::Text("mobile".into()),
            SqlValue::Text(enc_proxy),
            SqlValue::Text("+65 **** 4567".into()),
            SqlValue::Int(2000),
            SqlValue::Text("monthly".into()),
            SqlValue::Int(10),
            SqlValue::Text("host_safe_ceil".into()),
            SqlValue::Int(1),
            SqlValue::Text("[0,3,7]".into()),
            SqlValue::Text("2026-04-10".into()),
            SqlValue::Int(2),
            SqlValue::Text("active".into()),
            SqlValue::Text("2026-01-01T00:00:00Z".into()),
            SqlValue::Text("2026-02-01T00:00:00Z".into()),
        ],
    )
    .await
    .expect("insert v1 plan row");

    run_migrations(&exec)
        .await
        .expect("first upgrade migration should succeed");
    run_migrations(&exec)
        .await
        .expect("second upgrade migration must be idempotent");

    let pragma_rows = exec
        .query_all("PRAGMA table_info(plans)", &[])
        .await
        .expect("query plans table_info");
    let col_names: BTreeSet<String> = pragma_rows
        .iter()
        .map(|row| row.get_str(1).expect("column name").to_owned())
        .collect();
    assert!(
        col_names.contains("chat_title"),
        "plans table missing chat_title column: {col_names:?}"
    );
    assert!(
        col_names.contains("split_seats"),
        "plans table missing split_seats column: {col_names:?}"
    );

    let member_pragma_rows = exec
        .query_all("PRAGMA table_info(plan_members)", &[])
        .await
        .expect("query plan_members table_info");
    let member_col_names: BTreeSet<String> = member_pragma_rows
        .iter()
        .map(|row| row.get_str(1).expect("column name").to_owned())
        .collect();
    assert!(
        member_col_names.contains("nickname"),
        "plan_members table missing nickname column: {member_col_names:?}"
    );

    let repo = storage::CenvyRepository::new(exec, cipher);
    let record = repo
        .get_plan("pln_v1")
        .await
        .expect("get upgraded v1 plan")
        .expect("v1 plan row preserved");
    assert_eq!(record.plan.id, "pln_v1");
    assert_eq!(record.plan.name, "Legacy Plan");
    assert_eq!(record.plan.total_cents, 2000);
    assert_eq!(record.plan.cycle_count, 2);
    assert_eq!(record.chat_title, None);
    assert_eq!(record.plan.split_seats, None);
}

#[tokio::test]
async fn migration_0004_creates_activity_logs_table_and_index_idempotently() {
    let exec = SqliteExecutor::open_in_memory().expect("open in-memory sqlite");
    let sql_0004 = include_str!("../migrations/0004_activity_logs.sql");
    assert!(sql_0004.contains("CREATE TABLE IF NOT EXISTS activity_logs"));
    assert!(sql_0004.contains("CREATE INDEX IF NOT EXISTS idx_activity_logs_plan_time"));

    // Simulate an existing pre-0004 database (only v1 tables), then upgrade twice via run_migrations.
    let initial_stmts: Vec<SqlStatement> = first_release();
    exec.batch(&initial_stmts)
        .await
        .expect("seed v1 base schema");

    run_migrations(&exec)
        .await
        .expect("first upgrade run should create activity_logs");
    run_migrations(&exec)
        .await
        .expect("second upgrade run must be idempotent");

    let cols = exec
        .query_all("PRAGMA table_info(activity_logs)", &[])
        .await
        .expect("pragma table_info(activity_logs)");
    let col_names: BTreeSet<String> = cols
        .iter()
        .map(|r| r.get_str(1).expect("col name").to_owned())
        .collect();
    let expected_cols: BTreeSet<String> = [
        "id",
        "plan_id",
        "event_type",
        "actor_user_id",
        "target_user_id",
        "amount_cents",
        "detail",
        "created_at",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(col_names, expected_cols);

    let idx = exec
        .query_one(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_activity_logs_plan_time'",
            &[],
        )
        .await
        .expect("query index");
    assert!(idx.is_some(), "expected idx_activity_logs_plan_time index");
}

#[tokio::test]
async fn migration_0005_adds_idempotency_keys_and_clears_delivered_message_text() {
    let exec = SqliteExecutor::open_in_memory().expect("open in-memory sqlite");
    let sql_0005 = include_str!("../migrations/0005_idempotency_keys.sql");
    assert!(sql_0005.contains("CREATE TABLE IF NOT EXISTS idempotency_keys"));
    assert!(sql_0005.contains("CREATE INDEX IF NOT EXISTS idx_idempotency_keys_expires"));

    let mut statements: Vec<SqlStatement> = first_release();
    for (id, status) in [("o1", "sent"), ("o2", "failed"), ("o3", "pending")] {
        statements.push(SqlStatement::new(
            "INSERT INTO outbox_messages (
                id, dedupe_key, chat_id, method, payload_json, status, next_attempt_at, created_at
            ) VALUES (?, ?, '-1', 'sendMessage', '{\"text\":\"Alice owes S$5\"}', ?, '2026', '2026')",
            vec![
                SqlValue::Text(id.to_owned()),
                SqlValue::Text(format!("key-{id}")),
                SqlValue::Text(status.to_owned()),
            ],
        ));
    }
    exec.batch(&statements).await.expect("seed old database");

    run_migrations(&exec).await.expect("upgrade");
    run_migrations(&exec).await.expect("upgrade again");

    let rows = exec
        .query_all(
            "SELECT id FROM outbox_messages WHERE payload_json != ''",
            &[],
        )
        .await
        .expect("rows");
    let kept: Vec<&str> = rows.iter().map(|r| r.get_str(0).expect("id")).collect();
    assert_eq!(kept, ["o3"]);
}

/// The `.sql` files are what someone runs by hand, so they have to lead to the same database.
#[tokio::test]
async fn the_sql_files_build_the_same_database_as_the_program() {
    async fn schema(exec: &SqliteExecutor) -> BTreeSet<String> {
        let mut schema = BTreeSet::new();
        let objects = exec
            .query_all(
                "SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
                &[],
            )
            .await
            .expect("objects");
        for object in &objects {
            let (kind, name) = (
                object.get_str(0).expect("type"),
                object.get_str(1).expect("name"),
            );
            if kind == "index" {
                let sql = object
                    .get_str(2)
                    .expect("sql")
                    .replace("IF NOT EXISTS ", "");
                schema.insert(sql.split_whitespace().collect::<Vec<_>>().join(" "));
                continue;
            }
            let columns = exec
                .query_all(
                    "SELECT name, type, \"notnull\", COALESCE(dflt_value, ''), pk FROM pragma_table_info(?)",
                    &[SqlValue::Text(name.to_owned())],
                )
                .await
                .expect("columns");
            for c in &columns {
                schema.insert(format!(
                    "{name}.{} {} notnull={} default={} pk={}",
                    c.get_str(0).expect("name"),
                    c.get_str(1).expect("type"),
                    c.get_i64(2).expect("notnull"),
                    c.get_str(3).expect("default"),
                    c.get_i64(4).expect("pk"),
                ));
            }
        }
        schema
    }

    let program = SqliteExecutor::open_in_memory().expect("sqlite");
    run_migrations(&program).await.expect("migrations");

    let by_hand = SqliteExecutor::open_in_memory().expect("sqlite");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .expect("migrations folder")
        .map(|entry| entry.expect("entry").path())
        .collect();
    files.sort();
    assert!(files.len() >= 6);
    for file in files {
        let sql = std::fs::read_to_string(&file).expect("sql");
        let sql: String = sql
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        for statement in sql.split(';').filter(|s| !s.trim().is_empty()) {
            by_hand
                .execute(statement, &[])
                .await
                .unwrap_or_else(|err| panic!("{}: {err}", file.display()));
        }
    }
    assert_eq!(schema(&by_hand).await, schema(&program).await);
}
