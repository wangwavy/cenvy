use std::collections::BTreeMap;

use ledger_core::{
    Cadence, CivilDate, ClaimAction, ClaimStatus, ClaimTransition, CycleDebitRequest, LedgerEntry,
    LedgerEntryKind, LedgerError, MemberStatus, PaymentClaim, Plan, PlanMember, PlanStatus,
    RoundingMode, build_cycle_debits, compute_member_balances, debts_since,
    preview_member_share_cents, transition_claim,
};

fn entry(id: &str, member_user_id: &str, kind: LedgerEntryKind, amount_cents: i64) -> LedgerEntry {
    LedgerEntry {
        id: id.to_owned(),
        plan_id: "plan-1".to_owned(),
        cycle_id: None,
        member_user_id: member_user_id.to_owned(),
        kind,
        amount_cents,
        note: None,
        actor_user_id: "host-1".to_owned(),
        created_at: "2027-01-01T00:00:00Z".to_owned(),
    }
}

fn sample_plan(host_participates: bool, rounding_mode: RoundingMode, total_cents: u64) -> Plan {
    Plan {
        id: "plan-1".to_owned(),
        chat_id: "chat-1".to_owned(),
        name: "Family Plan".to_owned(),
        host_user_id: "host-1".to_owned(),
        total_cents,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode,
        host_participates,
        split_seats: None,
        reminder_days: vec![1, 3, 7],
        next_bill_date: CivilDate::new(2027, 2, 1).expect("valid date"),
        cycle_count: 1,
        status: PlanStatus::Active,
    }
}

fn member(user_id: &str, status: MemberStatus) -> PlanMember {
    PlanMember {
        plan_id: "plan-1".to_owned(),
        user_id: user_id.to_owned(),
        status,
        snoozed_until_sgt: None,
    }
}

fn claim(id: &str, member_user_id: &str, amount_cents: u64, status: ClaimStatus) -> PaymentClaim {
    PaymentClaim {
        id: id.to_owned(),
        plan_id: "plan-1".to_owned(),
        member_user_id: member_user_id.to_owned(),
        amount_cents,
        proof_file_id: Some("file-1".to_owned()),
        status,
        reviewed_by: None,
        created_at: "2027-01-02T00:00:00Z".to_owned(),
        reviewed_at: None,
    }
}

#[test]
fn compute_member_balances_empty_returns_empty_map() {
    let balances = compute_member_balances(&[]).expect("empty ledger should succeed");
    assert!(balances.is_empty());
}

#[test]
fn compute_member_balances_tracks_arrears_credit_and_signed_adjustments() {
    let entries = vec![
        entry("e1", "bob", LedgerEntryKind::Debit, 1000),
        entry("e2", "alice", LedgerEntryKind::Debit, 1000),
        entry("e3", "alice", LedgerEntryKind::PaymentConfirmed, 1500),
        entry("e4", "carol", LedgerEntryKind::CreditPrepay, 500),
        entry("e5", "bob", LedgerEntryKind::OneOffDebit, 250),
        entry("e6", "bob", LedgerEntryKind::Adjustment, -150),
        entry("e7", "alice", LedgerEntryKind::Adjustment, 200),
        entry("e8", "dave", LedgerEntryKind::Debit, 400),
        entry("e9", "dave", LedgerEntryKind::PaymentConfirmed, 400),
    ];

    let balances = compute_member_balances(&entries).expect("valid ledger entries");

    let expected = BTreeMap::from([
        ("alice".to_owned(), -300), // 1000 - 1500 + 200 = -300 (credit)
        ("bob".to_owned(), 1100),   // 1000 + 250 - 150 = 1100 (arrears)
        ("carol".to_owned(), -500), // -500 (credit)
        ("dave".to_owned(), 0),     // settled
    ]);
    assert_eq!(balances, expected);
    assert_eq!(
        balances.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["alice", "bob", "carol", "dave"]
    );
}

