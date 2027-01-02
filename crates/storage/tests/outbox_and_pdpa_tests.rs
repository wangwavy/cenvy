use std::collections::BTreeSet;

use ledger_core::{
    Cadence, CivilDate, LedgerEntry, LedgerEntryKind, MemberStatus, PlanStatus, RoundingMode,
};
use paynow_qr::PayNowProxy;
use storage::{
    CenvyRepository, ChatLedgerExport, CreatePlanInput, ExportedLedgerRow, ForgetResult,
    OutboxMessageRecord, OutboxOutcome, PlanPatch, ProxyCipher, ReminderLogEntry,
    SetupSessionRecord, SqlExecutor, SqlValue, SqliteExecutor, StorageError, run_migrations,
};

fn test_cipher() -> ProxyCipher {
    let key = [
        0x10, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x12, 0x23, 0x34, 0x45, 0x56, 0x67,
        0x78, 0x89, 0x9a, 0xab, 0xbc, 0xcd, 0xde, 0xef, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
        0x77, 0x88,
    ];
    ProxyCipher::from_raw_key(&key)
}

async fn setup_repo() -> CenvyRepository<SqliteExecutor> {
    let exec = SqliteExecutor::open_in_memory().expect("open in-memory sqlite");
    run_migrations(&exec).await.expect("run migrations");
    CenvyRepository::new(exec, test_cipher())
}

fn sample_plan(
    id: &str,
    chat_id: &str,
    name: &str,
    host_user_id: &str,
    proxy: &str,
) -> CreatePlanInput {
    CreatePlanInput {
        id: id.to_owned(),
        chat_id: chat_id.to_owned(),
        chat_title: None,
        name: name.to_owned(),
        host_user_id: host_user_id.to_owned(),
        proxy: PayNowProxy::parse(proxy).expect("valid paynow proxy"),
        total_cents: 2400,
        cadence: Cadence::Monthly,
        anchor_day: 15,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![0, 3, 7],
        next_bill_date: CivilDate::new(2026, 2, 15).expect("valid date"),
        now_iso: "2026-01-01T00:00:00Z".to_owned(),
    }
}

async fn settle(
    repo: &CenvyRepository<SqliteExecutor>,
    outcomes: &[OutboxOutcome],
) -> Result<(), StorageError> {
    repo.apply_outbox_outcomes_and_disable_dms(outcomes, &[], "2026-02-15T01:00:00Z")
        .await
}

fn sent(id: &str, now_iso: &str) -> OutboxOutcome {
    OutboxOutcome::Sent {
        id: id.to_owned(),
        now_iso: now_iso.to_owned(),
    }
}

fn retry(id: &str, next_attempt_at: &str, error: &str, mark_failed: bool) -> OutboxOutcome {
    OutboxOutcome::Reschedule {
        id: id.to_owned(),
        next_attempt_at: next_attempt_at.to_owned(),
        error: error.to_owned(),
        unsure: false,
        mark_failed,
    }
}

async fn remind(
    repo: &CenvyRepository<SqliteExecutor>,
    rows: &[(&str, &str, &str, u16, &str)],
) -> Result<(), StorageError> {
    for &(plan_id, cycle_id, member_user_id, offset_days, now_iso) in rows {
        let entry = ReminderLogEntry {
            plan_id: plan_id.to_owned(),
            cycle_id: cycle_id.to_owned(),
            member_user_id: member_user_id.to_owned(),
            offset_days,
        };
        repo.record_reminders(&[entry], &[], now_iso).await?;
    }
    Ok(())
}

#[tokio::test]
async fn outbox_dedupe_claim_reschedule_fail_and_sent() {
    let repo = setup_repo().await;

    // Enqueue first message succeeds (true); duplicate dedupe_key returns false.
    let enqueued_1 = repo
        .enqueue_outbox(
            "ob_1",
            "cycle:p1:2026-02:summary",
            "-1001",
            "sendMessage",
            r#"{"text":"Bill due"}"#,
            "2026-02-15T01:00:00Z",
        )
        .await
        .expect("enqueue ob_1");
    assert!(enqueued_1);

    let enqueued_dup = repo
        .enqueue_outbox(
            "ob_1_dup",
            "cycle:p1:2026-02:summary",
            "-1001",
            "sendMessage",
            r#"{"text":"Bill due"}"#,
            "2026-02-15T01:00:05Z",
        )
        .await
        .expect("duplicate dedupe_key returns false");
    assert!(!enqueued_dup);

    // Enqueue two more messages at later timestamps.
    assert!(
        repo.enqueue_outbox(
            "ob_2",
            "rem:p1:u1:0",
            "u1",
            "sendMessage",
            r#"{"text":"Reminder 1"}"#,
            "2026-02-15T01:01:00Z",
        )
        .await
        .expect("enqueue ob_2")
    );
    assert!(
        repo.enqueue_outbox(
            "ob_3",
            "rem:p1:u2:0",
            "u2",
            "sendMessage",
            r#"{"text":"Reminder 2"}"#,
            "2026-02-15T01:05:00Z",
        )
        .await
        .expect("enqueue ob_3")
    );

    // Limit 0 yields nothing.
    assert!(
        repo.claim_due_outbox("2026-02-15T01:05:00Z", 0)
            .await
            .expect("claim limit 0")
            .is_empty()
    );

    // Claim at 01:02:00Z with limit 1 returns only ob_1 (earliest due <= now).
    let claimed_one = repo
        .claim_due_outbox("2026-02-15T01:02:00Z", 1)
        .await
        .expect("claim limit 1");
    assert_eq!(
        claimed_one,
        vec![OutboxMessageRecord {
            id: "ob_1".to_owned(),
            dedupe_key: "cycle:p1:2026-02:summary".to_owned(),
            chat_id: "-1001".to_owned(),
            method: "sendMessage".to_owned(),
            payload_json: r#"{"text":"Bill due"}"#.to_owned(),
            status: "pending".to_owned(),
            unsure: 0,
            attempts: 0,
            next_attempt_at: "2026-02-15T01:00:00Z".to_owned(),
            last_error: None,
            created_at: "2026-02-15T01:00:00Z".to_owned(),
        }]
    );

    // Claim at 01:02:00Z with limit 10 returns ob_1 and ob_2 (excludes ob_3 due at 01:05:00Z).
    let claimed_two = repo
        .claim_due_outbox("2026-02-15T01:02:00Z", 10)
        .await
        .expect("claim at 01:02:00Z");
    let ids: Vec<&str> = claimed_two.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["ob_1", "ob_2"]);

    // Reschedule ob_1 with backoff (mark_failed = false): attempts -> 1, hidden until 01:10:00Z.
    settle(
        &repo,
        &[retry(
            "ob_1",
            "2026-02-15T01:10:00Z",
            "429 Too Many Requests",
            false,
        )],
    )
    .await
    .expect("reschedule ob_1");

    let claimed_at_06 = repo
        .claim_due_outbox("2026-02-15T01:06:00Z", 10)
        .await
        .expect("claim at 01:06:00Z");
    let ids_06: Vec<&str> = claimed_at_06.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids_06, vec!["ob_2", "ob_3"]);

    // Mark ob_2 sent: excluded from future claims.
    settle(&repo, &[sent("ob_2", "2026-02-15T01:06:30Z")])
        .await
        .expect("mark ob_2 sent");

    // Once 01:10:00Z arrives, ob_1 is claimed again with attempts == 1 and last_error preserved.
    let claimed_at_10 = repo
        .claim_due_outbox("2026-02-15T01:10:00Z", 10)
        .await
        .expect("claim at 01:10:00Z");
    assert_eq!(claimed_at_10.len(), 2);
    assert_eq!(claimed_at_10[0].id, "ob_3");
    assert_eq!(claimed_at_10[1].id, "ob_1");
    assert_eq!(claimed_at_10[1].attempts, 1);
    assert_eq!(
        claimed_at_10[1].last_error.as_deref(),
        Some("429 Too Many Requests")
    );

    // Reschedule ob_1 as permanently failed (mark_failed = true): never claimed again.
    settle(
        &repo,
        &[retry("ob_1", "2026-02-15T01:10:00Z", "403 Forbidden", true)],
    )
    .await
    .expect("mark ob_1 failed");

    let claimed_final = repo
        .claim_due_outbox("2026-02-15T02:00:00Z", 10)
        .await
        .expect("claim final");
    let ids_final: Vec<&str> = claimed_final.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids_final, vec!["ob_3"]);

    // Verify status and attempts in raw table for ob_1 and ob_2.
    let row_ob1 = repo
        .executor()
        .query_one(
            "SELECT status, attempts, last_error FROM outbox_messages WHERE id = ?",
            &[SqlValue::Text("ob_1".into())],
        )
        .await
        .expect("query ob_1")
        .expect("ob_1 exists");
    assert_eq!(row_ob1.get_str(0).expect("status"), "failed");
    assert_eq!(row_ob1.get_i64(1).expect("attempts"), 2);
    assert_eq!(
        row_ob1.get_opt_str(2).expect("last_error"),
        Some("403 Forbidden")
    );
}

