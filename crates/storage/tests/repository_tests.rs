use ledger_core::{
    Cadence, CivilDate, ClaimStatus, LedgerEntry, LedgerEntryKind, MemberStatus, PaymentClaim,
    PlanStatus, RoundingMode,
};
use paynow_qr::{PayNowProxy, ProxyKind};
use storage::{
    CenvyRepository, CreatePlanInput, OutboxOutcome, PlanPatch, ProxyCipher, RecordCycleInput,
    RecordCycleOutcome, SqlExecutor, SqlValue, SqliteExecutor, StorageError, run_migrations,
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

fn sample_plan_input(id: &str, chat_id: &str, next_bill_date: CivilDate) -> CreatePlanInput {
    CreatePlanInput {
        id: id.to_owned(),
        chat_id: chat_id.to_owned(),
        chat_title: None,
        name: "Netflix Family".to_owned(),
        host_user_id: "host_1".to_owned(),
        proxy: PayNowProxy::parse("+65 9123 4567").expect("valid sg mobile"),
        total_cents: 2598,
        cadence: Cadence::Monthly,
        anchor_day: 15,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![0, 3, 7, 14],
        next_bill_date,
        now_iso: "2026-01-01T00:00:00Z".to_owned(),
    }
}

/// Saves a bill after making the plan match it, and returns whether it was new.
async fn record_cycle(
    repo: &CenvyRepository<SqliteExecutor>,
    input: &RecordCycleInput,
) -> Result<bool, StorageError> {
    repo.executor()
        .execute(
            "UPDATE plans SET total_cents = ?, next_bill_date = ?, cycle_count = ? WHERE id = ?
             AND NOT EXISTS (SELECT 1 FROM billing_cycles WHERE plan_id = plans.id AND cycle_key = ?)",
            &[
                SqlValue::Int(i64::try_from(input.total_cents).expect("total")),
                SqlValue::Text(input.due_date.to_string()),
                SqlValue::Int(i64::try_from(input.cycle_index).expect("index")),
                SqlValue::Text(input.plan_id.clone()),
                SqlValue::Text(input.cycle_key.clone()),
            ],
        )
        .await?;
    let snapshot = repo.billing_snapshot(&input.plan_id).await?;
    let input = RecordCycleInput {
        snapshot: snapshot.expect("plan"),
        ..input.clone()
    };
    let outcome = repo.record_cycle_with_messages(&input, &[]).await?;
    assert_ne!(outcome, RecordCycleOutcome::Changed);
    Ok(outcome == RecordCycleOutcome::Recorded)
}

#[tokio::test]
async fn upsert_user_preserves_dm_enabled_when_none_and_set_dm_disabled_works() {
    let repo = setup_repo().await;

    assert_eq!(repo.get_user("u1").await.expect("get missing user"), None);

    repo.upsert_user(
        "u1",
        "Alice Tan",
        Some("alicetan"),
        Some(true),
        Some("2026-01-01T08:00:00Z"),
        "2026-01-01T08:00:00Z",
    )
    .await
    .expect("initial upsert_user");

    let initial = repo
        .get_user("u1")
        .await
        .expect("get u1")
        .expect("u1 must exist");
    assert_eq!(initial.telegram_user_id, "u1");
    assert_eq!(initial.display_name, "Alice Tan");
    assert_eq!(initial.username.as_deref(), Some("alicetan"));
    assert!(initial.dm_enabled);
    assert_eq!(
        initial.privacy_accepted_at.as_deref(),
        Some("2026-01-01T08:00:00Z")
    );

    // Subsequent group interaction passes dm_enabled = None and privacy_accepted_at = None;
    // must NOT overwrite opted-in dm_enabled = true or existing privacy_accepted_at.
    repo.upsert_user(
        "u1",
        "Alice T.",
        Some("alice_new"),
        None,
        None,
        "2026-01-02T09:00:00Z",
    )
    .await
    .expect("group upsert_user");

    let after_group = repo
        .get_user("u1")
        .await
        .expect("get u1 after group")
        .expect("u1 exists");
    assert_eq!(after_group.display_name, "Alice T.");
    assert_eq!(after_group.username.as_deref(), Some("alice_new"));
    assert!(
        after_group.dm_enabled,
        "dm_enabled must remain true when updated with None"
    );
    assert_eq!(
        after_group.privacy_accepted_at.as_deref(),
        Some("2026-01-01T08:00:00Z")
    );

    // Explicit disable via set_user_dm_enabled(false)
    repo.set_user_dm_enabled("u1", false, "2026-01-03T10:00:00Z")
        .await
        .expect("disable dm");

    let after_disable = repo
        .get_user("u1")
        .await
        .expect("get u1 after disable")
        .expect("u1 exists");
    assert!(!after_disable.dm_enabled);

    // New user created from group message with dm_enabled = None defaults to false
    repo.upsert_user("u2", "Bob", None, None, None, "2026-01-03T10:00:00Z")
        .await
        .expect("insert u2");
    let u2 = repo
        .get_user("u2")
        .await
        .expect("get u2")
        .expect("u2 exists");
    assert!(!u2.dm_enabled);
    assert_eq!(u2.privacy_accepted_at, None);
}

#[tokio::test]
async fn create_plan_encrypts_proxy_round_trips_and_update_plan_reencrypts() {
    let repo = setup_repo().await;
    let due = CivilDate::new(2026, 2, 15).expect("valid date");
    let input = sample_plan_input("plan_1", "-100123456", due);

    let created = repo.create_plan(&input).await.expect("create_plan");
    assert_eq!(created.plan.id, "plan_1");
    assert_eq!(created.plan.chat_id, "-100123456");
    assert_eq!(created.plan.status, PlanStatus::Active);
    assert_eq!(created.plan.cycle_count, 0);
    assert_eq!(created.paynow_proxy_type, ProxyKind::Mobile);
    assert_eq!(created.paynow_proxy_mask, "+65 **** 4567");

    // Raw database column MUST NOT contain plaintext phone digits.
    let raw_row = repo
        .executor()
        .query_one(
            "SELECT paynow_proxy_enc, paynow_proxy_mask FROM plans WHERE id = ?",
            &[SqlValue::Text("plan_1".into())],
        )
        .await
        .expect("raw query")
        .expect("plan row");
    let raw_enc = raw_row.get_str(0).expect("enc str").to_owned();
    let raw_mask = raw_row.get_str(1).expect("mask str");
    assert!(!raw_enc.is_empty());
    assert!(!raw_enc.contains("91234567"));
    assert!(!raw_enc.contains("9123"));
    assert_eq!(raw_mask, "+65 **** 4567");

    // get_plan and get_decrypted_plan_proxy round-trip cleanly.
    let fetched = repo
        .get_plan("plan_1")
        .await
        .expect("get_plan")
        .expect("plan exists");
    assert_eq!(fetched, created);

    let decrypted = repo
        .get_decrypted_plan_proxy("plan_1")
        .await
        .expect("decrypt proxy")
        .expect("proxy exists");
    assert_eq!(decrypted, input.proxy);
    assert_eq!(decrypted.value(), "+6591234567");

    assert_eq!(
        repo.get_decrypted_plan_proxy("missing")
            .await
            .expect("missing proxy"),
        None
    );

    // Update plan with new UEN proxy + new name + new amount + rounding mode.
    let new_uen = PayNowProxy::parse("201912345K").expect("valid uen");
    let patch = PlanPatch {
        name: Some("Netflix 4K".to_owned()),
        proxy: Some(new_uen.clone()),
        total_cents: Some(3000),
        cadence: Some(Cadence::Quarterly),
        anchor_day: Some(20),
        rounding_mode: Some(RoundingMode::FairRotation),
        host_participates: Some(false),
        next_bill_date: Some(CivilDate::new(2026, 3, 20).expect("date")),
        status: Some(PlanStatus::Paused),
        ..PlanPatch::default()
    };
    repo.update_plan("plan_1", &patch, "2026-01-10T00:00:00Z")
        .await
        .expect("update_plan");

    let updated = repo
        .get_plan("plan_1")
        .await
        .expect("get updated plan")
        .expect("plan exists");
    assert_eq!(updated.plan.name, "Netflix 4K");
    assert_eq!(updated.plan.total_cents, 3000);
    assert_eq!(updated.plan.cadence, Cadence::Quarterly);
    assert_eq!(updated.plan.anchor_day, 20);
    assert_eq!(updated.plan.rounding_mode, RoundingMode::FairRotation);
    assert!(!updated.plan.host_participates);
    assert_eq!(
        updated.plan.next_bill_date,
        CivilDate::new(2026, 3, 20).expect("date")
    );
    assert_eq!(updated.plan.status, PlanStatus::Paused);
    assert_eq!(updated.paynow_proxy_type, ProxyKind::Uen);
    assert_eq!(updated.paynow_proxy_mask, new_uen.mask());

    let raw_row_after = repo
        .executor()
        .query_one(
            "SELECT paynow_proxy_enc FROM plans WHERE id = ?",
            &[SqlValue::Text("plan_1".into())],
        )
        .await
        .expect("raw query after update")
        .expect("plan row");
    let raw_enc_after = raw_row_after.get_str(0).expect("enc str");
    assert_ne!(raw_enc_after, raw_enc);
    assert!(!raw_enc_after.contains("201912345K"));

    let decrypted_after = repo
        .get_decrypted_plan_proxy("plan_1")
        .await
        .expect("decrypt updated proxy")
        .expect("proxy exists");
    assert_eq!(decrypted_after, new_uen);

    // Updating a nonexistent plan returns NotFound both without and with a proxy patch.
    let err = repo
        .update_plan("nonexistent", &PlanPatch::default(), "2026-01-10T00:00:00Z")
        .await
        .expect_err("missing plan update without proxy must fail");
    assert_eq!(err, StorageError::NotFound);

    let err_with_proxy = repo
        .update_plan(
            "nonexistent",
            &PlanPatch {
                proxy: Some(new_uen),
                ..PlanPatch::default()
            },
            "2026-01-10T00:00:00Z",
        )
        .await
        .expect_err("missing plan update with proxy must fail");
    assert_eq!(err_with_proxy, StorageError::NotFound);
}

#[tokio::test]
async fn plan_members_upsert_and_snooze_preserve_state() {
    let repo = setup_repo().await;
    let plan_input = sample_plan_input("plan_m", "chat_1", CivilDate::new(2026, 2, 1).expect("d"));
    repo.create_plan(&plan_input).await.expect("create plan");

    repo.upsert_plan_member("plan_m", "u1", MemberStatus::Active, "2026-01-01T00:00:00Z")
        .await
        .expect("add u1");
    repo.upsert_plan_member("plan_m", "u2", MemberStatus::Active, "2026-01-01T00:01:00Z")
        .await
        .expect("add u2");

    let snooze = CivilDate::new(2026, 2, 5).expect("snooze date");
    repo.set_member_snooze("plan_m", "u1", snooze, "2026-01-02T00:00:00Z")
        .await
        .expect("snooze u1");

    // Re-upserting status should update status without wiping snooze.
    repo.upsert_plan_member("plan_m", "u1", MemberStatus::Paused, "2026-01-03T00:00:00Z")
        .await
        .expect("pause u1");

    let members = repo
        .list_plan_members("plan_m")
        .await
        .expect("list_plan_members");
    assert_eq!(members.len(), 2);
    assert_eq!(members[0].user_id, "u1");
    assert_eq!(members[0].status, MemberStatus::Paused);
    assert_eq!(members[0].snoozed_until_sgt, Some(snooze));
    assert_eq!(members[1].user_id, "u2");
    assert_eq!(members[1].status, MemberStatus::Active);
    assert_eq!(members[1].snoozed_until_sgt, None);
}

#[tokio::test]
async fn record_cycle_is_idempotent_and_atomic() {
    let repo = setup_repo().await;
    let first_due = CivilDate::new(2026, 2, 15).expect("due");
    let next_due = CivilDate::new(2026, 3, 15).expect("next due");
    let plan_input = sample_plan_input("plan_cycle", "chat_c", first_due);
    repo.create_plan(&plan_input).await.expect("create plan");

    let make_input = |cycle_id: &str, d1: &str, d2: &str| RecordCycleInput {
        snapshot: String::new(),
        charged_ahead_ids: Vec::new(),
        cycle_id: cycle_id.to_owned(),
        plan_id: "plan_cycle".to_owned(),
        cycle_key: "2026-02".to_owned(),
        due_date: first_due,
        total_cents: 2598,
        cycle_index: 0,
        next_bill_date: next_due,
        debits: vec![
            LedgerEntry {
                id: d1.to_owned(),
                plan_id: "plan_cycle".to_owned(),
                cycle_id: Some(cycle_id.to_owned()),
                member_user_id: "u1".to_owned(),
                kind: LedgerEntryKind::Debit,
                amount_cents: 1299,
                note: Some("Feb 2026 cycle".to_owned()),
                actor_user_id: "system".to_owned(),
                created_at: "2026-02-15T01:00:00Z".to_owned(),
            },
            LedgerEntry {
                id: d2.to_owned(),
                plan_id: "plan_cycle".to_owned(),
                cycle_id: Some(cycle_id.to_owned()),
                member_user_id: "u2".to_owned(),
                kind: LedgerEntryKind::Debit,
                amount_cents: 1299,
                note: Some("Feb 2026 cycle".to_owned()),
                actor_user_id: "system".to_owned(),
                created_at: "2026-02-15T01:00:00Z".to_owned(),
            },
        ],
        now_iso: "2026-02-15T01:00:00Z".to_owned(),
    };

    let created_first = record_cycle(&repo, &make_input("cyc_1", "led_1", "led_2"))
        .await
        .expect("first cycle write");
    assert!(created_first);

    repo.apply_outbox_outcomes_and_disable_dms(
        &[OutboxOutcome::BillingCardPosted {
            plan_id: "plan_cycle".to_owned(),
            cycle_key: "2026-02".to_owned(),
            message_id: 987_654,
        }],
        &[],
        "2026-02-15T01:00:00Z",
    )
    .await
    .expect("set summary message id");

    let latest = repo
        .get_latest_cycle("plan_cycle")
        .await
        .expect("get_latest_cycle")
        .expect("cycle exists");
    assert_eq!(latest.id, "cyc_1");
    assert_eq!(latest.cycle_key, "2026-02");
    assert_eq!(latest.due_date, first_due);
    assert_eq!(latest.total_cents, 2598);
    assert_eq!(latest.cycle_index, 0);
    assert_eq!(latest.summary_message_id, Some(987_654));

    // A second tick with the same bill writes nothing, because the plan has moved on.
    let again = make_input("cyc_dup", "led_dup_1", "led_dup_2");
    let outcome = repo
        .record_cycle_with_messages(&again, &[])
        .await
        .expect("second write");
    assert_eq!(outcome, RecordCycleOutcome::Changed);

    // Nor does it if the plan is moved back to the billed month by hand.
    let set_date = |date: CivilDate| PlanPatch {
        next_bill_date: Some(date),
        ..PlanPatch::default()
    };
    let now = "2026-02-15T02:00:00Z";
    repo.update_plan("plan_cycle", &set_date(first_due), now)
        .await
        .expect("move back");
    let again = RecordCycleInput {
        cycle_index: 1,
        snapshot: repo
            .billing_snapshot("plan_cycle")
            .await
            .expect("snapshot")
            .expect("plan"),
        ..again
    };
    let outcome = repo
        .record_cycle_with_messages(&again, &[])
        .await
        .expect("third write");
    assert_eq!(outcome, RecordCycleOutcome::AlreadyBilled);
    repo.update_plan("plan_cycle", &set_date(next_due), now)
        .await
        .expect("move on");

    let entries = repo
        .list_ledger_entries("plan_cycle")
        .await
        .expect("list ledger entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].id, "led_1");
    assert_eq!(entries[1].id, "led_2");

    let plan_after = repo
        .get_plan("plan_cycle")
        .await
        .expect("get plan")
        .expect("plan exists");
    assert_eq!(plan_after.plan.cycle_count, 1);
    assert_eq!(plan_after.plan.next_bill_date, next_due);

    // Direct append_ledger_entry works as well.
    let adj = LedgerEntry {
        id: "led_adj".to_owned(),
        plan_id: "plan_cycle".to_owned(),
        cycle_id: None,
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::Adjustment,
        amount_cents: -100,
        note: Some("Rounding goodwill".to_owned()),
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-02-16T00:00:00Z".to_owned(),
    };
    repo.append_ledger_entry(&adj)
        .await
        .expect("append adjustment");
    let entries_after = repo
        .list_ledger_entries("plan_cycle")
        .await
        .expect("list ledger entries after append");
    assert_eq!(entries_after.len(), 3);
    assert_eq!(entries_after[2], adj);
}

#[tokio::test]
async fn pending_claim_dedupe_and_atomic_transition_with_ledger_entry() {
    let repo = setup_repo().await;
    let plan_input = sample_plan_input(
        "plan_claim",
        "chat_cl",
        CivilDate::new(2026, 2, 1).expect("d"),
    );
    repo.create_plan(&plan_input).await.expect("create plan");

    let claim1 = PaymentClaim {
        id: "claim_1".to_owned(),
        plan_id: "plan_claim".to_owned(),
        member_user_id: "u1".to_owned(),
        amount_cents: 1299,
        proof_file_id: Some("tg_file_abc".to_owned()),
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-02-15T02:00:00Z".to_owned(),
        reviewed_at: None,
    };

    assert!(
        repo.create_pending_claim(&claim1)
            .await
            .expect("first pending claim")
    );

    // Double-tap "I Paid" for same (plan_id, member_user_id) must cleanly return Ok(false).
    let duplicate_claim = PaymentClaim {
        id: "claim_dup".to_owned(),
        created_at: "2026-02-15T02:00:05Z".to_owned(),
        ..claim1.clone()
    };
    assert!(
        !repo
            .create_pending_claim(&duplicate_claim)
            .await
            .expect("second pending claim must return Ok(false)")
    );

    let pending = repo
        .list_pending_claims("plan_claim")
        .await
        .expect("list pending claims");
    assert_eq!(pending, vec![claim1.clone()]);
    assert_eq!(
        repo.get_claim("claim_1").await.expect("get_claim"),
        Some(claim1.clone())
    );
    assert_eq!(
        repo.get_claim("claim_dup").await.expect("get missing dup"),
        None
    );

    // Confirm claim and atomically append PaymentConfirmed ledger entry.
    let confirmed = PaymentClaim {
        status: ClaimStatus::Confirmed,
        reviewed_by: Some("host_1".to_owned()),
        reviewed_at: Some("2026-02-15T03:00:00Z".to_owned()),
        ..claim1.clone()
    };
    let payment_entry = LedgerEntry {
        id: "led_pay_1".to_owned(),
        plan_id: "plan_claim".to_owned(),
        cycle_id: None,
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 1299,
        note: Some("Claim claim_1 confirmed".to_owned()),
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-02-15T03:00:00Z".to_owned(),
    };
    let transitioned = repo
        .apply_claim_transition(&confirmed, Some(&payment_entry))
        .await
        .expect("apply_claim_transition");
    assert!(transitioned);

    assert_eq!(
        repo.get_claim("claim_1").await.expect("get confirmed"),
        Some(confirmed)
    );
    assert!(
        repo.list_pending_claims("plan_claim")
            .await
            .expect("no pending claims left")
            .is_empty()
    );
    assert_eq!(
        repo.list_ledger_entries("plan_claim")
            .await
            .expect("ledger entries"),
        vec![payment_entry.clone()]
    );

    // After confirmation, member can open a new pending claim.
    let claim2 = PaymentClaim {
        id: "claim_2".to_owned(),
        plan_id: "plan_claim".to_owned(),
        member_user_id: "u1".to_owned(),
        amount_cents: 500,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-02-16T02:00:00Z".to_owned(),
        reviewed_at: None,
    };
    assert!(
        repo.create_pending_claim(&claim2)
            .await
            .expect("new pending claim after confirmation")
    );

    // Verify apply_claim_transition rolls back claim update if ledger insert fails (duplicate ID).
    let bad_confirm = PaymentClaim {
        status: ClaimStatus::Confirmed,
        reviewed_by: Some("host_1".to_owned()),
        reviewed_at: Some("2026-02-16T03:00:00Z".to_owned()),
        ..claim2.clone()
    };
    let err = repo
        .apply_claim_transition(&bad_confirm, Some(&payment_entry))
        .await
        .expect_err("duplicate ledger entry id must fail atomically");
    assert_eq!(err, StorageError::UniqueViolation);
    assert_eq!(
        repo.get_claim("claim_2")
            .await
            .expect("claim_2 still pending"),
        Some(claim2)
    );
}

#[tokio::test]
async fn apply_claim_transition_guards_against_duplicate_and_stale_transitions() {
    let repo = setup_repo().await;
    let plan_input = sample_plan_input(
        "plan_claim_race",
        "chat_race",
        CivilDate::new(2026, 2, 1).expect("d"),
    );
    repo.create_plan(&plan_input).await.expect("create plan");

    let claim1 = PaymentClaim {
        id: "claim_race_1".to_owned(),
        plan_id: "plan_claim_race".to_owned(),
        member_user_id: "u1".to_owned(),
        amount_cents: 1299,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-02-15T02:00:00Z".to_owned(),
        reviewed_at: None,
    };
    assert!(
        repo.create_pending_claim(&claim1)
            .await
            .expect("create claim1")
    );

    let confirmed = PaymentClaim {
        status: ClaimStatus::Confirmed,
        reviewed_by: Some("host_1".to_owned()),
        reviewed_at: Some("2026-02-15T03:00:00Z".to_owned()),
        ..claim1.clone()
    };
    let entry_1 = LedgerEntry {
        id: "led_race_1".to_owned(),
        plan_id: "plan_claim_race".to_owned(),
        cycle_id: None,
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 1299,
        note: Some("First confirm".to_owned()),
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-02-15T03:00:00Z".to_owned(),
    };

    assert!(
        repo.apply_claim_transition(&confirmed, Some(&entry_1))
            .await
            .expect("first confirm must succeed")
    );

    // Second confirm attempt on already-confirmed claim with a brand-new ledger_entry.id
    // must return Ok(false) and insert ZERO duplicate ledger entries.
    let duplicate_confirm = PaymentClaim {
        status: ClaimStatus::Confirmed,
        reviewed_by: Some("host_2".to_owned()),
        reviewed_at: Some("2026-02-15T03:00:05Z".to_owned()),
        ..claim1.clone()
    };
    let entry_dup = LedgerEntry {
        id: "led_race_dup".to_owned(),
        created_at: "2026-02-15T03:00:05Z".to_owned(),
        ..entry_1.clone()
    };
    assert!(
        !repo
            .apply_claim_transition(&duplicate_confirm, Some(&entry_dup))
            .await
            .expect("second confirm must return Ok(false)")
    );
    assert_eq!(
        repo.list_ledger_entries("plan_claim_race")
            .await
            .expect("ledger entries"),
        vec![entry_1.clone()]
    );
    assert_eq!(
        repo.get_claim("claim_race_1").await.expect("get claim1"),
        Some(confirmed.clone())
    );

    // Stale reject on already-confirmed claim must return Ok(false) and leave claim + ledger untouched.
    let stale_reject = PaymentClaim {
        status: ClaimStatus::Rejected,
        reviewed_by: Some("host_2".to_owned()),
        reviewed_at: Some("2026-02-15T03:01:00Z".to_owned()),
        ..claim1.clone()
    };
    assert!(
        !repo
            .apply_claim_transition(&stale_reject, None)
            .await
            .expect("stale reject on confirmed claim must return Ok(false)")
    );
    assert_eq!(
        repo.get_claim("claim_race_1").await.expect("get claim1"),
        Some(confirmed)
    );
    assert_eq!(
        repo.list_ledger_entries("plan_claim_race")
            .await
            .expect("ledger entries still single"),
        vec![entry_1.clone()]
    );

    // Create a second pending claim, reject it, then attempt a stale confirm.
    let claim2 = PaymentClaim {
        id: "claim_race_2".to_owned(),
        plan_id: "plan_claim_race".to_owned(),
        member_user_id: "u1".to_owned(),
        amount_cents: 800,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-02-16T02:00:00Z".to_owned(),
        reviewed_at: None,
    };
    assert!(
        repo.create_pending_claim(&claim2)
            .await
            .expect("create claim2")
    );

    let rejected = PaymentClaim {
        status: ClaimStatus::Rejected,
        reviewed_by: Some("host_1".to_owned()),
        reviewed_at: Some("2026-02-16T03:00:00Z".to_owned()),
        ..claim2.clone()
    };
    assert!(
        repo.apply_claim_transition(&rejected, None)
            .await
            .expect("reject pending claim2 must succeed")
    );

    let stale_confirm = PaymentClaim {
        status: ClaimStatus::Confirmed,
        reviewed_by: Some("host_2".to_owned()),
        reviewed_at: Some("2026-02-16T03:00:05Z".to_owned()),
        ..claim2.clone()
    };
    let stale_entry = LedgerEntry {
        id: "led_race_stale".to_owned(),
        plan_id: "plan_claim_race".to_owned(),
        cycle_id: None,
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 800,
        note: Some("Stale confirm".to_owned()),
        actor_user_id: "host_2".to_owned(),
        created_at: "2026-02-16T03:00:05Z".to_owned(),
    };
    assert!(
        !repo
            .apply_claim_transition(&stale_confirm, Some(&stale_entry))
            .await
            .expect("stale confirm on rejected claim must return Ok(false)")
    );
    assert_eq!(
        repo.get_claim("claim_race_2").await.expect("get claim2"),
        Some(rejected)
    );
    assert_eq!(
        repo.list_ledger_entries("plan_claim_race")
            .await
            .expect("no stale ledger entry inserted"),
        vec![entry_1]
    );
}

#[tokio::test]
async fn list_due_active_plans_and_chat_listings_filter_by_status_and_date() {
    let repo = setup_repo().await;
    let today = CivilDate::new(2026, 2, 15).expect("today");
    let yesterday = CivilDate::new(2026, 2, 14).expect("yesterday");
    let tomorrow = CivilDate::new(2026, 2, 16).expect("tomorrow");

    repo.create_plan(&sample_plan_input("p_active_past", "chat_1", yesterday))
        .await
        .expect("p_active_past");
    repo.create_plan(&sample_plan_input("p_active_today", "chat_1", today))
        .await
        .expect("p_active_today");
    repo.create_plan(&sample_plan_input("p_active_future", "chat_1", tomorrow))
        .await
        .expect("p_active_future");
    repo.create_plan(&sample_plan_input("p_paused_due", "chat_1", yesterday))
        .await
        .expect("p_paused_due");
    repo.create_plan(&sample_plan_input("p_archived_due", "chat_1", yesterday))
        .await
        .expect("p_archived_due");
    repo.create_plan(&sample_plan_input("p_other_chat", "chat_2", today))
        .await
        .expect("p_other_chat");

    repo.update_plan(
        "p_paused_due",
        &PlanPatch {
            status: Some(PlanStatus::Paused),
            ..PlanPatch::default()
        },
        "2026-01-02T00:00:00Z",
    )
    .await
    .expect("pause plan");
    repo.update_plan(
        "p_archived_due",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        "2026-01-02T00:00:00Z",
    )
    .await
    .expect("archive plan");

    let due_ids: Vec<String> = repo
        .list_due_active_plans(today)
        .await
        .expect("list_due_active_plans")
        .into_iter()
        .map(|r| r.expect("plan").plan.id)
        .collect();
    assert_eq!(
        due_ids,
        vec![
            "p_active_past".to_owned(),
            "p_active_today".to_owned(),
            "p_other_chat".to_owned(),
        ]
    );

    let chat1_no_archived: Vec<String> = repo
        .list_plans_by_chat("chat_1", false)
        .await
        .expect("chat_1 without archived")
        .into_iter()
        .map(|r| r.plan.id)
        .collect();
    assert_eq!(
        chat1_no_archived,
        vec![
            "p_active_future".to_owned(),
            "p_active_past".to_owned(),
            "p_active_today".to_owned(),
            "p_paused_due".to_owned(),
        ]
    );

    let chat1_with_archived: Vec<String> = repo
        .list_plans_by_chat("chat_1", true)
        .await
        .expect("chat_1 with archived")
        .into_iter()
        .map(|r| r.plan.id)
        .collect();
    assert_eq!(chat1_with_archived.len(), 5);
    assert!(chat1_with_archived.contains(&"p_archived_due".to_owned()));
}

#[tokio::test]
async fn get_users_by_ids_handles_empty_duplicates_missing_and_chunking() {
    let repo = setup_repo().await;

    assert!(
        repo.get_users_by_ids(&[])
            .await
            .expect("empty slice")
            .is_empty()
    );

    let ids: Vec<String> = (0..505).map(|i| format!("u_{i:04}")).collect();
    for id in &ids {
        repo.upsert_user(id, id, None, Some(true), None, "2026-01-01T00:00:00Z")
            .await
            .expect("upsert user");
    }

    let mut refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    refs.push("u_0001");
    refs.push("missing_user");

    let fetched = repo
        .get_users_by_ids(&refs)
        .await
        .expect("batched get_users_by_ids");
    assert_eq!(fetched.len(), 505);
    assert!(fetched.contains_key("u_0000"));
    assert!(fetched.contains_key("u_0504"));
    assert!(!fetched.contains_key("missing_user"));
}

#[tokio::test]
async fn set_member_snooze_skips_removed_and_unknown_members() {
    let repo = setup_repo().await;
    let plan_input = sample_plan_input(
        "plan_snz",
        "chat_snz",
        CivilDate::new(2026, 2, 1).expect("d"),
    );
    repo.create_plan(&plan_input).await.expect("create plan");

    repo.upsert_plan_member(
        "plan_snz",
        "active_u",
        MemberStatus::Active,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("add active_u");
    repo.upsert_plan_member(
        "plan_snz",
        "paused_u",
        MemberStatus::Paused,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("add paused_u");
    repo.upsert_plan_member(
        "plan_snz",
        "removed_u",
        MemberStatus::Removed,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("add removed_u");

    let snooze = CivilDate::new(2026, 2, 10).expect("snooze date");
    assert!(
        repo.set_member_snooze("plan_snz", "active_u", snooze, "2026-01-02T00:00:00Z")
            .await
            .expect("snooze active_u")
    );
    assert!(
        repo.set_member_snooze("plan_snz", "paused_u", snooze, "2026-01-02T00:00:00Z")
            .await
            .expect("snooze paused_u")
    );
    assert!(
        !repo
            .set_member_snooze("plan_snz", "removed_u", snooze, "2026-01-02T00:00:00Z")
            .await
            .expect("snooze removed_u")
    );
    assert!(
        !repo
            .set_member_snooze("plan_snz", "ghost_u", snooze, "2026-01-02T00:00:00Z")
            .await
            .expect("snooze ghost_u")
    );

    let members = repo
        .list_plan_members("plan_snz")
        .await
        .expect("list members");
    let find = |uid: &str| {
        members
            .iter()
            .find(|m| m.user_id == uid)
            .expect("member exists")
            .snoozed_until_sgt
    };
    assert_eq!(find("active_u"), Some(snooze));
    assert_eq!(find("paused_u"), Some(snooze));
    assert_eq!(find("removed_u"), None);
}

#[tokio::test]
async fn repository_invariant_guards_reject_invalid_transitions_missing_plans_and_blank_fields() {
    let repo = setup_repo().await;

    // apply_claim_transition rejects ClaimStatus::Pending.
    let pending_claim = PaymentClaim {
        id: "claim_pending_guard".to_owned(),
        plan_id: "plan_guard".to_owned(),
        member_user_id: "u1".to_owned(),
        amount_cents: 1000,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-02-15T00:00:00Z".to_owned(),
        reviewed_at: None,
    };
    let err = repo
        .apply_claim_transition(&pending_claim, None)
        .await
        .expect_err("pending target must be rejected");
    assert_eq!(
        err,
        StorageError::InvalidData("claim transition target cannot be pending".into())
    );

    // record_cycle_with_messages refuses a nonexistent plan without inserting orphaned rows.
    let missing_cycle = RecordCycleInput {
        snapshot: String::new(),
        charged_ahead_ids: Vec::new(),
        cycle_id: "cyc_missing".to_owned(),
        plan_id: "no_such_plan".to_owned(),
        cycle_key: "2026-02".to_owned(),
        due_date: CivilDate::new(2026, 2, 15).expect("due"),
        total_cents: 1000,
        cycle_index: 0,
        next_bill_date: CivilDate::new(2026, 3, 15).expect("next due"),
        debits: vec![LedgerEntry {
            id: "led_orphan".to_owned(),
            plan_id: "no_such_plan".to_owned(),
            cycle_id: Some("cyc_missing".to_owned()),
            member_user_id: "u1".to_owned(),
            kind: LedgerEntryKind::Debit,
            amount_cents: 1000,
            note: None,
            actor_user_id: "system".to_owned(),
            created_at: "2026-02-15T00:00:00Z".to_owned(),
        }],
        now_iso: "2026-02-15T00:00:00Z".to_owned(),
    };
    let outcome = repo
        .record_cycle_with_messages(&missing_cycle, &[])
        .await
        .expect("record");
    assert_eq!(outcome, RecordCycleOutcome::Changed);
    assert_eq!(
        repo.get_latest_cycle("no_such_plan")
            .await
            .expect("no orphaned cycle"),
        None
    );
    assert!(
        repo.list_ledger_entries("no_such_plan")
            .await
            .expect("no orphaned debit")
            .is_empty()
    );

    // create_plan rejects blank name, chat_id, and host_user_id.
    let base = sample_plan_input(
        "p_blank",
        "chat_ok",
        CivilDate::new(2026, 2, 15).expect("d"),
    );
    for mut bad in [
        CreatePlanInput {
            name: "   ".to_owned(),
            ..base.clone()
        },
        CreatePlanInput {
            chat_id: "\t".to_owned(),
            ..base.clone()
        },
        CreatePlanInput {
            host_user_id: "".to_owned(),
            ..base
        },
    ] {
        bad.id = "p_blank_retry".to_owned();
        let err = repo
            .create_plan(&bad)
            .await
            .expect_err("blank plan field must fail");
        assert!(matches!(err, StorageError::InvalidData(_)));
    }
}

#[tokio::test]
async fn list_plans_for_user_returns_hosted_and_joined_non_archived_plans() {
    let repo = setup_repo().await;
    let d = CivilDate::new(2026, 2, 15).expect("d");

    // Plan 1: user_a hosts in DM.
    let mut p1 = sample_plan_input("p_hosted", "user_a", d);
    p1.host_user_id = "user_a".to_owned();
    repo.create_plan(&p1).await.expect("p1");

    // Plan 2: user_b hosts in group, user_a joined as active member.
    let mut p2 = sample_plan_input("p_joined", "-1001", d);
    p2.host_user_id = "user_b".to_owned();
    repo.create_plan(&p2).await.expect("p2");
    repo.upsert_plan_member(
        "p_joined",
        "user_a",
        MemberStatus::Active,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("join p2");

    // Plan 3: user_b hosts, user_a was removed -> excluded.
    let mut p3 = sample_plan_input("p_removed", "-1002", d);
    p3.host_user_id = "user_b".to_owned();
    repo.create_plan(&p3).await.expect("p3");
    repo.upsert_plan_member(
        "p_removed",
        "user_a",
        MemberStatus::Removed,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("removed p3");

    // Plan 4: user_a hosts, archived -> excluded.
    let mut p4 = sample_plan_input("p_archived", "user_a", d);
    p4.host_user_id = "user_a".to_owned();
    repo.create_plan(&p4).await.expect("p4");
    repo.update_plan(
        "p_archived",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        "2026-01-02T00:00:00Z",
    )
    .await
    .expect("archive p4");

    let ids: Vec<String> = repo
        .list_plans_for_user("user_a")
        .await
        .expect("list_plans_for_user")
        .into_iter()
        .map(|r| r.plan.id)
        .collect();
    assert_eq!(ids, vec!["p_hosted".to_owned(), "p_joined".to_owned()]);
}

#[tokio::test]
async fn get_users_by_ids_fetches_150_users_with_single_bound_param() {
    use std::sync::Mutex;
    use storage::{SqlRow, SqlStatement};

    struct ParamInspectingExecutor {
        inner: SqliteExecutor,
        query_all_param_counts: Mutex<Vec<usize>>,
    }

    impl SqlExecutor for ParamInspectingExecutor {
        async fn query_all(
            &self,
            sql: &str,
            params: &[SqlValue],
        ) -> Result<Vec<SqlRow>, StorageError> {
            self.query_all_param_counts
                .lock()
                .expect("lock")
                .push(params.len());
            self.inner.query_all(sql, params).await
        }

        async fn query_one(
            &self,
            sql: &str,
            params: &[SqlValue],
        ) -> Result<Option<SqlRow>, StorageError> {
            self.inner.query_one(sql, params).await
        }

        async fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<u64, StorageError> {
            self.inner.execute(sql, params).await
        }

        async fn batch(&self, statements: &[SqlStatement]) -> Result<Vec<u64>, StorageError> {
            self.inner.batch(statements).await
        }
    }

    let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&sqlite).await.expect("migrations");
    let exec = ParamInspectingExecutor {
        inner: sqlite,
        query_all_param_counts: Mutex::new(Vec::new()),
    };
    let repo = CenvyRepository::new(exec, test_cipher());

    let ids: Vec<String> = (0..150).map(|i| format!("d1_u_{i:03}")).collect();
    for id in &ids {
        repo.upsert_user(id, id, None, Some(true), None, "2026-01-01T00:00:00Z")
            .await
            .expect("upsert user");
    }

    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let fetched = repo
        .get_users_by_ids(&refs)
        .await
        .expect("fetch 150 users in single json_each query");
    assert_eq!(fetched.len(), 150);
    assert!(fetched.contains_key("d1_u_000"));
    assert!(fetched.contains_key("d1_u_149"));

    let param_counts = repo
        .executor()
        .query_all_param_counts
        .lock()
        .expect("lock")
        .clone();
    assert_eq!(
        param_counts,
        vec![1],
        "expected exactly 1 query with 1 bound JSON parameter"
    );
}

#[tokio::test]
async fn update_plan_rejects_blank_and_whitespace_name() {
    let repo = setup_repo().await;
    let due = CivilDate::new(2026, 2, 15).expect("valid date");
    repo.create_plan(&sample_plan_input("plan_blank_name", "chat_1", due))
        .await
        .expect("create plan");

    for blank in ["", " ", "   ", "\t\n"] {
        let err = repo
            .update_plan(
                "plan_blank_name",
                &PlanPatch {
                    name: Some(blank.to_owned()),
                    ..PlanPatch::default()
                },
                "2026-01-02T00:00:00Z",
            )
            .await
            .expect_err("blank name update must be rejected");
        assert!(matches!(err, StorageError::InvalidData(_)));
    }

    let unchanged = repo
        .get_plan("plan_blank_name")
        .await
        .expect("get plan")
        .expect("plan exists");
    assert_eq!(unchanged.plan.name, "Netflix Family");
}

#[tokio::test]
async fn list_reminder_candidate_plans_and_cycles_filters_and_returns_latest_cycle() {
    let repo = setup_repo().await;
    let today = CivilDate::new(2026, 3, 15).expect("today");
    let past_due = CivilDate::new(2026, 2, 15).expect("past due");
    let future_due = CivilDate::new(2026, 3, 16).expect("future due");
    let next_month = CivilDate::new(2026, 4, 15).expect("next month");

    let make_debit =
        |id: &str, plan_id: &str, cycle_id: &str, member: &str, amount: i64| LedgerEntry {
            id: id.to_owned(),
            plan_id: plan_id.to_owned(),
            cycle_id: Some(cycle_id.to_owned()),
            member_user_id: member.to_owned(),
            kind: LedgerEntryKind::Debit,
            amount_cents: amount,
            note: None,
            actor_user_id: "system".to_owned(),
            created_at: "2026-03-01T00:00:00Z".to_owned(),
        };

    // 1. Excluded: plan with no cycles.
    repo.create_plan(&sample_plan_input("p_no_cycles", "chat_1", today))
        .await
        .expect("p_no_cycles");

    // 2. Excluded: archived plan with unpaid member and due cycle.
    repo.create_plan(&sample_plan_input("p_archived", "chat_1", today))
        .await
        .expect("p_archived");
    record_cycle(
        &repo,
        &RecordCycleInput {
            snapshot: String::new(),
            charged_ahead_ids: Vec::new(),
            cycle_id: "cyc_arch".to_owned(),
            plan_id: "p_archived".to_owned(),
            cycle_key: "2026-03".to_owned(),
            due_date: today,
            total_cents: 1000,
            cycle_index: 0,
            next_bill_date: next_month,
            debits: vec![make_debit("led_arch", "p_archived", "cyc_arch", "u1", 1000)],
            now_iso: "2026-03-15T00:00:00Z".to_owned(),
        },
    )
    .await
    .expect("cycle archived");
    repo.update_plan(
        "p_archived",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        "2026-03-15T00:01:00Z",
    )
    .await
    .expect("archive plan");

    // 3. Excluded: plan with empty reminder_days.
    let mut empty_rem = sample_plan_input("p_empty_rem", "chat_1", today);
    empty_rem.reminder_days = vec![];
    repo.create_plan(&empty_rem).await.expect("p_empty_rem");
    record_cycle(
        &repo,
        &RecordCycleInput {
            snapshot: String::new(),
            charged_ahead_ids: Vec::new(),
            cycle_id: "cyc_empty_rem".to_owned(),
            plan_id: "p_empty_rem".to_owned(),
            cycle_key: "2026-03".to_owned(),
            due_date: today,
            total_cents: 1000,
            cycle_index: 0,
            next_bill_date: next_month,
            debits: vec![make_debit(
                "led_empty_rem",
                "p_empty_rem",
                "cyc_empty_rem",
                "u1",
                1000,
            )],
            now_iso: "2026-03-15T00:00:00Z".to_owned(),
        },
    )
    .await
    .expect("cycle empty_rem");

    // 4. Excluded: plan whose latest cycle has future due_date.
    repo.create_plan(&sample_plan_input("p_future", "chat_1", future_due))
        .await
        .expect("p_future");
    record_cycle(
        &repo,
        &RecordCycleInput {
            snapshot: String::new(),
            charged_ahead_ids: Vec::new(),
            cycle_id: "cyc_future".to_owned(),
            plan_id: "p_future".to_owned(),
            cycle_key: "2026-03".to_owned(),
            due_date: future_due,
            total_cents: 1000,
            cycle_index: 0,
            next_bill_date: next_month,
            debits: vec![make_debit(
                "led_future",
                "p_future",
                "cyc_future",
                "u1",
                1000,
            )],
            now_iso: "2026-03-15T00:00:00Z".to_owned(),
        },
    )
    .await
    .expect("cycle future");

    // 5. Excluded: 100%-settled plan (debit offset by payment_confirmed and credit_prepay).
    repo.create_plan(&sample_plan_input("p_settled", "chat_1", today))
        .await
        .expect("p_settled");
    record_cycle(
        &repo,
        &RecordCycleInput {
            snapshot: String::new(),
            charged_ahead_ids: Vec::new(),
            cycle_id: "cyc_settled".to_owned(),
            plan_id: "p_settled".to_owned(),
            cycle_key: "2026-03".to_owned(),
            due_date: today,
            total_cents: 2000,
            cycle_index: 0,
            next_bill_date: next_month,
            debits: vec![
                make_debit("led_s1", "p_settled", "cyc_settled", "u1", 1000),
                make_debit("led_s2", "p_settled", "cyc_settled", "u2", 1000),
            ],
            now_iso: "2026-03-15T00:00:00Z".to_owned(),
        },
    )
    .await
    .expect("cycle settled");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led_s1_pay".to_owned(),
        plan_id: "p_settled".to_owned(),
        cycle_id: None,
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 1000,
        note: None,
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-03-15T01:00:00Z".to_owned(),
    })
    .await
    .expect("pay u1");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led_s2_prepay".to_owned(),
        plan_id: "p_settled".to_owned(),
        cycle_id: None,
        member_user_id: "u2".to_owned(),
        kind: LedgerEntryKind::CreditPrepay,
        amount_cents: 1500,
        note: None,
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-03-15T01:00:00Z".to_owned(),
    })
    .await
    .expect("prepay u2");

    // 6. Included: active plan with 2 cycles and 1 settled + 1 unpaid member -> must return latest cycle.
    let mut p_active = sample_plan_input("p_active_unpaid", "chat_1", past_due);
    p_active.now_iso = "2026-01-01T00:00:01Z".to_owned();
    repo.create_plan(&p_active).await.expect("p_active_unpaid");
    record_cycle(
        &repo,
        &RecordCycleInput {
            snapshot: String::new(),
            charged_ahead_ids: Vec::new(),
            cycle_id: "cyc_act_0".to_owned(),
            plan_id: "p_active_unpaid".to_owned(),
            cycle_key: "2026-02".to_owned(),
            due_date: past_due,
            total_cents: 2000,
            cycle_index: 0,
            next_bill_date: today,
            debits: vec![make_debit(
                "led_act_0",
                "p_active_unpaid",
                "cyc_act_0",
                "u1",
                1000,
            )],
            now_iso: "2026-02-15T00:00:00Z".to_owned(),
        },
    )
    .await
    .expect("cycle act 0");
    record_cycle(
        &repo,
        &RecordCycleInput {
            snapshot: String::new(),
            charged_ahead_ids: Vec::new(),
            cycle_id: "cyc_act_1".to_owned(),
            plan_id: "p_active_unpaid".to_owned(),
            cycle_key: "2026-03".to_owned(),
            due_date: today,
            total_cents: 2000,
            cycle_index: 1,
            next_bill_date: next_month,
            debits: vec![make_debit(
                "led_act_1",
                "p_active_unpaid",
                "cyc_act_1",
                "u2",
                1000,
            )],
            now_iso: "2026-03-15T00:00:00Z".to_owned(),
        },
    )
    .await
    .expect("cycle act 1");
    // Settle u1 fully; u2 remains unpaid.
    repo.append_ledger_entry(&LedgerEntry {
        id: "led_act_u1_pay".to_owned(),
        plan_id: "p_active_unpaid".to_owned(),
        cycle_id: None,
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 1000,
        note: None,
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-03-15T01:00:00Z".to_owned(),
    })
    .await
    .expect("pay u1 on active");

    // 7. Included: paused plan with unpaid member and due_date <= today_sgt.
    let mut p_paused = sample_plan_input("p_paused_unpaid", "chat_2", past_due);
    p_paused.now_iso = "2026-01-01T00:00:02Z".to_owned();
    repo.create_plan(&p_paused).await.expect("p_paused_unpaid");
    record_cycle(
        &repo,
        &RecordCycleInput {
            snapshot: String::new(),
            charged_ahead_ids: Vec::new(),
            cycle_id: "cyc_paused_0".to_owned(),
            plan_id: "p_paused_unpaid".to_owned(),
            cycle_key: "2026-02".to_owned(),
            due_date: past_due,
            total_cents: 1200,
            cycle_index: 0,
            next_bill_date: today,
            debits: vec![make_debit(
                "led_paused_0",
                "p_paused_unpaid",
                "cyc_paused_0",
                "u3",
                600,
            )],
            now_iso: "2026-02-15T00:00:00Z".to_owned(),
        },
    )
    .await
    .expect("cycle paused");
    repo.update_plan(
        "p_paused_unpaid",
        &PlanPatch {
            status: Some(PlanStatus::Paused),
            ..PlanPatch::default()
        },
        "2026-02-20T00:00:00Z",
    )
    .await
    .expect("pause p_paused_unpaid");

    let candidates = repo
        .list_reminder_candidate_plans_and_cycles(today)
        .await
        .expect("list_reminder_candidate_plans_and_cycles")
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("readable plans");

    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].0.plan.id, "p_active_unpaid");
    assert_eq!(candidates[0].1.id, "cyc_act_1");
    assert_eq!(candidates[0].1.cycle_index, 1);
    assert_eq!(candidates[0].1.due_date, today);

    assert_eq!(candidates[1].0.plan.id, "p_paused_unpaid");
    assert_eq!(candidates[1].0.plan.status, PlanStatus::Paused);
    assert_eq!(candidates[1].1.id, "cyc_paused_0");
    assert_eq!(candidates[1].1.due_date, past_due);
}