#[test]
fn compute_member_balances_rejects_invalid_amounts() {
    let invalid_cases = [
        (LedgerEntryKind::Debit, 0),
        (LedgerEntryKind::Debit, -100),
        (LedgerEntryKind::OneOffDebit, 0),
        (LedgerEntryKind::OneOffDebit, -1),
        (LedgerEntryKind::PaymentConfirmed, 0),
        (LedgerEntryKind::PaymentConfirmed, -50),
        (LedgerEntryKind::CreditPrepay, 0),
        (LedgerEntryKind::CreditPrepay, -1),
        (LedgerEntryKind::Adjustment, 0),
    ];

    for (idx, (kind, amount)) in invalid_cases.into_iter().enumerate() {
        let entries = vec![entry(&format!("e-{idx}"), "alice", kind, amount)];
        assert_eq!(
            compute_member_balances(&entries),
            Err(LedgerError::InvalidAmount),
            "expected InvalidAmount for kind={kind:?}, amount={amount}"
        );
    }
}

#[test]
fn compute_member_balances_detects_i64_overflow_and_underflow() {
    let debit_overflow = vec![
        entry("e1", "alice", LedgerEntryKind::Debit, i64::MAX),
        entry("e2", "alice", LedgerEntryKind::Debit, 1),
    ];
    assert_eq!(
        compute_member_balances(&debit_overflow),
        Err(LedgerError::ArithmeticOverflow)
    );

    let one_off_overflow = vec![
        entry("e1", "alice", LedgerEntryKind::Debit, i64::MAX),
        entry("e2", "alice", LedgerEntryKind::OneOffDebit, 1),
    ];
    assert_eq!(
        compute_member_balances(&one_off_overflow),
        Err(LedgerError::ArithmeticOverflow)
    );

    let payment_underflow = vec![
        entry("e1", "alice", LedgerEntryKind::Adjustment, i64::MIN),
        entry("e2", "alice", LedgerEntryKind::PaymentConfirmed, 1),
    ];
    assert_eq!(
        compute_member_balances(&payment_underflow),
        Err(LedgerError::ArithmeticOverflow)
    );

    let prepay_underflow = vec![
        entry("e1", "alice", LedgerEntryKind::Adjustment, i64::MIN),
        entry("e2", "alice", LedgerEntryKind::CreditPrepay, 1),
    ];
    assert_eq!(
        compute_member_balances(&prepay_underflow),
        Err(LedgerError::ArithmeticOverflow)
    );

    let adj_pos_overflow = vec![
        entry("e1", "alice", LedgerEntryKind::Debit, i64::MAX),
        entry("e2", "alice", LedgerEntryKind::Adjustment, 1),
    ];
    assert_eq!(
        compute_member_balances(&adj_pos_overflow),
        Err(LedgerError::ArithmeticOverflow)
    );

    let adj_neg_overflow = vec![
        entry("e1", "alice", LedgerEntryKind::Adjustment, i64::MIN),
        entry("e2", "alice", LedgerEntryKind::Adjustment, -1),
    ];
    assert_eq!(
        compute_member_balances(&adj_neg_overflow),
        Err(LedgerError::ArithmeticOverflow)
    );

    // Boundary values that do not overflow must succeed.
    let boundary_ok = vec![
        entry("e1", "alice", LedgerEntryKind::Debit, i64::MAX),
        entry("e2", "alice", LedgerEntryKind::PaymentConfirmed, i64::MAX),
        entry("e3", "bob", LedgerEntryKind::Adjustment, i64::MIN),
    ];
    assert_eq!(
        compute_member_balances(&boundary_ok),
        Ok(BTreeMap::from([
            ("alice".to_owned(), 0),
            ("bob".to_owned(), i64::MIN),
        ]))
    );
}