#[tokio::test]
async fn reminder_logs_are_idempotent_and_listed_by_cycle() {
    let repo = setup_repo().await;

    remind(
        &repo,
        &[("plan_1", "cyc_1", "u1", 7, "2026-02-08T09:00:00Z")],
    )
    .await
    .expect("record reminder 1");
    // Duplicate call is idempotent.
    remind(
        &repo,
        &[("plan_1", "cyc_1", "u1", 7, "2026-02-08T09:05:00Z")],
    )
    .await
    .expect("idempotent duplicate reminder");
    remind(
        &repo,
        &[("plan_1", "cyc_1", "u1", 3, "2026-02-12T09:00:00Z")],
    )
    .await
    .expect("record reminder 2");
    remind(
        &repo,
        &[("plan_1", "cyc_1", "u2", 7, "2026-02-08T09:00:00Z")],
    )
    .await
    .expect("record reminder 3");
    // Different cycle must not appear in cyc_1 results.
    remind(
        &repo,
        &[("plan_1", "cyc_2", "u1", 0, "2026-03-15T09:00:00Z")],
    )
    .await
    .expect("record reminder cyc_2");

    let sent = repo
        .list_sent_reminder_offsets("cyc_1")
        .await
        .expect("list_sent_reminder_offsets");
    let expected = BTreeSet::from([
        ("u1".to_owned(), 3),
        ("u1".to_owned(), 7),
        ("u2".to_owned(), 7),
    ]);
    assert_eq!(sent.into_keys().collect::<BTreeSet<_>>(), expected);
}

#[tokio::test]
async fn setup_session_save_ttl_boundary_and_delete() {
    let repo = setup_repo().await;

    assert_eq!(
        repo.get_setup_session("dm:u1", "2026-02-15T00:00:00Z")
            .await
            .expect("missing session"),
        None
    );

    repo.save_setup_session(
        "dm:u1",
        "create_plan",
        r#"{"step":"proxy"}"#,
        "2026-02-15T00:30:00Z",
    )
    .await
    .expect("save setup session");

    // Update existing session via upsert.
    repo.save_setup_session(
        "dm:u1",
        "create_plan",
        r#"{"step":"members"}"#,
        "2026-02-15T01:00:00Z",
    )
    .await
    .expect("overwrite setup session");

    // expires_at > now_iso returns Some.
    let active = repo
        .get_setup_session("dm:u1", "2026-02-15T00:59:59Z")
        .await
        .expect("active session");
    assert_eq!(
        active,
        Some(SetupSessionRecord {
            key: "dm:u1".to_owned(),
            flow: "create_plan".to_owned(),
            state_json: r#"{"step":"members"}"#.to_owned(),
            expires_at: "2026-02-15T01:00:00Z".to_owned(),
        })
    );

    // TTL boundary: expires_at == now_iso returns None.
    assert_eq!(
        repo.get_setup_session("dm:u1", "2026-02-15T01:00:00Z")
            .await
            .expect("boundary session"),
        None
    );

    // Delete removes session even before expiry.
    repo.delete_setup_session("dm:u1")
        .await
        .expect("delete setup session");
    assert_eq!(
        repo.get_setup_session("dm:u1", "2026-02-15T00:00:00Z")
            .await
            .expect("deleted session"),
        None
    );
}