#[tokio::test]
async fn create_and_update_plan_persists_chat_title_split_seats_and_reminder_days() {
    let repo = setup_repo().await;
    let due = CivilDate::new(2026, 4, 15).expect("due");

    let mut invalid_input = sample_plan_input("pln_zero_seats", "-1001", due);
    invalid_input.split_seats = Some(0);
    let err = repo
        .create_plan(&invalid_input)
        .await
        .expect_err("split_seats=0 on create_plan must fail");
    assert!(matches!(err, StorageError::InvalidData(_)));

    let mut input = sample_plan_input("pln_ux", "-1002", due);
    input.chat_title = Some("  Flatmates  ".to_owned());
    input.split_seats = Some(3);
    let created = repo.create_plan(&input).await.expect("create plan");
    assert_eq!(created.chat_title.as_deref(), Some("Flatmates"));
    assert_eq!(created.plan.split_seats, Some(3));

    let fetched = repo
        .get_plan("pln_ux")
        .await
        .expect("get plan")
        .expect("plan exists");
    assert_eq!(fetched.chat_title.as_deref(), Some("Flatmates"));
    assert_eq!(fetched.plan.split_seats, Some(3));

    let zero_patch_err = repo
        .update_plan(
            "pln_ux",
            &PlanPatch {
                split_seats: Some(Some(0)),
                ..PlanPatch::default()
            },
            "2026-04-01T00:00:00Z",
        )
        .await
        .expect_err("split_seats=Some(Some(0)) on update_plan must fail");
    assert!(matches!(zero_patch_err, StorageError::InvalidData(_)));

    repo.update_plan(
        "pln_ux",
        &PlanPatch {
            chat_title: Some("  New Group  ".to_owned()),
            split_seats: Some(Some(4)),
            reminder_days: Some(vec![2, 5]),
            ..PlanPatch::default()
        },
        "2026-04-02T00:00:00Z",
    )
    .await
    .expect("update chat_title, split_seats, reminder_days");

    let updated = repo
        .get_plan("pln_ux")
        .await
        .expect("get updated")
        .expect("plan exists");
    assert_eq!(updated.chat_title.as_deref(), Some("New Group"));
    assert_eq!(updated.plan.split_seats, Some(4));
    assert_eq!(updated.plan.reminder_days, vec![2, 5]);

    // split_seats: None leaves existing value untouched.
    repo.update_plan(
        "pln_ux",
        &PlanPatch {
            name: Some("Renamed Plan".to_owned()),
            split_seats: None,
            ..PlanPatch::default()
        },
        "2026-04-03T00:00:00Z",
    )
    .await
    .expect("update name without touching split_seats");

    let untouched = repo
        .get_plan("pln_ux")
        .await
        .expect("get untouched")
        .expect("plan exists");
    assert_eq!(untouched.plan.name, "Renamed Plan");
    assert_eq!(untouched.plan.split_seats, Some(4));

    // split_seats: Some(None) clears split_seats back to NULL (Auto).
    repo.update_plan(
        "pln_ux",
        &PlanPatch {
            split_seats: Some(None),
            ..PlanPatch::default()
        },
        "2026-04-04T00:00:00Z",
    )
    .await
    .expect("clear split_seats to None");

    let cleared = repo
        .get_plan("pln_ux")
        .await
        .expect("get cleared")
        .expect("plan exists");
    assert_eq!(cleared.plan.split_seats, None);
    assert_eq!(cleared.chat_title.as_deref(), Some("New Group"));
    assert_eq!(cleared.plan.reminder_days, vec![2, 5]);
}