#[test]
fn build_cycle_debits_skips_host_and_inactive_members_in_deterministic_order() {
    let plan = sample_plan(true, RoundingMode::HostSafeCeil, 1000);
    let members = vec![
        member("charlie", MemberStatus::Active),
        member("host-1", MemberStatus::Active),
        member("paused-user", MemberStatus::Paused),
        member("alice", MemberStatus::Active),
        member("removed-user", MemberStatus::Removed),
    ];

    let req = CycleDebitRequest {
        plan: &plan,
        members: &members,
        cycle_id: "cyc-2027-02",
        cycle_key: "2027-02",
        cycle_index: 1,
        created_at: "2027-02-01T09:00:00+08:00",
    };

    let mut seq = 0usize;
    let debits = build_cycle_debits(&req, |uid| {
        seq += 1;
        format!("entry-{seq}-{uid}")
    })
    .expect("cycle debits should build");

    // 3 active slots (host-1, alice, charlie): ceil(1000 / 3) = 334 each.
    // Only non-host active members receive debit entries, sorted by user_id: alice, charlie.
    assert_eq!(
        debits,
        vec![
            LedgerEntry {
                id: "entry-1-alice".to_owned(),
                plan_id: "plan-1".to_owned(),
                cycle_id: Some("cyc-2027-02".to_owned()),
                member_user_id: "alice".to_owned(),
                kind: LedgerEntryKind::Debit,
                amount_cents: 334,
                note: Some("2027-02".to_owned()),
                actor_user_id: "host-1".to_owned(),
                created_at: "2027-02-01T09:00:00+08:00".to_owned(),
            },
            LedgerEntry {
                id: "entry-2-charlie".to_owned(),
                plan_id: "plan-1".to_owned(),
                cycle_id: Some("cyc-2027-02".to_owned()),
                member_user_id: "charlie".to_owned(),
                kind: LedgerEntryKind::Debit,
                amount_cents: 334,
                note: Some("2027-02".to_owned()),
                actor_user_id: "host-1".to_owned(),
                created_at: "2027-02-01T09:00:00+08:00".to_owned(),
            },
        ]
    );
}

#[test]
fn build_cycle_debits_respects_fair_rotation_and_empty_member_set() {
    let plan = sample_plan(false, RoundingMode::FairRotation, 1000);
    let members = vec![
        member("bob", MemberStatus::Active),
        member("alice", MemberStatus::Active),
        member("carol", MemberStatus::Active),
    ];

    let req = CycleDebitRequest {
        plan: &plan,
        members: &members,
        cycle_id: "cyc-1",
        cycle_key: "2027-02",
        cycle_index: 1,
        created_at: "2027-02-01T00:00:00Z",
    };

    let debits = build_cycle_debits(&req, |uid| format!("id-{uid}")).expect("debits");
    // 1000 / 3 = 333 rem 1; shift=1 -> slot 1 (bob) gets 334, alice & carol get 333.
    let amounts: Vec<(&str, i64)> = debits
        .iter()
        .map(|e| (e.member_user_id.as_str(), e.amount_cents))
        .collect();
    assert_eq!(amounts, vec![("alice", 333), ("bob", 334), ("carol", 333)]);

    // Only host/inactive members -> empty debit vector.
    let no_billable = vec![
        member("host-1", MemberStatus::Active),
        member("alice", MemberStatus::Paused),
    ];
    let empty_req = CycleDebitRequest {
        members: &no_billable,
        ..req
    };
    let empty_debits =
        build_cycle_debits(&empty_req, |uid| format!("id-{uid}")).expect("empty debits");
    assert!(empty_debits.is_empty());
}