#[tokio::test]
async fn export_chat_ledger_sorts_masks_proxies_and_formats_rfc4180_csv() {
    let repo = setup_repo().await;

    repo.create_plan(&sample_plan(
        "p1",
        "chat_export",
        "Netflix, \"4K\" Family",
        "host_1",
        "+65 9123 4567",
    ))
    .await
    .expect("create p1");
    repo.create_plan(&sample_plan(
        "p_other",
        "chat_other",
        "Spotify",
        "host_2",
        "+65 9876 5432",
    ))
    .await
    .expect("create p_other");

    let e2 = LedgerEntry {
        id: "led_2".to_owned(),
        plan_id: "p1".to_owned(),
        cycle_id: None,
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 1200,
        note: Some("Paid \"fast\", thanks\nref #1".to_owned()),
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-02-15T02:00:00Z".to_owned(),
    };
    let e1 = LedgerEntry {
        id: "led_1".to_owned(),
        plan_id: "p1".to_owned(),
        cycle_id: Some("cyc_1".to_owned()),
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 1200,
        note: None,
        actor_user_id: "system".to_owned(),
        created_at: "2026-02-15T01:00:00Z".to_owned(),
    };
    let e_other = LedgerEntry {
        id: "led_other".to_owned(),
        plan_id: "p_other".to_owned(),
        cycle_id: None,
        member_user_id: "u9".to_owned(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 999,
        note: Some("Other chat".to_owned()),
        actor_user_id: "system".to_owned(),
        created_at: "2026-02-15T01:30:00Z".to_owned(),
    };

    // Insert out of chronological order to verify sorting.
    repo.append_ledger_entry(&e2).await.expect("append e2");
    repo.append_ledger_entry(&e_other)
        .await
        .expect("append e_other");
    repo.append_ledger_entry(&e1).await.expect("append e1");

    let export = repo
        .export_chat_ledger("chat_export")
        .await
        .expect("export_chat_ledger");

    assert_eq!(export.chat_id, "chat_export");
    assert_eq!(
        export.rows,
        vec![
            ExportedLedgerRow {
                plan_id: "p1".to_owned(),
                plan_name: "Netflix, \"4K\" Family".to_owned(),
                proxy_mask: "+65 **** 4567".to_owned(),
                entry_id: "led_1".to_owned(),
                cycle_id: Some("cyc_1".to_owned()),
                member_user_id: "u1".to_owned(),
                kind: "debit".to_owned(),
                amount_cents: 1200,
                note: None,
                created_at: "2026-02-15T01:00:00Z".to_owned(),
            },
            ExportedLedgerRow {
                plan_id: "p1".to_owned(),
                plan_name: "Netflix, \"4K\" Family".to_owned(),
                proxy_mask: "+65 **** 4567".to_owned(),
                entry_id: "led_2".to_owned(),
                cycle_id: None,
                member_user_id: "u1".to_owned(),
                kind: "payment_confirmed".to_owned(),
                amount_cents: 1200,
                note: Some("Paid \"fast\", thanks\nref #1".to_owned()),
                created_at: "2026-02-15T02:00:00Z".to_owned(),
            },
        ]
    );

    let json = serde_json::to_string(&export).expect("serialize export json");
    let csv = export.to_csv();

    // Raw phone digits must never appear in JSON or CSV.
    for sensitive in ["91234567", "9123", "+6591234567", "98765432"] {
        assert!(
            !json.contains(sensitive),
            "JSON export leaked sensitive value {sensitive}"
        );
        assert!(
            !csv.contains(sensitive),
            "CSV export leaked sensitive value {sensitive}"
        );
    }

    let expected_csv = concat!(
        "plan_id,plan_name,proxy_mask,entry_id,cycle_id,member_user_id,kind,amount_cents,note,created_at\r\n",
        "p1,\"Netflix, \"\"4K\"\" Family\",+65 **** 4567,led_1,cyc_1,u1,debit,1200,,2026-02-15T01:00:00Z\r\n",
        "p1,\"Netflix, \"\"4K\"\" Family\",+65 **** 4567,led_2,,u1,payment_confirmed,1200,\"Paid \"\"fast\"\", thanks\nref #1\",2026-02-15T02:00:00Z\r\n"
    );
    assert_eq!(csv, expected_csv);
}

#[tokio::test]
async fn forget_user_blocks_on_active_plans_then_anonymizes_and_wipes_after_archive() {
    let repo = setup_repo().await;

    repo.upsert_user(
        "host_u",
        "Alice Tan",
        Some("alicetan"),
        Some(true),
        Some("2026-01-01T00:00:00Z"),
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("upsert host_u");
    repo.upsert_user(
        "other_u",
        "Bob Lim",
        Some("boblim"),
        Some(true),
        Some("2026-01-01T00:00:00Z"),
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("upsert other_u");

    repo.create_plan(&sample_plan(
        "p_host_1",
        "chat_1",
        "Netflix",
        "host_u",
        "+65 9123 4567",
    ))
    .await
    .expect("create p_host_1");
    repo.create_plan(&sample_plan(
        "p_other_host",
        "chat_1",
        "iCloud+",
        "other_u",
        "+65 8111 2222",
    ))
    .await
    .expect("create p_other_host");

    repo.upsert_plan_member(
        "p_host_1",
        "host_u",
        MemberStatus::Active,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("add host_u to p_host_1");
    repo.upsert_plan_member(
        "p_other_host",
        "host_u",
        MemberStatus::Active,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("add host_u to p_other_host");
    repo.upsert_plan_member(
        "p_other_host",
        "other_u",
        MemberStatus::Active,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("add other_u to p_other_host");

    // Blocked while hosting an active plan.
    let blocked = repo
        .forget_user("host_u", "2026-02-20T00:00:00Z")
        .await
        .expect("forget blocked");
    assert_eq!(
        blocked,
        ForgetResult::BlockedByActivePlans {
            plan_names: vec!["Netflix".to_owned()],
        }
    );

    // User profile and memberships remain untouched while blocked.
    let still_alice = repo
        .get_user("host_u")
        .await
        .expect("get host_u")
        .expect("host_u exists");
    assert_eq!(still_alice.display_name, "Alice Tan");
    assert!(still_alice.dm_enabled);

    // Archive the hosted plan, then forget_user succeeds.
    repo.update_plan(
        "p_host_1",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        "2026-02-20T00:01:00Z",
    )
    .await
    .expect("archive p_host_1");

    let forgotten = repo
        .forget_user("host_u", "2026-02-20T00:02:00Z")
        .await
        .expect("forget_user after archive");
    assert_eq!(forgotten, ForgetResult::Forgotten);

    // User anonymized.
    let anon = repo
        .get_user("host_u")
        .await
        .expect("get forgotten user")
        .expect("user row preserved");
    assert_eq!(anon.display_name, "Former Member");
    assert_eq!(anon.username, None);
    assert!(!anon.dm_enabled);

    // Archived hosted plan proxy wiped and mask redacted.
    let wiped_row = repo
        .executor()
        .query_one(
            "SELECT paynow_proxy_enc, paynow_proxy_mask FROM plans WHERE id = ?",
            &[SqlValue::Text("p_host_1".into())],
        )
        .await
        .expect("query wiped plan")
        .expect("p_host_1 exists");
    assert_eq!(wiped_row.get_str(0).expect("enc"), "");
    assert_eq!(wiped_row.get_str(1).expect("mask"), "REDACTED");

    // Other host's plan proxy is untouched.
    assert_eq!(
        repo.get_decrypted_plan_proxy("p_other_host")
            .await
            .expect("decrypt other plan")
            .expect("proxy exists")
            .value(),
        "+6581112222"
    );

    // User marked removed in all plan_members rows; other_u remains active.
    let host_plan_members = repo
        .list_plan_members("p_host_1")
        .await
        .expect("members p_host_1");
    assert_eq!(host_plan_members[0].status, MemberStatus::Removed);

    let other_plan_members = repo
        .list_plan_members("p_other_host")
        .await
        .expect("members p_other_host");
    let host_u_in_other = other_plan_members
        .iter()
        .find(|m| m.user_id == "host_u")
        .expect("host_u membership");
    let other_u_in_other = other_plan_members
        .iter()
        .find(|m| m.user_id == "other_u")
        .expect("other_u membership");
    assert_eq!(host_u_in_other.status, MemberStatus::Removed);
    assert_eq!(other_u_in_other.status, MemberStatus::Active);
}

#[tokio::test]
async fn forget_user_blocks_on_paused_plans_and_preserves_proxy_until_archived() {
    let repo = setup_repo().await;

    repo.upsert_user(
        "paused_host",
        "Charlie Ong",
        Some("charlieong"),
        Some(true),
        Some("2026-01-01T00:00:00Z"),
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("upsert paused_host");

    repo.create_plan(&sample_plan(
        "p_paused",
        "chat_paused",
        "Spotify Family",
        "paused_host",
        "+65 9222 3333",
    ))
    .await
    .expect("create p_paused");

    repo.update_plan(
        "p_paused",
        &PlanPatch {
            status: Some(PlanStatus::Paused),
            ..PlanPatch::default()
        },
        "2026-02-01T00:00:00Z",
    )
    .await
    .expect("pause p_paused");

    // Hosting a paused plan MUST still block /forget.
    let blocked = repo
        .forget_user("paused_host", "2026-02-20T00:00:00Z")
        .await
        .expect("forget_user on paused plan");
    assert_eq!(
        blocked,
        ForgetResult::BlockedByActivePlans {
            plan_names: vec!["Spotify Family".to_owned()],
        }
    );

    // User profile and encrypted PayNow proxy must remain completely untouched while paused.
    let user_still = repo
        .get_user("paused_host")
        .await
        .expect("get paused_host")
        .expect("paused_host exists");
    assert_eq!(user_still.display_name, "Charlie Ong");
    assert!(user_still.dm_enabled);

    let proxy_still = repo
        .get_decrypted_plan_proxy("p_paused")
        .await
        .expect("decrypt paused plan proxy")
        .expect("proxy must still be intact");
    assert_eq!(proxy_still.value(), "+6592223333");

    // Archiving the paused plan unblocks /forget and redacts its proxy.
    repo.update_plan(
        "p_paused",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        "2026-02-20T00:01:00Z",
    )
    .await
    .expect("archive p_paused");

    let forgotten = repo
        .forget_user("paused_host", "2026-02-20T00:02:00Z")
        .await
        .expect("forget_user after archiving paused plan");
    assert_eq!(forgotten, ForgetResult::Forgotten);

    let wiped_row = repo
        .executor()
        .query_one(
            "SELECT paynow_proxy_enc, paynow_proxy_mask FROM plans WHERE id = ?",
            &[SqlValue::Text("p_paused".into())],
        )
        .await
        .expect("query wiped paused plan")
        .expect("p_paused exists");
    assert_eq!(wiped_row.get_str(0).expect("enc"), "");
    assert_eq!(wiped_row.get_str(1).expect("mask"), "REDACTED");
}

#[tokio::test]
async fn apply_outbox_outcomes_batches_sent_reschedule_and_failed_atomically() {
    let repo = setup_repo().await;

    // Empty batch is a clean no-op.
    settle(&repo, &[])
        .await
        .expect("empty outbox outcomes batch");

    for (id, dedupe) in [
        ("ob_sent", "k_sent"),
        ("ob_retry", "k_retry"),
        ("ob_fail", "k_fail"),
    ] {
        assert!(
            repo.enqueue_outbox(
                id,
                dedupe,
                "-1001",
                "sendMessage",
                r#"{"text":"hi"}"#,
                "2026-02-15T01:00:00Z",
            )
            .await
            .expect("enqueue outbox item")
        );
    }

    let outcomes = [
        OutboxOutcome::Sent {
            id: "ob_sent".to_owned(),
            now_iso: "2026-02-15T01:00:10Z".to_owned(),
        },
        OutboxOutcome::Reschedule {
            id: "ob_retry".to_owned(),
            next_attempt_at: "2026-02-15T01:05:00Z".to_owned(),
            error: "429 Retry After".to_owned(),
            unsure: false,
            mark_failed: false,
        },
        OutboxOutcome::Reschedule {
            id: "ob_fail".to_owned(),
            next_attempt_at: "2026-02-15T01:00:10Z".to_owned(),
            error: "403 Bot Blocked".to_owned(),
            unsure: false,
            mark_failed: true,
        },
    ];

    settle(&repo, &outcomes)
        .await
        .expect("apply_outbox_outcomes");

    // Before 01:05:00Z nothing is due.
    assert!(
        repo.claim_due_outbox("2026-02-15T01:04:59Z", 10)
            .await
            .expect("claim before retry time")
            .is_empty()
    );

    // At 01:05:00Z only ob_retry is due, with attempts == 1 and last_error recorded.
    let due = repo
        .claim_due_outbox("2026-02-15T01:05:00Z", 10)
        .await
        .expect("claim at retry time");
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, "ob_retry");
    assert_eq!(due[0].status, "pending");
    assert_eq!(due[0].attempts, 1);
    assert_eq!(due[0].last_error.as_deref(), Some("429 Retry After"));

    // Verify raw states of ob_sent and ob_fail.
    let sent_row = repo
        .executor()
        .query_one(
            "SELECT status, sent_at FROM outbox_messages WHERE id = ?",
            &[SqlValue::Text("ob_sent".into())],
        )
        .await
        .expect("query ob_sent")
        .expect("ob_sent exists");
    assert_eq!(sent_row.get_str(0).expect("status"), "sent");
    assert_eq!(
        sent_row.get_opt_str(1).expect("sent_at"),
        Some("2026-02-15T01:00:10Z")
    );

    let fail_row = repo
        .executor()
        .query_one(
            "SELECT status, attempts, last_error FROM outbox_messages WHERE id = ?",
            &[SqlValue::Text("ob_fail".into())],
        )
        .await
        .expect("query ob_fail")
        .expect("ob_fail exists");
    assert_eq!(fail_row.get_str(0).expect("status"), "failed");
    assert_eq!(fail_row.get_i64(1).expect("attempts"), 1);
    assert_eq!(
        fail_row.get_opt_str(2).expect("last_error"),
        Some("403 Bot Blocked")
    );
}

#[tokio::test]
async fn export_chat_ledger_csv_neutralizes_formula_injection_in_text_fields() {
    let cases = [
        (
            r#"=HYPERLINK("http://evil")"#,
            r#""'=HYPERLINK(""http://evil"")""#,
            "@SUM(1+1)",
            "'@SUM(1+1)",
            -1200_i64,
        ),
        ("-1+1", "'-1+1", "+2+2", "'+2+2", 500_i64),
        ("\tcmd", "'\tcmd", "\r\n=1+1", "\"'\r\n=1+1\"", 0_i64),
        (
            "\n=1+1",
            "\"'\n=1+1\"",
            " =SUM(A1:A2)",
            "' =SUM(A1:A2)",
            100_i64,
        ),
    ];

    let rows = cases
        .iter()
        .enumerate()
        .map(
            |(idx, (plan_name, _, note, _, amount_cents))| ExportedLedgerRow {
                plan_id: format!("p{idx}"),
                plan_name: (*plan_name).to_owned(),
                proxy_mask: "+65 **** 4567".to_owned(),
                entry_id: format!("e{idx}"),
                cycle_id: None,
                member_user_id: "u1".to_owned(),
                kind: "adjustment".to_owned(),
                amount_cents: *amount_cents,
                note: Some((*note).to_owned()),
                created_at: "2026-02-15T00:00:00Z".to_owned(),
            },
        )
        .collect();

    let export = ChatLedgerExport {
        chat_id: "chat_formula".to_owned(),
        rows,
    };
    let csv = export.to_csv();

    let mut expected = String::from(
        "plan_id,plan_name,proxy_mask,entry_id,cycle_id,member_user_id,kind,amount_cents,note,created_at\r\n",
    );
    for (idx, (_, expected_name, _, expected_note, amount_cents)) in cases.iter().enumerate() {
        expected.push_str(&format!(
            "p{idx},{expected_name},+65 **** 4567,e{idx},,u1,adjustment,{amount_cents},{expected_note},2026-02-15T00:00:00Z\r\n"
        ));
    }

    assert_eq!(csv, expected);
}

#[tokio::test]
async fn forget_user_purges_pending_dm_outbox_and_cross_chat_setup_sessions_only() {
    let repo = setup_repo().await;

    repo.upsert_user(
        "u1",
        "Alice",
        Some("alice"),
        Some(true),
        Some("2026-01-01T00:00:00Z"),
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("upsert u1");

    // Enqueue pending DM for u1, already-sent DM for u1, group message, and DM for u2.
    assert!(
        repo.enqueue_outbox(
            "ob_u1_pending",
            "k1",
            "u1",
            "sendMessage",
            r#"{"text":"rem"}"#,
            "2026-02-15T01:00:00Z",
        )
        .await
        .expect("enqueue u1 pending")
    );
    assert!(
        repo.enqueue_outbox(
            "ob_u1_sent",
            "k2",
            "u1",
            "sendMessage",
            r#"{"text":"old"}"#,
            "2026-02-15T01:00:00Z",
        )
        .await
        .expect("enqueue u1 sent")
    );
    settle(&repo, &[sent("ob_u1_sent", "2026-02-15T01:01:00Z")])
        .await
        .expect("mark u1 sent");
    assert!(
        repo.enqueue_outbox(
            "ob_group",
            "k3",
            "-100123",
            "sendMessage",
            r#"{"text":"group"}"#,
            "2026-02-15T01:00:00Z",
        )
        .await
        .expect("enqueue group")
    );
    assert!(
        repo.enqueue_outbox(
            "ob_u2_pending",
            "k4",
            "u2",
            "sendMessage",
            r#"{"text":"u2"}"#,
            "2026-02-15T01:00:00Z",
        )
        .await
        .expect("enqueue u2")
    );

    // Save setup sessions across multiple chats for u1 plus unrelated and suffix-colliding users.
    for key in [
        "-1001:u1",
        "-1002:u1",
        "dm:u1",
        "-1001:u10",
        "-1001:other_u1",
        "-1001:u2",
    ] {
        repo.save_setup_session(key, "newplan", "{}", "2026-02-20T00:00:00Z")
            .await
            .expect("save setup session");
    }

    let result = repo
        .forget_user("u1", "2026-02-15T02:00:00Z")
        .await
        .expect("forget_user u1");
    assert_eq!(result, ForgetResult::Forgotten);

    let remaining_outbox: Vec<String> = repo
        .executor()
        .query_all("SELECT id FROM outbox_messages ORDER BY id ASC", &[])
        .await
        .expect("query outbox")
        .iter()
        .map(|row| row.get_str(0).expect("id").to_owned())
        .collect();
    assert_eq!(
        remaining_outbox,
        vec!["ob_group", "ob_u1_sent", "ob_u2_pending"]
    );

    let remaining_sessions: Vec<String> = repo
        .executor()
        .query_all("SELECT key FROM setup_sessions ORDER BY key ASC", &[])
        .await
        .expect("query setup_sessions")
        .iter()
        .map(|row| row.get_str(0).expect("key").to_owned())
        .collect();
    assert_eq!(
        remaining_sessions,
        vec!["-1001:other_u1", "-1001:u10", "-1001:u2"]
    );
}

#[tokio::test]
async fn claim_due_outbox_with_lease_prevents_duplicate_claims_until_expiry() {
    let repo = setup_repo().await;

    assert!(
        repo.enqueue_outbox(
            "ob_lease_1",
            "kl_1",
            "u1",
            "sendMessage",
            r#"{"text":"1"}"#,
            "2026-02-15T01:00:00Z",
        )
        .await
        .expect("enqueue ob_lease_1")
    );
    assert!(
        repo.enqueue_outbox(
            "ob_lease_2",
            "kl_2",
            "u2",
            "sendMessage",
            r#"{"text":"2"}"#,
            "2026-02-15T01:01:00Z",
        )
        .await
        .expect("enqueue ob_lease_2")
    );

    assert!(
        repo.claim_due_outbox_with_lease("2026-02-15T01:02:00Z", "2026-02-15T01:05:00Z", 0)
            .await
            .expect("limit 0")
            .is_empty()
    );

    let first_claim = repo
        .claim_due_outbox_with_lease("2026-02-15T01:02:00Z", "2026-02-15T01:05:00Z", 1)
        .await
        .expect("first leased claim");
    assert_eq!(first_claim.len(), 1);
    assert_eq!(first_claim[0].id, "ob_lease_1");
    assert_eq!(first_claim[0].next_attempt_at, "2026-02-15T01:05:00Z");

    // Second caller during the lease window gets only the unleased item, not ob_lease_1.
    let second_claim = repo
        .claim_due_outbox_with_lease("2026-02-15T01:02:30Z", "2026-02-15T01:05:30Z", 10)
        .await
        .expect("second leased claim");
    assert_eq!(second_claim.len(), 1);
    assert_eq!(second_claim[0].id, "ob_lease_2");

    // Third caller while both leases are active gets nothing.
    let third_claim = repo
        .claim_due_outbox_with_lease("2026-02-15T01:04:59Z", "2026-02-15T01:08:00Z", 10)
        .await
        .expect("third leased claim");
    assert!(third_claim.is_empty());

    // Once ob_lease_1's lease expires at 01:05:00Z, it can be reclaimed.
    let reclaimed = repo
        .claim_due_outbox_with_lease("2026-02-15T01:05:00Z", "2026-02-15T01:08:00Z", 10)
        .await
        .expect("reclaim expired lease");
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0].id, "ob_lease_1");
}

#[tokio::test]
async fn apply_outbox_outcomes_and_disable_dms_updates_outbox_and_users_in_one_batch() {
    let repo = setup_repo().await;

    repo.apply_outbox_outcomes_and_disable_dms(&[], &[], "2026-02-15T01:00:00Z")
        .await
        .expect("empty batch is no-op");

    for uid in ["dm_u1", "dm_u2", "dm_u3"] {
        repo.upsert_user(uid, uid, None, Some(true), None, "2026-01-01T00:00:00Z")
            .await
            .expect("upsert user");
    }

    for (id, dedupe, chat_id) in [
        ("ob_ok", "dk_ok", "dm_u3"),
        ("ob_403_1", "dk_403_1", "dm_u1"),
        ("ob_403_2", "dk_403_2", "dm_u2"),
    ] {
        assert!(
            repo.enqueue_outbox(
                id,
                dedupe,
                chat_id,
                "sendMessage",
                r#"{"text":"rem"}"#,
                "2026-02-15T01:00:00Z",
            )
            .await
            .expect("enqueue outbox")
        );
    }

    let outcomes = [
        OutboxOutcome::Sent {
            id: "ob_ok".to_owned(),
            now_iso: "2026-02-15T01:00:10Z".to_owned(),
        },
        OutboxOutcome::Reschedule {
            id: "ob_403_1".to_owned(),
            next_attempt_at: "2026-02-15T01:00:10Z".to_owned(),
            error: "403 Forbidden".to_owned(),
            unsure: false,
            mark_failed: true,
        },
        OutboxOutcome::Reschedule {
            id: "ob_403_2".to_owned(),
            next_attempt_at: "2026-02-15T01:05:00Z".to_owned(),
            error: "429 Too Many Requests".to_owned(),
            unsure: false,
            mark_failed: false,
        },
    ];
    let disable_ids = vec!["dm_u1".to_owned(), "dm_u2".to_owned()];

    repo.apply_outbox_outcomes_and_disable_dms(&outcomes, &disable_ids, "2026-02-15T01:00:10Z")
        .await
        .expect("combined batch");

    assert!(
        !repo
            .get_user("dm_u1")
            .await
            .expect("u1")
            .expect("exists")
            .dm_enabled
    );
    assert!(
        !repo
            .get_user("dm_u2")
            .await
            .expect("u2")
            .expect("exists")
            .dm_enabled
    );
    assert!(
        repo.get_user("dm_u3")
            .await
            .expect("u3")
            .expect("exists")
            .dm_enabled
    );

    let ok_status = repo
        .executor()
        .query_one("SELECT status FROM outbox_messages WHERE id = 'ob_ok'", &[])
        .await
        .expect("query ob_ok")
        .expect("exists");
    assert_eq!(ok_status.get_str(0).expect("status"), "sent");

    let failed_status = repo
        .executor()
        .query_one(
            "SELECT status, attempts FROM outbox_messages WHERE id = 'ob_403_1'",
            &[],
        )
        .await
        .expect("query ob_403_1")
        .expect("exists");
    assert_eq!(failed_status.get_str(0).expect("status"), "failed");
    assert_eq!(failed_status.get_i64(1).expect("attempts"), 1);

    let retry_due = repo
        .claim_due_outbox("2026-02-15T01:05:00Z", 10)
        .await
        .expect("claim retry");
    assert_eq!(retry_due.len(), 1);
    assert_eq!(retry_due[0].id, "ob_403_2");
}

#[tokio::test]
async fn record_reminders_is_idempotent_and_handles_empty() {
    let repo = setup_repo().await;

    remind(&repo, &[]).await.expect("empty batch");

    remind(
        &repo,
        &[
            ("plan_b", "cyc_b", "u1", 7, "2026-02-08T09:00:00Z"),
            ("plan_b", "cyc_b", "u1", 7, "2026-02-08T09:05:00Z"),
            ("plan_b", "cyc_b", "u1", 3, "2026-02-12T09:00:00Z"),
            ("plan_b", "cyc_b", "u2", 0, "2026-02-15T09:00:00Z"),
        ],
    )
    .await
    .expect("batch insert reminders");

    let sent = repo
        .list_sent_reminder_offsets("cyc_b")
        .await
        .expect("list sent offsets");
    assert_eq!(
        sent.into_keys().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            ("u1".to_owned(), 3),
            ("u1".to_owned(), 7),
            ("u2".to_owned(), 0),
        ])
    );
}

#[tokio::test]
async fn purge_expired_removes_only_expired_and_boundary_rows() {
    let repo = setup_repo().await;

    repo.save_setup_session("s_old", "newplan", "{}", "2026-02-15T00:59:59Z")
        .await
        .expect("save s_old");
    repo.save_setup_session("s_boundary", "newplan", "{}", "2026-02-15T01:00:00Z")
        .await
        .expect("save s_boundary");
    repo.save_setup_session("s_live", "newplan", "{}", "2026-02-15T01:00:01Z")
        .await
        .expect("save s_live");

    repo.purge_expired("2026-02-15T01:00:00Z", "2025-11-17T01:00:00Z")
        .await
        .expect("purge expired");

    assert_eq!(
        repo.get_setup_session("s_old", "2026-02-15T00:00:00Z")
            .await
            .expect("get s_old"),
        None
    );
    assert_eq!(
        repo.get_setup_session("s_boundary", "2026-02-15T00:00:00Z")
            .await
            .expect("get s_boundary"),
        None
    );
    assert!(
        repo.get_setup_session("s_live", "2026-02-15T01:00:00Z")
            .await
            .expect("get s_live")
            .is_some()
    );
}

#[tokio::test]
async fn late_reschedule_on_already_sent_outbox_row_leaves_it_sent() {
    let repo = setup_repo().await;

    assert!(
        repo.enqueue_outbox(
            "ob_race",
            "dk_race",
            "u1",
            "sendMessage",
            r#"{"text":"hello"}"#,
            "2026-02-15T01:00:00Z",
        )
        .await
        .expect("enqueue ob_race")
    );

    // Worker 2 wins after lease expiry and marks row sent.
    settle(&repo, &[sent("ob_race", "2026-02-15T01:02:00Z")])
        .await
        .expect("mark sent");

    // Stale Worker 1 attempts late Reschedule / Sent updates via direct and batched paths.
    settle(
        &repo,
        &[retry(
            "ob_race",
            "2026-02-15T01:03:00Z",
            "stale timeout",
            false,
        )],
    )
    .await
    .expect("late direct reschedule");
    repo.apply_outbox_outcomes_and_disable_dms(
        &[
            OutboxOutcome::Reschedule {
                id: "ob_race".to_owned(),
                next_attempt_at: "2026-02-15T01:04:00Z".to_owned(),
                error: "stale batch retry".to_owned(),
                unsure: false,
                mark_failed: false,
            },
            OutboxOutcome::Reschedule {
                id: "ob_race".to_owned(),
                next_attempt_at: "2026-02-15T01:05:00Z".to_owned(),
                error: "stale batch fail".to_owned(),
                unsure: false,
                mark_failed: true,
            },
            OutboxOutcome::Sent {
                id: "ob_race".to_owned(),
                now_iso: "2026-02-15T09:00:00Z".to_owned(),
            },
        ],
        &[],
        "2026-02-15T01:05:00Z",
    )
    .await
    .expect("late batch outcomes");

    let row = repo
        .executor()
        .query_one(
            "SELECT status, attempts, last_error, sent_at FROM outbox_messages WHERE id = ?",
            &[SqlValue::Text("ob_race".into())],
        )
        .await
        .expect("query ob_race")
        .expect("ob_race exists");
    assert_eq!(row.get_str(0).expect("status"), "sent");
    assert_eq!(row.get_i64(1).expect("attempts"), 0);
    assert_eq!(row.get_opt_str(2).expect("last_error"), None);
    assert_eq!(
        row.get_opt_str(3).expect("sent_at"),
        Some("2026-02-15T01:02:00Z")
    );

    // Must not be reclaimable.
    assert!(
        repo.claim_due_outbox("2026-02-15T02:00:00Z", 10)
            .await
            .expect("claim due")
            .is_empty()
    );
}

#[tokio::test]
async fn forget_user_avoids_like_wildcards_and_clears_claim_proof_file_ids() {
    use ledger_core::{ClaimStatus, PaymentClaim};

    let repo = setup_repo().await;

    for uid in ["u_1", "uX1", "u%2", "u9992", "host_other"] {
        repo.upsert_user(uid, uid, None, Some(true), None, "2026-01-01T00:00:00Z")
            .await
            .expect("upsert user");
    }

    // Create setup sessions containing LIKE wildcards '_' and '%'.
    for key in [
        "-1001:u_1",
        "-1001:uX1",
        "dm:u%2",
        "dm:u9992",
        "no_colon_u_1",
    ] {
        repo.save_setup_session(key, "newplan", "{}", "2026-02-20T00:00:00Z")
            .await
            .expect("save session");
    }

    // Create a plan hosted by host_other with payment claims holding proof_file_id.
    repo.create_plan(&sample_plan(
        "p_claims",
        "-1001",
        "Shared Plan",
        "host_other",
        "+65 9123 4567",
    ))
    .await
    .expect("create plan");

    let c_u1 = PaymentClaim {
        id: "clm_u1".to_owned(),
        plan_id: "p_claims".to_owned(),
        member_user_id: "u_1".to_owned(),
        amount_cents: 1000,
        proof_file_id: Some("tg_photo_secret_u1".to_owned()),
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-02-01T00:00:00Z".to_owned(),
        reviewed_at: None,
    };
    let c_ux1 = PaymentClaim {
        id: "clm_ux1".to_owned(),
        plan_id: "p_claims".to_owned(),
        member_user_id: "uX1".to_owned(),
        amount_cents: 1000,
        proof_file_id: Some("tg_photo_keep_ux1".to_owned()),
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-02-01T00:00:00Z".to_owned(),
        reviewed_at: None,
    };
    assert!(repo.create_pending_claim(&c_u1).await.expect("c_u1"));
    assert!(repo.create_pending_claim(&c_ux1).await.expect("c_ux1"));

    // Verify host_other's own claim proof_file_id is NOT wiped when forget_user is blocked.
    let c_host = PaymentClaim {
        id: "clm_host".to_owned(),
        plan_id: "p_claims".to_owned(),
        member_user_id: "host_other".to_owned(),
        amount_cents: 500,
        proof_file_id: Some("tg_photo_host".to_owned()),
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-02-01T00:00:00Z".to_owned(),
        reviewed_at: None,
    };
    assert!(repo.create_pending_claim(&c_host).await.expect("c_host"));
    assert!(matches!(
        repo.forget_user("host_other", "2026-02-15T00:00:00Z")
            .await
            .expect("blocked forget"),
        ForgetResult::BlockedByActivePlans { .. }
    ));
    assert_eq!(
        repo.get_claim("clm_host")
            .await
            .expect("get clm_host")
            .expect("exists")
            .proof_file_id
            .as_deref(),
        Some("tg_photo_host")
    );

    // Forget u_1 and u%2 -> must NOT delete uX1 or u9992 setup sessions!
    assert_eq!(
        repo.forget_user("u_1", "2026-02-15T00:00:00Z")
            .await
            .expect("forget u_1"),
        ForgetResult::Forgotten
    );
    assert_eq!(
        repo.forget_user("u%2", "2026-02-15T00:00:00Z")
            .await
            .expect("forget u%2"),
        ForgetResult::Forgotten
    );

    let remaining_sessions: Vec<String> = repo
        .executor()
        .query_all("SELECT key FROM setup_sessions ORDER BY key ASC", &[])
        .await
        .expect("query sessions")
        .iter()
        .map(|row| row.get_str(0).expect("key").to_owned())
        .collect();
    assert_eq!(
        remaining_sessions,
        vec!["-1001:uX1", "dm:u9992", "no_colon_u_1"]
    );

    // u_1's proof_file_id is nulled; uX1's proof_file_id is intact.
    assert_eq!(
        repo.get_claim("clm_u1")
            .await
            .expect("get clm_u1")
            .expect("exists")
            .proof_file_id,
        None
    );
    assert_eq!(
        repo.get_claim("clm_ux1")
            .await
            .expect("get clm_ux1")
            .expect("exists")
            .proof_file_id
            .as_deref(),
        Some("tg_photo_keep_ux1")
    );
}

#[tokio::test]
async fn timestamped_claim_outbox_rows_follow_move_drop_and_forget() {
    let repo = setup_repo().await;
    let now = "2026-02-15T00:00:00Z";
    repo.upsert_user("host_1", "Host", None, Some(true), None, now)
        .await
        .expect("host");
    repo.upsert_user("mem_1", "Member", None, Some(true), None, now)
        .await
        .expect("mem");
    repo.create_plan(&sample_plan(
        "p_claim",
        "-1001",
        "Plan",
        "host_1",
        "+6591234567",
    ))
    .await
    .expect("plan");
    repo.create_pending_claim(&ledger_core::PaymentClaim {
        id: "clm_retry".to_owned(),
        plan_id: "p_claim".to_owned(),
        member_user_id: "mem_1".to_owned(),
        amount_cents: 500,
        proof_file_id: None,
        status: ledger_core::ClaimStatus::Pending,
        reviewed_by: None,
        created_at: now.to_owned(),
        reviewed_at: None,
    })
    .await
    .expect("claim");

    assert!(
        repo.enqueue_outbox(
            "obx_1",
            "claim:clm_retry:1700000000",
            "-1001",
            "sendMessage",
            "",
            now
        )
        .await
        .expect("enqueue")
    );
    assert!(
        repo.is_message_waiting("claim:clm_retry")
            .await
            .expect("waiting")
    );

    // move_plan migrates claim:{id}:{ts} outbox rows too.
    repo.move_plan("p_claim", "-1001", "-1002", None, now)
        .await
        .expect("move_plan");
    let chat = repo
        .executor()
        .query_one(
            "SELECT chat_id FROM outbox_messages WHERE id = 'obx_1'",
            &[],
        )
        .await
        .expect("query")
        .expect("row")
        .get_str(0)
        .expect("chat_id")
        .to_owned();
    assert_eq!(chat, "-1002");

    // drop_waiting_message clears timestamped retries.
    repo.drop_waiting_message("claim:clm_retry")
        .await
        .expect("drop");
    assert!(
        !repo
            .is_message_waiting("claim:clm_retry")
            .await
            .expect("not waiting")
    );

    // forget_user clears queued payload_json PII on claim:{id}:{ts} outbox rows for the erased member.
    assert!(
        repo.enqueue_outbox(
            "obx_2",
            "claim:clm_retry:1700000100",
            "host_1",
            "sendMessage",
            "{\"text\":\"Member PII\"}",
            now
        )
        .await
        .expect("enqueue 2")
    );
    assert_eq!(
        repo.forget_user("mem_1", "2026-02-16T00:00:00Z")
            .await
            .expect("forget"),
        ForgetResult::Forgotten
    );
    let wiped_payload = repo
        .executor()
        .query_one(
            "SELECT payload_json FROM outbox_messages WHERE id = 'obx_2'",
            &[],
        )
        .await
        .expect("query")
        .expect("row")
        .get_str(0)
        .expect("payload")
        .to_owned();
    assert_eq!(
        wiped_payload, "",
        "expected claim retry outbox payload_json cleared on forget_user"
    );
}

#[tokio::test]
async fn outbox_exact_waiting_release_guard_and_card_refresh_helpers() {
    let repo = setup_repo().await;
    let now = "2026-02-15T00:00:00Z";
    let mut plan = sample_plan("p_hlp", "-1009", "Apple One", "host_1", "+65 9123 4567");
    plan.chat_title = Some("Family".to_owned());
    repo.create_plan(&plan).await.expect("create plan");

    // latest_paynow_mask_of_host reads masked proxy without decrypting.
    assert_eq!(
        repo.latest_paynow_mask_of_host("host_1")
            .await
            .expect("mask")
            .as_deref(),
        Some("+65 **** 4567")
    );
    assert_eq!(
        repo.latest_paynow_mask_of_host("nobody")
            .await
            .expect("no mask"),
        None
    );

    // list_group_plans_for_card_refresh includes archived plans that still have a summary_message_id.
    repo.executor()
        .execute(
            "INSERT INTO billing_cycles (id, plan_id, cycle_key, cycle_index, due_date, total_cents, summary_message_id, created_at)
             VALUES ('cyc_hlp', 'p_hlp', '2026-02', 0, '2026-02-15', 1000, 999, ?)",
            &[SqlValue::Text(now.to_owned())],
        )
        .await
        .expect("insert cycle");
    repo.executor()
        .execute(
            "UPDATE plans SET status = 'archived' WHERE id = 'p_hlp'",
            &[],
        )
        .await
        .expect("archive");
    repo.upsert_plan_member("p_hlp", "u1", MemberStatus::Active, now)
        .await
        .expect("member");
    let cards = repo
        .list_group_plans_for_card_refresh("u1")
        .await
        .expect("card refresh list");
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].plan.id, "p_hlp");

    // is_exact_message_waiting only matches the exact dedupe_key, not suffixed retries.
    assert!(
        repo.enqueue_outbox(
            "obx_miss_1",
            "miss:bill:p_hlp:2026-02:u1",
            "host_1",
            "sendMessage",
            r#"{"chat_id":"host_1","text":"hi"}"#,
            now,
        )
        .await
        .expect("enqueue")
    );
    assert!(
        repo.is_message_waiting("miss:bill:p_hlp:2026-02")
            .await
            .expect("prefix match")
    );
    assert!(
        !repo
            .is_exact_message_waiting("miss:bill:p_hlp:2026-02")
            .await
            .expect("exact mismatch")
    );
    assert!(
        repo.is_exact_message_waiting("miss:bill:p_hlp:2026-02:u1")
            .await
            .expect("exact match")
    );

    // OutboxOutcome::Release must NOT resurrect a permanently failed row.
    repo.apply_outbox_outcomes_and_disable_dms(
        &[OutboxOutcome::Reschedule {
            id: "obx_miss_1".to_owned(),
            next_attempt_at: now.to_owned(),
            error: "permanent error".to_owned(),
            unsure: false,
            mark_failed: true,
        }],
        &[],
        now,
    )
    .await
    .expect("mark failed");
    repo.apply_outbox_outcomes_and_disable_dms(
        &[OutboxOutcome::Release {
            id: "obx_miss_1".to_owned(),
            next_attempt_at: "2026-02-15T00:05:00Z".to_owned(),
        }],
        &[],
        now,
    )
    .await
    .expect("release");
    let status = repo
        .executor()
        .query_one(
            "SELECT status FROM outbox_messages WHERE id = 'obx_miss_1'",
            &[],
        )
        .await
        .expect("query")
        .expect("row")
        .get_str(0)
        .expect("status")
        .to_owned();
    assert_eq!(status, "failed");
}