#[tokio::test]
async fn get_user_by_username_matches_case_insensitively_with_or_without_at_prefix() {
    let repo = setup_repo().await;

    repo.upsert_user(
        "u_alice",
        "Alice Tan",
        Some("AliceTan"),
        Some(true),
        None,
        "2026-01-01T00:00:00Z",
    )
    .await
    .expect("upsert alice");
    repo.upsert_user("u_bob", "Bob Lim", None, None, None, "2026-01-01T00:00:00Z")
        .await
        .expect("upsert bob");

    for query in ["@AliceTan", "alicetan", "ALICETAN", "  @alicetan  "] {
        let found = repo
            .get_user_by_username(query)
            .await
            .expect("query username")
            .expect("alice should be found");
        assert_eq!(found.telegram_user_id, "u_alice");
        assert_eq!(found.username.as_deref(), Some("AliceTan"));
    }

    for missing in ["", "   ", "@", "@   ", "nobody", "@bob"] {
        assert_eq!(
            repo.get_user_by_username(missing)
                .await
                .expect("query missing username"),
            None,
            "expected None for {missing:?}"
        );
    }
}

#[tokio::test]
async fn attach_claim_proof_updates_only_matching_pending_claim_owner() {
    let repo = setup_repo().await;
    let due = CivilDate::new(2026, 4, 15).expect("due");
    repo.create_plan(&sample_plan_input("pln_proof", "-1003", due))
        .await
        .expect("create plan");

    let claim = PaymentClaim {
        id: "clm_1".to_owned(),
        plan_id: "pln_proof".to_owned(),
        member_user_id: "u_owner".to_owned(),
        amount_cents: 1200,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-04-15T01:00:00Z".to_owned(),
        reviewed_at: None,
    };
    assert!(
        repo.create_pending_claim(&claim)
            .await
            .expect("create pending claim")
    );

    for blank in ["", "   ", "\t\n"] {
        let err = repo
            .attach_claim_proof("clm_1", "u_owner", blank)
            .await
            .expect_err("blank proof_file_id must fail");
        assert!(matches!(err, StorageError::InvalidData(_)));
    }

    // Wrong owner returns false and leaves proof_file_id untouched.
    assert!(
        !repo
            .attach_claim_proof("clm_1", "u_other", "file_wrong")
            .await
            .expect("wrong user")
    );
    assert_eq!(
        repo.get_claim("clm_1")
            .await
            .expect("get claim")
            .expect("claim exists")
            .proof_file_id,
        None
    );

    // Matching pending owner updates proof_file_id and returns true.
    assert!(
        repo.attach_claim_proof("clm_1", "u_owner", "tg_photo_file_1")
            .await
            .expect("matching owner")
    );
    assert_eq!(
        repo.get_claim("clm_1")
            .await
            .expect("get claim after attach")
            .expect("claim exists")
            .proof_file_id
            .as_deref(),
        Some("tg_photo_file_1")
    );

    // Non-pending claims (confirmed / rejected / cancelled) return false.
    let confirmed = PaymentClaim {
        status: ClaimStatus::Confirmed,
        reviewed_by: Some("host_1".to_owned()),
        reviewed_at: Some("2026-04-15T02:00:00Z".to_owned()),
        proof_file_id: Some("tg_photo_file_1".to_owned()),
        ..claim.clone()
    };
    assert!(
        repo.apply_claim_transition(&confirmed, None)
            .await
            .expect("confirm claim")
    );
    assert!(
        !repo
            .attach_claim_proof("clm_1", "u_owner", "tg_photo_file_2")
            .await
            .expect("confirmed claim attach returns false")
    );
    assert_eq!(
        repo.get_claim("clm_1")
            .await
            .expect("get confirmed claim")
            .expect("claim exists")
            .proof_file_id
            .as_deref(),
        Some("tg_photo_file_1")
    );

    for (cid, status) in [
        ("clm_rej", ClaimStatus::Rejected),
        ("clm_can", ClaimStatus::Cancelled),
    ] {
        let c = PaymentClaim {
            id: cid.to_owned(),
            ..claim.clone()
        };
        assert!(repo.create_pending_claim(&c).await.expect("seed claim"));
        assert!(
            repo.apply_claim_transition(
                &PaymentClaim {
                    status,
                    reviewed_by: Some("host_1".to_owned()),
                    reviewed_at: Some("2026-04-15T03:00:00Z".to_owned()),
                    ..c
                },
                None
            )
            .await
            .expect("transition claim")
        );
        assert!(
            !repo
                .attach_claim_proof(cid, "u_owner", "tg_photo_file_3")
                .await
                .expect("non-pending claim attach returns false")
        );
    }
}