#[test]
fn build_cycle_debits_rejects_zero_total_and_i64_share_overflow() {
    let zero_plan = sample_plan(false, RoundingMode::HostSafeCeil, 0);
    let members = vec![member("alice", MemberStatus::Active)];
    let zero_req = CycleDebitRequest {
        plan: &zero_plan,
        members: &members,
        cycle_id: "cyc-0",
        cycle_key: "2027-02",
        cycle_index: 0,
        created_at: "2027-02-01T00:00:00Z",
    };
    assert_eq!(
        build_cycle_debits(&zero_req, |uid| uid.to_owned()),
        Err(LedgerError::InvalidAmount)
    );

    let overflow_plan = sample_plan(false, RoundingMode::HostSafeCeil, (i64::MAX as u64) + 1);
    let overflow_req = CycleDebitRequest {
        plan: &overflow_plan,
        members: &members,
        cycle_id: "cyc-over",
        cycle_key: "2027-02",
        cycle_index: 0,
        created_at: "2027-02-01T00:00:00Z",
    };
    assert_eq!(
        build_cycle_debits(&overflow_req, |uid| uid.to_owned()),
        Err(LedgerError::ArithmeticOverflow)
    );
}

#[test]
fn transition_claim_confirm_reject_cancel_happy_paths() {
    let pending = claim("c-10", "alice", 750, ClaimStatus::Pending);

    // Confirm by host produces PaymentConfirmed ledger entry.
    let confirmed = transition_claim(
        &pending,
        ClaimAction::Confirm,
        "host-1",
        "host-1",
        "2027-01-03T10:00:00Z",
        "le-100".to_owned(),
    )
    .expect("host confirm should succeed");

    assert_eq!(
        confirmed,
        ClaimTransition {
            updated_claim: PaymentClaim {
                status: ClaimStatus::Confirmed,
                reviewed_by: Some("host-1".to_owned()),
                reviewed_at: Some("2027-01-03T10:00:00Z".to_owned()),
                ..pending.clone()
            },
            ledger_entry: Some(LedgerEntry {
                id: "le-100".to_owned(),
                plan_id: "plan-1".to_owned(),
                cycle_id: None,
                member_user_id: "alice".to_owned(),
                kind: LedgerEntryKind::PaymentConfirmed,
                amount_cents: 750,
                note: Some("claim:c-10".to_owned()),
                actor_user_id: "host-1".to_owned(),
                created_at: "2027-01-03T10:00:00Z".to_owned(),
            }),
        }
    );

    // Reject by host produces no ledger entry.
    let rejected = transition_claim(
        &pending,
        ClaimAction::Reject,
        "host-1",
        "host-1",
        "2027-01-03T11:00:00Z",
        "le-unused".to_owned(),
    )
    .expect("host reject should succeed");
    assert_eq!(rejected.updated_claim.status, ClaimStatus::Rejected);
    assert_eq!(
        rejected.updated_claim.reviewed_by.as_deref(),
        Some("host-1")
    );
    assert_eq!(
        rejected.updated_claim.reviewed_at.as_deref(),
        Some("2027-01-03T11:00:00Z")
    );
    assert_eq!(rejected.ledger_entry, None);

    // Cancel by claim owner (member) succeeds with no ledger entry.
    let cancelled_by_member = transition_claim(
        &pending,
        ClaimAction::Cancel,
        "alice",
        "host-1",
        "2027-01-03T12:00:00Z",
        "le-unused".to_owned(),
    )
    .expect("member cancel should succeed");
    assert_eq!(
        cancelled_by_member.updated_claim.status,
        ClaimStatus::Cancelled
    );
    assert_eq!(
        cancelled_by_member.updated_claim.reviewed_by.as_deref(),
        Some("alice")
    );
    assert_eq!(cancelled_by_member.ledger_entry, None);

    // Cancel by host also succeeds with no ledger entry.
    let cancelled_by_host = transition_claim(
        &pending,
        ClaimAction::Cancel,
        "host-1",
        "host-1",
        "2027-01-03T13:00:00Z",
        "le-unused".to_owned(),
    )
    .expect("host cancel should succeed");
    assert_eq!(
        cancelled_by_host.updated_claim.status,
        ClaimStatus::Cancelled
    );
    assert_eq!(
        cancelled_by_host.updated_claim.reviewed_by.as_deref(),
        Some("host-1")
    );
    assert_eq!(cancelled_by_host.ledger_entry, None);
}