#[tokio::test]
async fn list_recent_ledger_entries_and_billed_member_ids_for_cycle_return_expected_rows() {
    let repo = setup_repo().await;
    let due = CivilDate::new(2026, 4, 15).expect("due");
    let next_due = CivilDate::new(2026, 5, 15).expect("next due");
    repo.create_plan(&sample_plan_input("pln_hist", "-1004", due))
        .await
        .expect("create plan");

    let mk_entry = |id: &str,
                    cycle_id: Option<&str>,
                    member: &str,
                    kind: LedgerEntryKind,
                    amount: i64,
                    created_at: &str| LedgerEntry {
        id: id.to_owned(),
        plan_id: "pln_hist".to_owned(),
        cycle_id: cycle_id.map(str::to_owned),
        member_user_id: member.to_owned(),
        kind,
        amount_cents: amount,
        note: None,
        actor_user_id: "host_1".to_owned(),
        created_at: created_at.to_owned(),
    };

    record_cycle(
        &repo,
        &RecordCycleInput {
            snapshot: String::new(),
            charged_ahead_ids: Vec::new(),
            cycle_id: "cyc_h1".to_owned(),
            plan_id: "pln_hist".to_owned(),
            cycle_key: "2026-04".to_owned(),
            due_date: due,
            total_cents: 2400,
            cycle_index: 0,
            next_bill_date: next_due,
            debits: vec![
                mk_entry(
                    "led_1",
                    Some("cyc_h1"),
                    "u_charlie",
                    LedgerEntryKind::Debit,
                    800,
                    "2026-04-15T00:00:00Z",
                ),
                mk_entry(
                    "led_2",
                    Some("cyc_h1"),
                    "u_alice",
                    LedgerEntryKind::Debit,
                    800,
                    "2026-04-15T00:00:00Z",
                ),
                mk_entry(
                    "led_3",
                    Some("cyc_h1"),
                    "u_charlie",
                    LedgerEntryKind::Debit,
                    800,
                    "2026-04-15T00:00:00Z",
                ),
            ],
            now_iso: "2026-04-15T00:00:00Z".to_owned(),
        },
    )
    .await
    .expect("record cycle");

    // Non-debit entries on same cycle and debit on another cycle should not pollute billed members.
    repo.append_ledger_entry(&mk_entry(
        "led_4",
        Some("cyc_h1"),
        "u_bob",
        LedgerEntryKind::PaymentConfirmed,
        800,
        "2026-04-15T01:00:00Z",
    ))
    .await
    .expect("append payment");
    repo.append_ledger_entry(&mk_entry(
        "led_5",
        Some("cyc_other"),
        "u_dave",
        LedgerEntryKind::Debit,
        500,
        "2026-04-16T00:00:00Z",
    ))
    .await
    .expect("append other cycle debit");

    let billed = repo
        .list_billed_member_ids_for_cycle("cyc_h1")
        .await
        .expect("list billed members");
    assert_eq!(billed, vec!["u_alice".to_owned(), "u_charlie".to_owned()]);

    assert!(
        repo.list_billed_member_ids_for_cycle("cyc_missing")
            .await
            .expect("missing cycle")
            .is_empty()
    );
}

#[tokio::test]
async fn mark_member_paid_atomic_prevents_double_settlement_and_cancels_pending_claim() {
    let repo = setup_repo().await;
    let due = CivilDate::new(2026, 4, 15).expect("due");
    repo.create_plan(&sample_plan_input("pln_mp", "-1005", due))
        .await
        .expect("create plan");

    let mk_entry = |id: &str, member: &str, kind: LedgerEntryKind, amount: i64| LedgerEntry {
        id: id.to_owned(),
        plan_id: "pln_mp".to_owned(),
        cycle_id: None,
        member_user_id: member.to_owned(),
        kind,
        amount_cents: amount,
        note: Some("Marked paid by host".to_owned()),
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-04-15T10:00:00Z".to_owned(),
    };

    // Seed debit (500) + one_off_debit (300) = 800 owed for u_alice.
    repo.append_ledger_entry(&mk_entry("led_d1", "u_alice", LedgerEntryKind::Debit, 500))
        .await
        .expect("debit");
    repo.append_ledger_entry(&mk_entry(
        "led_d2",
        "u_alice",
        LedgerEntryKind::OneOffDebit,
        300,
    ))
    .await
    .expect("one-off debit");

    // Seed pending claims for both u_alice and u_bob.
    let alice_claim = PaymentClaim {
        id: "clm_mp_alice".to_owned(),
        plan_id: "pln_mp".to_owned(),
        member_user_id: "u_alice".to_owned(),
        amount_cents: 800,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-04-15T09:00:00Z".to_owned(),
        reviewed_at: None,
    };
    let bob_claim = PaymentClaim {
        id: "clm_mp_bob".to_owned(),
        plan_id: "pln_mp".to_owned(),
        member_user_id: "u_bob".to_owned(),
        amount_cents: 500,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-04-15T09:05:00Z".to_owned(),
        reviewed_at: None,
    };
    assert!(
        repo.create_pending_claim(&alice_claim)
            .await
            .expect("alice claim")
    );
    assert!(
        repo.create_pending_claim(&bob_claim)
            .await
            .expect("bob claim")
    );

    // Reject invalid kind and non-positive amount.
    assert!(matches!(
        repo.mark_member_paid_atomic(
            &mk_entry(
                "led_bad_kind",
                "u_alice",
                LedgerEntryKind::CreditPrepay,
                800
            ),
            "host_1",
            "2026-04-15T10:00:00Z",
        )
        .await,
        Err(StorageError::InvalidData(_))
    ));
    assert!(matches!(
        repo.mark_member_paid_atomic(
            &mk_entry("led_zero", "u_alice", LedgerEntryKind::PaymentConfirmed, 0),
            "host_1",
            "2026-04-15T10:00:00Z",
        )
        .await,
        Err(StorageError::InvalidData(_))
    ));

    // Amount exceeding owed balance (900 > 800) returns Ok(false) and leaves claim pending.
    assert!(
        !repo
            .mark_member_paid_atomic(
                &mk_entry(
                    "led_over",
                    "u_alice",
                    LedgerEntryKind::PaymentConfirmed,
                    900
                ),
                "host_1",
                "2026-04-15T10:00:00Z",
            )
            .await
            .expect("over-amount returns false")
    );
    assert_eq!(
        repo.get_claim("clm_mp_alice")
            .await
            .expect("get")
            .expect("exists")
            .status,
        ClaimStatus::Pending
    );

    // First valid call settles 800 atomically and cancels u_alice's pending claim (leaving u_bob's pending).
    assert!(
        repo.mark_member_paid_atomic(
            &mk_entry(
                "led_pay_1",
                "u_alice",
                LedgerEntryKind::PaymentConfirmed,
                800
            ),
            "host_1",
            "2026-04-15T10:01:00Z",
        )
        .await
        .expect("first mark paid succeeds")
    );
    let alice_after = repo
        .get_claim("clm_mp_alice")
        .await
        .expect("get alice claim")
        .expect("exists");
    assert_eq!(alice_after.status, ClaimStatus::Cancelled);
    assert_eq!(alice_after.reviewed_by.as_deref(), Some("host_1"));
    assert_eq!(
        alice_after.reviewed_at.as_deref(),
        Some("2026-04-15T10:01:00Z")
    );
    assert_eq!(
        repo.get_claim("clm_mp_bob")
            .await
            .expect("get bob claim")
            .expect("exists")
            .status,
        ClaimStatus::Pending
    );

    // Second concurrent/repeat call returns Ok(false) with zero extra ledger rows.
    assert!(
        !repo
            .mark_member_paid_atomic(
                &mk_entry(
                    "led_pay_2",
                    "u_alice",
                    LedgerEntryKind::PaymentConfirmed,
                    800
                ),
                "host_1",
                "2026-04-15T10:01:01Z",
            )
            .await
            .expect("second mark paid returns false")
    );
    let entries = repo.list_ledger_entries("pln_mp").await.expect("entries");
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.kind == LedgerEntryKind::PaymentConfirmed)
            .count(),
        1
    );
}