#[test]
fn transition_claim_enforces_authorization_pending_state_and_amount_bounds() {
    let pending = claim("c-10", "alice", 750, ClaimStatus::Pending);

    // Authorization checks.
    assert_eq!(
        transition_claim(
            &pending,
            ClaimAction::Confirm,
            "alice",
            "host-1",
            "2027-01-03T10:00:00Z",
            "le-1".to_owned(),
        ),
        Err(LedgerError::Unauthorized)
    );
    assert_eq!(
        transition_claim(
            &pending,
            ClaimAction::Reject,
            "alice",
            "host-1",
            "2027-01-03T10:00:00Z",
            "le-1".to_owned(),
        ),
        Err(LedgerError::Unauthorized)
    );
    assert_eq!(
        transition_claim(
            &pending,
            ClaimAction::Cancel,
            "bob",
            "host-1",
            "2027-01-03T10:00:00Z",
            "le-1".to_owned(),
        ),
        Err(LedgerError::Unauthorized)
    );

    // Non-pending claim checks.
    for status in [
        ClaimStatus::Confirmed,
        ClaimStatus::Rejected,
        ClaimStatus::Cancelled,
    ] {
        let non_pending = claim("c-11", "alice", 750, status);
        for action in [
            ClaimAction::Confirm,
            ClaimAction::Reject,
            ClaimAction::Cancel,
        ] {
            assert_eq!(
                transition_claim(
                    &non_pending,
                    action,
                    "host-1",
                    "host-1",
                    "2027-01-03T10:00:00Z",
                    "le-1".to_owned(),
                ),
                Err(LedgerError::ClaimNotPending)
            );
        }
    }

    // Invalid claim amounts on confirm.
    let zero_claim = claim("c-12", "alice", 0, ClaimStatus::Pending);
    assert_eq!(
        transition_claim(
            &zero_claim,
            ClaimAction::Confirm,
            "host-1",
            "host-1",
            "2027-01-03T10:00:00Z",
            "le-1".to_owned(),
        ),
        Err(LedgerError::InvalidAmount)
    );

    let overflow_claim = claim("c-13", "alice", (i64::MAX as u64) + 1, ClaimStatus::Pending);
    assert_eq!(
        transition_claim(
            &overflow_claim,
            ClaimAction::Confirm,
            "host-1",
            "host-1",
            "2027-01-03T10:00:00Z",
            "le-1".to_owned(),
        ),
        Err(LedgerError::InvalidAmount)
    );
}

#[test]
fn end_to_end_cycle_debit_and_claim_confirmation_updates_balances() {
    let plan = sample_plan(false, RoundingMode::HostSafeCeil, 1000);
    let members = vec![
        member("alice", MemberStatus::Active),
        member("bob", MemberStatus::Active),
    ];
    let req = CycleDebitRequest {
        plan: &plan,
        members: &members,
        cycle_id: "cyc-1",
        cycle_key: "2027-02",
        cycle_index: 0,
        created_at: "2027-02-01T00:00:00Z",
    };

    let mut entries = build_cycle_debits(&req, |uid| format!("debit-{uid}")).expect("debits");
    let alice_claim = claim("clm-1", "alice", 600, ClaimStatus::Pending);

    let transition = transition_claim(
        &alice_claim,
        ClaimAction::Confirm,
        "host-1",
        "host-1",
        "2027-02-02T00:00:00Z",
        "pay-1".to_owned(),
    )
    .expect("confirm");

    if let Some(payment_entry) = transition.ledger_entry {
        entries.push(payment_entry);
    }

    let balances = compute_member_balances(&entries).expect("balances");
    assert_eq!(
        balances,
        BTreeMap::from([("alice".to_owned(), -100), ("bob".to_owned(), 500)])
    );
}

#[test]
fn build_cycle_debits_skips_zero_cent_shares_under_fair_rotation_and_feeds_balances() {
    let plan = sample_plan(true, RoundingMode::FairRotation, 2);
    let members = vec![
        member("host-1", MemberStatus::Active),
        member("alice", MemberStatus::Active),
        member("bob", MemberStatus::Active),
    ];
    let req = CycleDebitRequest {
        plan: &plan,
        members: &members,
        cycle_id: "cyc-subcent",
        cycle_key: "2027-03",
        cycle_index: 0,
        created_at: "2027-03-01T00:00:00Z",
    };

    // 2 cents across 3 slots (host-1, alice, bob) at cycle_index=0:
    // host-1 gets 1, alice gets 1, bob gets 0 (skipped).
    let debits = build_cycle_debits(&req, |uid| format!("debit-{uid}")).expect("debits");
    assert_eq!(debits.len(), 1);
    assert_eq!(debits[0].member_user_id, "alice");
    assert_eq!(debits[0].amount_cents, 1);
    assert!(debits.iter().all(|entry| entry.amount_cents > 0));

    let balances = compute_member_balances(&debits).expect("zero-cent shares skipped cleanly");
    assert_eq!(balances, BTreeMap::from([("alice".to_owned(), 1)]));
}

#[test]
fn build_cycle_debits_ignores_foreign_plan_members() {
    let plan = sample_plan(false, RoundingMode::HostSafeCeil, 1000);
    let members = vec![
        PlanMember {
            plan_id: "plan-2".to_owned(),
            user_id: "alice".to_owned(),
            status: MemberStatus::Paused,
            snoozed_until_sgt: None,
        },
        PlanMember {
            plan_id: "plan-2".to_owned(),
            user_id: "foreign-active".to_owned(),
            status: MemberStatus::Active,
            snoozed_until_sgt: None,
        },
        member("alice", MemberStatus::Active),
        member("bob", MemberStatus::Active),
    ];
    let req = CycleDebitRequest {
        plan: &plan,
        members: &members,
        cycle_id: "cyc-mixed",
        cycle_key: "2027-04",
        cycle_index: 0,
        created_at: "2027-04-01T00:00:00Z",
    };

    let debits = build_cycle_debits(&req, |uid| format!("debit-{uid}")).expect("debits");
    let amounts: Vec<(&str, i64)> = debits
        .iter()
        .map(|entry| (entry.member_user_id.as_str(), entry.amount_cents))
        .collect();
    assert_eq!(amounts, vec![("alice", 500), ("bob", 500)]);
}

#[test]
fn build_cycle_debits_skips_paused_and_archived_plans_and_accepts_cycle_debit_spec() {
    let members = vec![
        member("alice", MemberStatus::Active),
        member("bob", MemberStatus::Active),
    ];

    for status in [PlanStatus::Paused, PlanStatus::Archived] {
        let mut plan = sample_plan(false, RoundingMode::HostSafeCeil, 1000);
        plan.status = status;
        let spec = CycleDebitRequest {
            plan: &plan,
            members: &members,
            cycle_id: "cyc-inactive",
            cycle_key: "2027-05",
            cycle_index: 0,
            created_at: "2027-05-01T00:00:00Z",
        };
        let mut factory_called = false;
        let debits = build_cycle_debits(&spec, |uid| {
            factory_called = true;
            format!("debit-{uid}")
        })
        .expect("inactive plan should return empty debits");
        assert!(debits.is_empty(), "expected no debits for {status:?}");
        assert!(!factory_called, "id_factory must not run for {status:?}");
    }
}