#[tokio::test]
async fn backfill_chat_title_updates_null_and_renamed_titles_idempotently() {
    let repo = setup_repo().await;

    let make_plan = |id: &str, chat_id: &str, title: Option<&str>| CreatePlanInput {
        id: id.to_owned(),
        chat_id: chat_id.to_owned(),
        chat_title: title.map(str::to_owned),
        name: format!("Plan {id}"),
        host_user_id: "host_1".to_owned(),
        proxy: PayNowProxy::parse("91234567").expect("valid proxy"),
        total_cents: 1200,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: "2026-04-01T00:00:00Z".to_owned(),
    };

    repo.create_plan(&make_plan("pln_bf_1", "-100500", None))
        .await
        .expect("create null-title plan");
    repo.create_plan(&make_plan("pln_bf_2", "-100500", Some("Old Name")))
        .await
        .expect("create old-title plan");
    repo.create_plan(&make_plan("pln_bf_other", "-100600", None))
        .await
        .expect("create other-group plan");

    // Blank / whitespace-only title is a clean no-op.
    assert_eq!(
        repo.backfill_chat_title("-100500", "   ", "2026-04-02T00:00:00Z")
            .await
            .expect("blank title noop"),
        0
    );

    // Backfills NULL and outdated titles for target chat only.
    assert_eq!(
        repo.backfill_chat_title("-100500", "  SG Flatmates  ", "2026-04-02T00:00:00Z")
            .await
            .expect("backfill target group"),
        2
    );
    assert_eq!(
        repo.get_plan("pln_bf_1")
            .await
            .expect("get 1")
            .expect("exists")
            .chat_title
            .as_deref(),
        Some("SG Flatmates")
    );
    assert_eq!(
        repo.get_plan("pln_bf_2")
            .await
            .expect("get 2")
            .expect("exists")
            .chat_title
            .as_deref(),
        Some("SG Flatmates")
    );
    assert_eq!(
        repo.get_plan("pln_bf_other")
            .await
            .expect("get other")
            .expect("exists")
            .chat_title,
        None
    );

    // Repeat call with identical title is idempotent (0 rows updated).
    assert_eq!(
        repo.backfill_chat_title("-100500", "SG Flatmates", "2026-04-03T00:00:00Z")
            .await
            .expect("idempotent repeat"),
        0
    );

    // Renamed group updates both plans.
    assert_eq!(
        repo.backfill_chat_title("-100500", "SG Flatmates 2027", "2026-04-04T00:00:00Z")
            .await
            .expect("rename group"),
        2
    );
    assert_eq!(
        repo.get_plan("pln_bf_1")
            .await
            .expect("get 1")
            .expect("exists")
            .chat_title
            .as_deref(),
        Some("SG Flatmates 2027")
    );
}