#[test]
fn transition_claim_rejects_blank_ids_and_host_self_review() {
    let pending = claim("c-20", "alice", 500, ClaimStatus::Pending);

    // Blank / whitespace actor or host IDs are rejected for every action.
    for action in [
        ClaimAction::Confirm,
        ClaimAction::Reject,
        ClaimAction::Cancel,
    ] {
        for (actor, host) in [
            ("", "host-1"),
            ("   ", "host-1"),
            ("host-1", ""),
            ("host-1", "   "),
            ("", ""),
        ] {
            assert_eq!(
                transition_claim(
                    &pending,
                    action,
                    actor,
                    host,
                    "2027-01-03T10:00:00Z",
                    "le-1".to_owned(),
                ),
                Err(LedgerError::Unauthorized),
                "expected Unauthorized for action={action:?}, actor={actor:?}, host={host:?}"
            );
        }
    }

    // Host cannot self-confirm or self-reject their own member claim, even if actor == host.
    let host_claim = claim("c-21", "host-1", 500, ClaimStatus::Pending);
    assert_eq!(
        transition_claim(
            &host_claim,
            ClaimAction::Confirm,
            "host-1",
            "host-1",
            "2027-01-03T10:00:00Z",
            "le-1".to_owned(),
        ),
        Err(LedgerError::Unauthorized)
    );
    assert_eq!(
        transition_claim(
            &host_claim,
            ClaimAction::Reject,
            "host-1",
            "host-1",
            "2027-01-03T10:00:00Z",
            "le-1".to_owned(),
        ),
        Err(LedgerError::Unauthorized)
    );

    // Host cancelling their own claim remains allowed.
    let cancelled = transition_claim(
        &host_claim,
        ClaimAction::Cancel,
        "host-1",
        "host-1",
        "2027-01-03T10:00:00Z",
        "le-unused".to_owned(),
    )
    .expect("host cancel of own claim should succeed");
    assert_eq!(cancelled.updated_claim.status, ClaimStatus::Cancelled);
    assert_eq!(cancelled.ledger_entry, None);
}

#[test]
fn preview_member_share_cents_returns_share_for_seats_or_members_and_none_when_empty() {
    // 1. split_seats = Some(3), total_cents = 1500, 0 joined members -> Some(500).
    let mut plan = sample_plan(true, RoundingMode::HostSafeCeil, 1500);
    plan.split_seats = Some(3);
    assert_eq!(preview_member_share_cents(&plan, &[], ""), Some(500));

    // 2. split_seats = None, host_participates = true, 1 active non-host member -> Some(750).
    let mut auto_plan = sample_plan(true, RoundingMode::HostSafeCeil, 1500);
    auto_plan.split_seats = None;
    assert_eq!(
        preview_member_share_cents(&auto_plan, &[member("alice", MemberStatus::Active)], ""),
        Some(750)
    );

    // 3. split_seats = None, host_participates = false, 0 active members -> None.
    let mut no_host_auto = sample_plan(false, RoundingMode::HostSafeCeil, 1500);
    no_host_auto.split_seats = None;
    assert_eq!(preview_member_share_cents(&no_host_auto, &[], ""), None);

    // 4. split_seats = None, host_participates = true, 0 active non-host members (only host) -> None.
    assert_eq!(
        preview_member_share_cents(&auto_plan, &[member("host-1", MemberStatus::Active)], ""),
        None
    );

    // 5. split_seats = Some(3), 3 active non-host members + host (active_slots = 4 > 3) -> Some(375).
    let members_overflow = vec![
        member("host-1", MemberStatus::Active),
        member("alice", MemberStatus::Active),
        member("bob", MemberStatus::Active),
        member("charlie", MemberStatus::Active),
    ];
    assert_eq!(
        preview_member_share_cents(&plan, &members_overflow, ""),
        Some(375)
    );

    // 6. FairRotation with total_cents = 1000, split_seats = Some(3), cycle_count = 0, host_participates = false -> Some(334).
    let mut fair_plan = sample_plan(false, RoundingMode::FairRotation, 1000);
    fair_plan.split_seats = Some(3);
    fair_plan.cycle_count = 0;
    assert_eq!(preview_member_share_cents(&fair_plan, &[], ""), Some(334));

    // Edge guards: total_cents = 0 or split_seats = Some(0) -> None; foreign/inactive members ignored.
    let mut zero_total = plan.clone();
    zero_total.total_cents = 0;
    assert_eq!(preview_member_share_cents(&zero_total, &[], ""), None);

    let mut zero_seats = plan.clone();
    zero_seats.split_seats = Some(0);
    assert_eq!(preview_member_share_cents(&zero_seats, &[], ""), None);

    // Member and non-member previews agree on blank-ID rejection and u64::MAX HostSafeCeil.
    let blank_members = vec![
        member("alice", MemberStatus::Active),
        member("  ", MemberStatus::Active),
    ];
    assert_eq!(
        preview_member_share_cents(&plan, &blank_members, "alice"),
        None
    );
    assert_eq!(preview_member_share_cents(&plan, &blank_members, ""), None);

    let mut max_plan = sample_plan(true, RoundingMode::HostSafeCeil, u64::MAX);
    max_plan.split_seats = None;
    let one_member = vec![member("alice", MemberStatus::Active)];
    assert_eq!(
        preview_member_share_cents(&max_plan, &one_member, "alice"),
        preview_member_share_cents(&max_plan, &one_member, "")
    );
}