#[tokio::test]
async fn member_nickname_set_clear_list_and_forget_user_wipes_nickname() {
    let repo = setup_repo().await;
    let due = CivilDate::new(2027, 1, 3).expect("date");
    repo.create_plan(&sample_plan_input("pln_nn", "-100700", due))
        .await
        .expect("create plan");

    repo.upsert_user(
        "u_emoji",
        "1️⃣",
        None,
        Some(false),
        None,
        "2027-01-01T00:00:00Z",
    )
    .await
    .expect("upsert u_emoji");
    repo.upsert_user(
        "u_bob",
        "Bob",
        None,
        Some(true),
        None,
        "2027-01-01T00:00:00Z",
    )
    .await
    .expect("upsert u_bob");
    repo.upsert_plan_member(
        "pln_nn",
        "u_emoji",
        MemberStatus::Active,
        "2027-01-01T00:00:00Z",
    )
    .await
    .expect("add u_emoji");
    repo.upsert_plan_member(
        "pln_nn",
        "u_bob",
        MemberStatus::Removed,
        "2027-01-01T00:00:00Z",
    )
    .await
    .expect("add removed u_bob");

    // Non-existent and removed members return Ok(false).
    assert!(
        !repo
            .set_member_nickname("pln_nn", "u_missing", Some("Ghost"), "2027-01-01T00:01:00Z")
            .await
            .expect("missing member")
    );
    assert!(
        !repo
            .set_member_nickname("pln_nn", "u_bob", Some("Bobby"), "2027-01-01T00:01:00Z")
            .await
            .expect("removed member")
    );

    // Setting trims whitespace and persists in list_plan_member_nicknames.
    assert!(
        repo.set_member_nickname(
            "pln_nn",
            "u_emoji",
            Some("  Marcus  "),
            "2027-01-01T00:02:00Z"
        )
        .await
        .expect("set nickname")
    );
    let map = repo
        .list_plan_member_nicknames("pln_nn")
        .await
        .expect("list nicknames");
    assert_eq!(map.get("u_emoji").map(String::as_str), Some("Marcus"));
    assert_eq!(map.len(), 1);

    // Blank/whitespace maps to NULL (clears nickname).
    assert!(
        repo.set_member_nickname("pln_nn", "u_emoji", Some("   "), "2027-01-01T00:03:00Z")
            .await
            .expect("blank clears nickname")
    );
    assert!(
        repo.list_plan_member_nicknames("pln_nn")
            .await
            .expect("list empty")
            .is_empty()
    );

    // Re-set nickname, then verify forget_user clears nickname = NULL in raw table.
    assert!(
        repo.set_member_nickname("pln_nn", "u_emoji", Some("Marcus"), "2027-01-01T00:04:00Z")
            .await
            .expect("re-set nickname")
    );
    let forget = repo
        .forget_user("u_emoji", "2027-01-01T00:05:00Z")
        .await
        .expect("forget u_emoji");
    assert_eq!(forget, storage::ForgetResult::Forgotten);
    let raw_nick = repo
        .executor()
        .query_one(
            "SELECT status, nickname FROM plan_members WHERE plan_id = ? AND user_id = ?",
            &[
                SqlValue::Text("pln_nn".into()),
                SqlValue::Text("u_emoji".into()),
            ],
        )
        .await
        .expect("query raw")
        .expect("row exists");
    assert_eq!(raw_nick.get_str(0).expect("status"), "removed");
    assert_eq!(raw_nick.get_opt_str(1).expect("nickname"), None);
}

#[tokio::test]
async fn record_activity_enforces_100_row_rolling_cutoff_per_plan_without_affecting_other_plans() {
    let repo = setup_repo().await;

    // Seed 3 events on plan B to verify plan A pruning never touches plan B.
    for i in 1..=3 {
        repo.record_activity(&storage::ActivityLogInput {
            id: format!("act-b-{i}"),
            plan_id: "pln_b".to_owned(),
            event_type: "plan_edited".to_owned(),
            actor_user_id: Some("host_b".to_owned()),
            target_user_id: None,
            amount_cents: None,
            detail: Some(format!("Field {i}")),
            created_at: format!("2027-01-01T00:00:{i:02}Z"),
        })
        .await
        .expect("record plan b activity");
    }

    // Insert 105 events on plan A; rolling cut-off must retain strictly the latest 100.
    for i in 1..=105usize {
        let mins = i / 60;
        let secs = i % 60;
        repo.record_activity(&storage::ActivityLogInput {
            id: format!("act-a-{i:03}"),
            plan_id: "pln_a".to_owned(),
            event_type: "plan_edited".to_owned(),
            actor_user_id: Some("host_a".to_owned()),
            target_user_id: Some("member_a".to_owned()),
            amount_cents: Some(i as i64 * 100),
            detail: Some(format!("Step {i}")),
            created_at: format!("2027-01-01T01:{mins:02}:{secs:02}Z"),
        })
        .await
        .expect("record plan a activity");
    }

    // Requesting > 100 clamps to MAX_ACTIVITY_LOGS_PER_PLAN (100), ordered newest-first.
    let plan_a_rows = repo
        .list_recent_activity("pln_a", 250)
        .await
        .expect("list plan a");
    assert_eq!(plan_a_rows.len(), storage::MAX_ACTIVITY_LOGS_PER_PLAN);
    assert_eq!(plan_a_rows[0].id, "act-a-105");
    assert_eq!(plan_a_rows[0].amount_cents, Some(10_500));
    assert_eq!(plan_a_rows[0].detail.as_deref(), Some("Step 105"));
    assert_eq!(plan_a_rows[99].id, "act-a-006");

    // Verify raw DB count for plan A is strictly 100 (rows 1..=5 pruned).
    let raw_count = repo
        .executor()
        .query_one(
            "SELECT COUNT(*) FROM activity_logs WHERE plan_id = ?",
            &[SqlValue::Text("pln_a".into())],
        )
        .await
        .expect("count raw")
        .expect("row")
        .get_i64(0)
        .expect("i64");
    assert_eq!(raw_count, 100);

    // Requesting 0 clamps to 1.
    let single = repo
        .list_recent_activity("pln_a", 0)
        .await
        .expect("clamp 0 -> 1");
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].id, "act-a-105");

    // Plan B rows remain completely untouched.
    let plan_b_rows = repo
        .list_recent_activity("pln_b", 15)
        .await
        .expect("list plan b");
    assert_eq!(plan_b_rows.len(), 3);
    assert_eq!(plan_b_rows[0].id, "act-b-3");
    assert_eq!(plan_b_rows[2].id, "act-b-1");
}

#[tokio::test]
async fn idempotency_keys_are_claimed_once_until_they_expire_or_are_released() {
    let repo = setup_repo().await;
    let (t0, t5, t10) = (
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:05:00Z",
        "2026-01-01T00:10:00Z",
    );

    assert!(
        repo.claim_idempotency_key("k", t10, t0)
            .await
            .expect("claim")
    );
    assert!(
        !repo
            .claim_idempotency_key("k", t10, t5)
            .await
            .expect("claim")
    );

    let later = "2026-01-01T00:20:00Z";
    assert!(
        repo.claim_idempotency_key("k", later, t10)
            .await
            .expect("claim")
    );
    repo.release_idempotency_key("k").await.expect("release");
    assert!(
        repo.claim_idempotency_key("k", later, t10)
            .await
            .expect("claim")
    );

    repo.purge_expired(t10, t10).await.expect("purge");
    assert!(
        !repo
            .claim_idempotency_key("k", later, t10)
            .await
            .expect("claim"),
        "a live key survives the purge"
    );
    repo.purge_expired(later, later).await.expect("purge");
    let left = repo
        .executor()
        .query_all("SELECT key FROM idempotency_keys", &[])
        .await
        .expect("keys");
    assert!(left.is_empty());
}

/// A bill is worked out from what was read a moment earlier. If that has changed, it is not saved.
#[tokio::test]
async fn a_bill_based_on_old_numbers_is_not_saved() {
    let due = CivilDate::new(2026, 2, 15).expect("due");
    for change in [
        "UPDATE plans SET status = 'archived'",
        "UPDATE plans SET status = 'paused'",
        "UPDATE plans SET total_cents = 9999",
        "UPDATE plans SET next_bill_date = '2026-02-20'",
        "UPDATE plans SET cadence = 'yearly'",
        "UPDATE plans SET split_seats = 4",
        "UPDATE plans SET host_participates = 1 - host_participates",
        "UPDATE plans SET chat_id = 'elsewhere'",
        "UPDATE plan_members SET status = 'removed'",
        "UPDATE plan_members SET status = 'paused'",
        "INSERT INTO plan_members (plan_id, user_id, joined_at, updated_at) VALUES ('p', 'u2', '', '')",
        "INSERT INTO ledger_entries (id, plan_id, member_user_id, kind, amount_cents, note, actor_user_id, created_at)
         VALUES ('by-hand', 'p', 'u1', 'debit', 1299, '2026-02', 'host_1', '2026-02-15T00:59:59Z')",
    ] {
        let repo = setup_repo().await;
        repo.create_plan(&sample_plan_input("p", "chat", due))
            .await
            .expect("plan");
        repo.upsert_plan_member("p", "u1", MemberStatus::Active, "2026-01-01T00:00:00Z")
            .await
            .expect("member");
        let snapshot = || async { repo.billing_snapshot("p").await.expect("read").expect("plan") };
        let mut bill = RecordCycleInput {
            cycle_id: "cyc".to_owned(),
            plan_id: "p".to_owned(),
            cycle_key: "2026-02".to_owned(),
            due_date: due,
            total_cents: 2_598,
            cycle_index: 0,
            next_bill_date: CivilDate::new(2026, 3, 15).expect("next"),
            debits: Vec::new(),
            snapshot: snapshot().await,
            charged_ahead_ids: Vec::new(),
            now_iso: "2026-02-15T01:00:00Z".to_owned(),
        };
        repo.executor().execute(change, &[]).await.expect("change");
        let outcome = repo.record_cycle_with_messages(&bill, &[]).await;
        assert_eq!(outcome, Ok(RecordCycleOutcome::Changed), "{change}");

        bill.snapshot = snapshot().await;
        bill.charged_ahead_ids = vec!["by-hand".to_owned()];
        let outcome = repo.record_cycle_with_messages(&bill, &[]).await;
        let is_active = !change.contains("SET status = 'archived'") && !change.contains("plans SET status = 'paused'");
        assert_eq!(outcome == Ok(RecordCycleOutcome::Recorded), is_active, "{change}");
        if change.contains("by-hand") {
            let entries = repo.list_ledger_entries("p").await.expect("ledger");
            assert_eq!(entries[0].cycle_id.as_deref(), Some("cyc"));
        }
    }
}

#[tokio::test]
async fn count_pending_claims_for_plans_aggregates_pending_only() {
    let repo = setup_repo().await;
    let due = CivilDate::new(2026, 5, 1).expect("due");
    assert_eq!(
        repo.count_pending_claims_for_plans(&[])
            .await
            .expect("empty"),
        0
    );

    for pid in ["p1", "p2", "p3"] {
        repo.create_plan(&sample_plan_input(pid, "chat_1", due))
            .await
            .expect("create plan");
    }

    let make_claim = |id: &str, plan_id: &str, member: &str| PaymentClaim {
        id: id.to_owned(),
        plan_id: plan_id.to_owned(),
        member_user_id: member.to_owned(),
        amount_cents: 500,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2026-05-01T00:00:00Z".to_owned(),
        reviewed_at: None,
    };

    repo.create_pending_claim(&make_claim("c1", "p1", "u1"))
        .await
        .expect("c1");
    repo.create_pending_claim(&make_claim("c2", "p1", "u2"))
        .await
        .expect("c2");
    let c3 = make_claim("c3", "p2", "u1");
    repo.create_pending_claim(&c3).await.expect("c3");
    let c4 = make_claim("c4", "p2", "u2");
    repo.create_pending_claim(&c4).await.expect("c4");
    repo.create_pending_claim(&make_claim("c5", "p3", "u1"))
        .await
        .expect("c5");

    // Transition c4 to rejected so it is no longer counted.
    let mut rejected = c4;
    rejected.status = ClaimStatus::Rejected;
    rejected.reviewed_by = Some("host_1".to_owned());
    rejected.reviewed_at = Some("2026-05-01T01:00:00Z".to_owned());
    assert!(
        repo.apply_claim_transition(&rejected, None)
            .await
            .expect("reject c4")
    );

    assert_eq!(
        repo.count_pending_claims_for_plans(&["p1", "p2"])
            .await
            .expect("p1+p2"),
        3
    );
    assert_eq!(
        repo.count_pending_claims_for_plans(&["p1"])
            .await
            .expect("p1"),
        2
    );
    assert_eq!(
        repo.count_pending_claims_for_plans(&["p2"])
            .await
            .expect("p2"),
        1
    );
    // Duplicate plan IDs and >100 IDs must deduplicate and never hit DO's 100-param ceiling.
    let mut wide_ids: Vec<String> = (0..120).map(|i| format!("missing_{i}")).collect();
    wide_ids.push("p1".to_owned());
    wide_ids.push("p1".to_owned());
    wide_ids.push("p2".to_owned());
    let wide_refs: Vec<&str> = wide_ids.iter().map(String::as_str).collect();
    assert_eq!(
        repo.count_pending_claims_for_plans(&wide_refs)
            .await
            .expect("dedup + >100 plan IDs"),
        3
    );
}

#[tokio::test]
async fn sql_row_mismatch_redacts_cell_value_and_update_plan_rejects_missing() {
    let repo = setup_repo().await;
    let row = repo
        .executor()
        .query_one("SELECT '+6591234567'", &[])
        .await
        .expect("query")
        .expect("row");
    let err = row.get_i64(0).expect_err("text is not int");
    let msg = err.to_string();
    assert!(!msg.contains("91234567"), "error leaked cell value: {msg}");
    assert!(
        msg.contains("TEXT"),
        "expected variant kind in error: {msg}"
    );

    let missing = repo
        .update_plan(
            "nonexistent_plan",
            &PlanPatch {
                name: Some("Ghost".to_owned()),
                ..PlanPatch::default()
            },
            "2026-05-01T00:00:00Z",
        )
        .await;
    assert_eq!(missing, Err(StorageError::NotFound));

    // Stale optimistic update with next_bill_date returns Ok(false) and rolls back carry_hand_charges.
    let due = CivilDate::new(2026, 5, 1).expect("due");
    repo.create_plan(&sample_plan_input("p_guard", "chat_1", due))
        .await
        .expect("create plan");
    repo.append_ledger_entry(&LedgerEntry {
        id: "hand_1".to_owned(),
        plan_id: "p_guard".to_owned(),
        cycle_id: None,
        member_user_id: "u1".to_owned(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 500,
        note: Some("2026-05".to_owned()),
        actor_user_id: "host_1".to_owned(),
        created_at: "2026-04-20T00:00:00Z".to_owned(),
    })
    .await
    .expect("hand charge");
    let stale = repo
        .update_plan(
            "p_guard",
            &PlanPatch {
                next_bill_date: Some(CivilDate::new(2026, 6, 1).expect("jun")),
                only_if_next_bill_is: Some(CivilDate::new(2026, 4, 1).expect("stale")),
                ..PlanPatch::default()
            },
            "2026-05-01T00:00:00Z",
        )
        .await
        .expect("stale update");
    assert!(!stale);
    let entries = repo
        .list_ledger_entries("p_guard")
        .await
        .expect("list entries");
    assert_eq!(
        entries[0].note.as_deref(),
        Some("2026-05"),
        "stale update must roll back carry_hand_charges"
    );
}