#[test]
fn debts_since_tracks_oldest_unpaid_sgt_day_and_resets_after_settlement() {
    let at = |id: &str, kind: LedgerEntryKind, cents: i64, ts: &str| {
        let mut e = entry(id, "alice", kind, cents);
        e.created_at = ts.to_owned();
        e
    };
    let entries = vec![
        at("e1", LedgerEntryKind::Debit, 500, "2027-01-01T01:00:00Z"),
        at(
            "e2",
            LedgerEntryKind::PaymentConfirmed,
            500,
            "2027-01-02T01:00:00Z",
        ),
        // 16:00:00Z on Jan 10 is Jan 11 SGT
        at("e3", LedgerEntryKind::Debit, 350, "2027-01-10T16:00:00Z"),
        at("e4", LedgerEntryKind::Debit, 350, "2027-01-15T01:00:00Z"),
    ];
    let since = debts_since(&entries).expect("debts_since");
    assert_eq!(
        since.get("alice").copied(),
        Some(CivilDate::new(2027, 1, 11).unwrap())
    );
}

#[test]
fn preview_member_share_cents_handles_fair_rotation_seats_and_blank_claim_member_rejected() {
    // FairRotation with 3 active members, split_seats=Some(1), total_cents=1000 ->
    // effective_n=3, cycle_count=1 -> sorted [alice, bob, carol], shift=1 -> bob gets 334.
    let mut plan = sample_plan(false, RoundingMode::FairRotation, 1000);
    plan.split_seats = Some(1);
    plan.cycle_count = 1;
    let members = vec![
        member("carol", MemberStatus::Active),
        member("alice", MemberStatus::Active),
        member("bob", MemberStatus::Active),
    ];
    assert_eq!(
        preview_member_share_cents(&plan, &members, "alice"),
        Some(333)
    );
    assert_eq!(
        preview_member_share_cents(&plan, &members, "bob"),
        Some(334)
    );
    assert_eq!(
        preview_member_share_cents(&plan, &members, "carol"),
        Some(333)
    );

    // transition_claim rejects blank claim.member_user_id on Confirm.
    let claim = PaymentClaim {
        id: "clm-blank".to_owned(),
        plan_id: "plan-1".to_owned(),
        member_user_id: "   ".to_owned(),
        amount_cents: 500,
        status: ClaimStatus::Pending,
        proof_file_id: None,
        created_at: "2027-01-01T00:00:00Z".to_owned(),
        reviewed_by: None,
        reviewed_at: None,
    };
    let err = transition_claim(
        &claim,
        ClaimAction::Confirm,
        "host-1",
        "host-1",
        "2027-01-02T00:00:00Z",
        "led-blank".to_owned(),
    )
    .expect_err("blank member_user_id must be rejected");
    assert_eq!(err, LedgerError::InvalidParticipants);
}
