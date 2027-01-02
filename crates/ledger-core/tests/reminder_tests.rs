use std::collections::{BTreeMap, BTreeSet};

use ledger_core::{
    Cadence, CivilDate, ClaimStatus, CycleDebitRequest, CycleRef, LedgerEntry, LedgerEntryKind,
    MemberStatus, PaymentClaim, Plan, PlanMember, PlanStatus, ReminderAction, ReminderEvalInput,
    ReminderTone, RoundingMode, advance_cycle_date, build_cycle_debits, compute_member_balances,
    evaluate_reminders, member_reminder_offset,
};

fn date(year: u16, month: u8, day: u8) -> CivilDate {
    CivilDate::new(year, month, day).expect("valid test date")
}

fn sample_plan(status: PlanStatus, reminder_days: Vec<u16>) -> Plan {
    Plan {
        id: "plan-1".to_owned(),
        chat_id: "chat-1".to_owned(),
        name: "Streaming Bundle".to_owned(),
        host_user_id: "host-1".to_owned(),
        total_cents: 3000,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days,
        next_bill_date: date(2027, 2, 1),
        cycle_count: 1,
        status,
    }
}

fn cycle(due_date: CivilDate) -> CycleRef<'static> {
    CycleRef {
        id: "cycle-2027-01",
        due_date,
    }
}

fn member(user_id: &str, status: MemberStatus, snoozed_until_sgt: Option<CivilDate>) -> PlanMember {
    PlanMember {
        plan_id: "plan-1".to_owned(),
        user_id: user_id.to_owned(),
        status,
        snoozed_until_sgt,
    }
}

fn claim(id: &str, plan_id: &str, member_user_id: &str, status: ClaimStatus) -> PaymentClaim {
    PaymentClaim {
        id: id.to_owned(),
        plan_id: plan_id.to_owned(),
        member_user_id: member_user_id.to_owned(),
        amount_cents: 1000,
        proof_file_id: Some("proof-1".to_owned()),
        status,
        reviewed_by: None,
        created_at: "2027-01-03T00:00:00Z".to_owned(),
        reviewed_at: None,
    }
}

#[test]
fn evaluate_reminders_skips_archived_plans() {
    let plan = sample_plan(PlanStatus::Archived, vec![3, 7, 14]);
    let members = vec![member("alice", MemberStatus::Active, None)];
    let balances = BTreeMap::from([("alice".to_owned(), 1000)]);
    let sent_offsets = BTreeSet::new();

    let actions = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 15),
    });

    assert!(actions.is_empty());
}

#[test]
fn evaluate_reminders_still_reminds_arrears_on_paused_plans() {
    let plan = sample_plan(PlanStatus::Paused, vec![3, 7, 14]);
    let members = vec![member("alice", MemberStatus::Active, None)];
    let balances = BTreeMap::from([("alice".to_owned(), 1250)]);
    let sent_offsets = BTreeSet::new();

    let actions = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 4),
    });

    assert_eq!(
        actions,
        vec![ReminderAction {
            plan_id: "plan-1".to_owned(),
            cycle_id: "cycle-2027-01".to_owned(),
            member_user_id: "alice".to_owned(),
            offset_days: 3,
            tone: ReminderTone::Gentle,
            amount_owed_cents: 1250,
        }]
    );
}

#[test]
fn evaluate_reminders_returns_empty_before_due_date_or_when_no_offset_reached() {
    let plan = sample_plan(PlanStatus::Active, vec![3, 7, 14]);
    let members = vec![member("alice", MemberStatus::Active, None)];
    let balances = BTreeMap::from([("alice".to_owned(), 1000)]);
    let sent_offsets = BTreeSet::new();

    let before_due = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 10)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 9),
    });
    assert!(before_due.is_empty());

    let before_first_offset = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 10)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 12),
    });
    assert!(before_first_offset.is_empty());

    let empty_schedule_plan = sample_plan(PlanStatus::Active, vec![]);
    let empty_schedule = evaluate_reminders(&ReminderEvalInput {
        plan: &empty_schedule_plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 20),
    });
    assert!(empty_schedule.is_empty());
}

#[test]
fn evaluate_reminders_skips_host_settled_credit_pending_claim_snoozed_and_already_sent() {
    let plan = sample_plan(PlanStatus::Active, vec![3, 7, 14]);
    let members = vec![
        member("host-1", MemberStatus::Active, None),
        member("settled", MemberStatus::Active, None),
        member("missing-balance", MemberStatus::Active, None),
        member("credited", MemberStatus::Active, None),
        member("has-pending-claim", MemberStatus::Active, None),
        member("paid-part", MemberStatus::Active, None),
        member("other-plan-pending", MemberStatus::Active, None),
        member("rejected-claim", MemberStatus::Active, None),
        member("snoozed", MemberStatus::Active, Some(date(2027, 1, 5))),
        member("already-sent", MemberStatus::Active, None),
        member("sent-earlier-offset", MemberStatus::Active, None),
    ];
    let balances = BTreeMap::from([
        ("host-1".to_owned(), 1000),
        ("settled".to_owned(), 0),
        ("credited".to_owned(), -700),
        ("has-pending-claim".to_owned(), 1000),
        ("paid-part".to_owned(), 1500),
        ("other-plan-pending".to_owned(), 900),
        ("rejected-claim".to_owned(), 800),
        ("snoozed".to_owned(), 1000),
        ("already-sent".to_owned(), 1000),
        ("sent-earlier-offset".to_owned(), 1100),
    ]);
    let pending_claims = vec![
        claim("c1", "plan-1", "has-pending-claim", ClaimStatus::Pending),
        claim(
            "c2",
            "plan-other",
            "other-plan-pending",
            ClaimStatus::Pending,
        ),
        claim("c3", "plan-1", "rejected-claim", ClaimStatus::Rejected),
        claim("c4", "plan-1", "paid-part", ClaimStatus::Pending),
    ];
    let sent_offsets = BTreeSet::from([
        ("already-sent".to_owned(), 3),
        ("sent-earlier-offset".to_owned(), 1),
    ]);

    let actions = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &pending_claims,
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 4),
    });

    assert_eq!(
        actions,
        vec![
            ReminderAction {
                plan_id: "plan-1".to_owned(),
                cycle_id: "cycle-2027-01".to_owned(),
                member_user_id: "other-plan-pending".to_owned(),
                offset_days: 3,
                tone: ReminderTone::Gentle,
                amount_owed_cents: 900,
            },
            // Only what is left after the payment that waits for the host.
            ReminderAction {
                plan_id: "plan-1".to_owned(),
                cycle_id: "cycle-2027-01".to_owned(),
                member_user_id: "paid-part".to_owned(),
                offset_days: 3,
                tone: ReminderTone::Gentle,
                amount_owed_cents: 500,
            },
            ReminderAction {
                plan_id: "plan-1".to_owned(),
                cycle_id: "cycle-2027-01".to_owned(),
                member_user_id: "rejected-claim".to_owned(),
                offset_days: 3,
                tone: ReminderTone::Gentle,
                amount_owed_cents: 800,
            },
            ReminderAction {
                plan_id: "plan-1".to_owned(),
                cycle_id: "cycle-2027-01".to_owned(),
                member_user_id: "sent-earlier-offset".to_owned(),
                offset_days: 3,
                tone: ReminderTone::Gentle,
                amount_owed_cents: 1100,
            },
        ]
    );
}

#[test]
fn evaluate_reminders_resumes_on_snooze_expiry_day() {
    let plan = sample_plan(PlanStatus::Active, vec![3, 7, 14]);
    let members = vec![member(
        "alice",
        MemberStatus::Active,
        Some(date(2027, 1, 5)),
    )];
    let balances = BTreeMap::from([("alice".to_owned(), 1500)]);
    let sent_offsets = BTreeSet::new();

    let before_expiry = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 4),
    });
    assert!(before_expiry.is_empty());

    let on_expiry = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 5),
    });
    assert_eq!(
        on_expiry,
        vec![ReminderAction {
            plan_id: "plan-1".to_owned(),
            cycle_id: "cycle-2027-01".to_owned(),
            member_user_id: "alice".to_owned(),
            offset_days: 3,
            tone: ReminderTone::Gentle,
            amount_owed_cents: 1500,
        }]
    );
}

#[test]
fn evaluate_reminders_includes_removed_and_paused_members_with_arrears() {
    let plan = sample_plan(PlanStatus::Active, vec![3, 7, 14]);
    let members = vec![
        member("paused-owe", MemberStatus::Paused, None),
        member("removed-owe", MemberStatus::Removed, None),
        member("removed-paid", MemberStatus::Removed, None),
    ];
    let balances = BTreeMap::from([
        ("paused-owe".to_owned(), 500),
        ("removed-owe".to_owned(), 750),
        ("removed-paid".to_owned(), 0),
    ]);
    let sent_offsets = BTreeSet::new();

    let actions = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 4),
    });

    assert_eq!(
        actions,
        vec![
            ReminderAction {
                plan_id: "plan-1".to_owned(),
                cycle_id: "cycle-2027-01".to_owned(),
                member_user_id: "paused-owe".to_owned(),
                offset_days: 3,
                tone: ReminderTone::Gentle,
                amount_owed_cents: 500,
            },
            ReminderAction {
                plan_id: "plan-1".to_owned(),
                cycle_id: "cycle-2027-01".to_owned(),
                member_user_id: "removed-owe".to_owned(),
                offset_days: 3,
                tone: ReminderTone::Gentle,
                amount_owed_cents: 750,
            },
        ]
    );
}

#[test]
fn evaluate_reminders_escalates_tones_and_picks_highest_reached_offset() {
    // Unsorted reminder_days should still select the highest reached offset.
    let plan = sample_plan(PlanStatus::Active, vec![14, 3, 7]);
    let members = vec![member("alice", MemberStatus::Active, None)];
    let balances = BTreeMap::from([("alice".to_owned(), 1000)]);
    let sent_offsets = BTreeSet::new();
    let due_date = date(2027, 1, 1);

    let day3 = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(due_date),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 4),
    });
    assert_eq!(day3[0].offset_days, 3);
    assert_eq!(day3[0].tone, ReminderTone::Gentle);

    let day7 = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(due_date),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 8),
    });
    assert_eq!(day7[0].offset_days, 7);
    assert_eq!(day7[0].tone, ReminderTone::Firm);

    let day14 = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(due_date),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 15),
    });
    assert_eq!(day14[0].offset_days, 14);
    assert_eq!(day14[0].tone, ReminderTone::Final);

    // Verify exact tone boundaries: 0..=3 Gentle, 4..=7 Firm, >=8 Final.
    let boundary_plan = sample_plan(PlanStatus::Active, vec![0, 4, 8]);
    let day0 = evaluate_reminders(&ReminderEvalInput {
        plan: &boundary_plan,
        latest_cycle: cycle(due_date),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 1),
    });
    assert_eq!(day0[0].offset_days, 0);
    assert_eq!(day0[0].tone, ReminderTone::Gentle);

    let day4 = evaluate_reminders(&ReminderEvalInput {
        plan: &boundary_plan,
        latest_cycle: cycle(due_date),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 5),
    });
    assert_eq!(day4[0].offset_days, 4);
    assert_eq!(day4[0].tone, ReminderTone::Firm);

    let day8 = evaluate_reminders(&ReminderEvalInput {
        plan: &boundary_plan,
        latest_cycle: cycle(due_date),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 9),
    });
    assert_eq!(day8[0].offset_days, 8);
    assert_eq!(day8[0].tone, ReminderTone::Final);
}

#[test]
fn evaluate_reminders_deduplicates_and_sorts_deterministically_by_member_user_id() {
    let plan = sample_plan(PlanStatus::Active, vec![3, 7, 14]);
    let members = vec![
        member("zoe", MemberStatus::Active, None),
        member("alice", MemberStatus::Active, None),
        member("bob", MemberStatus::Active, None),
        member("alice", MemberStatus::Active, None),
    ];
    let balances = BTreeMap::from([
        ("zoe".to_owned(), 300),
        ("alice".to_owned(), 100),
        ("bob".to_owned(), 200),
    ]);
    let sent_offsets = BTreeSet::new();

    let actions = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 8),
    });

    let member_ids: Vec<&str> = actions
        .iter()
        .map(|action| action.member_user_id.as_str())
        .collect();
    assert_eq!(member_ids, vec!["alice", "bob", "zoe"]);
}

#[test]
fn evaluate_reminders_ignores_foreign_plan_members_and_snoozes() {
    let plan = sample_plan(PlanStatus::Active, vec![3, 7, 14]);
    let members = vec![
        PlanMember {
            plan_id: "plan-other".to_owned(),
            user_id: "alice".to_owned(),
            status: MemberStatus::Removed,
            snoozed_until_sgt: Some(date(2027, 1, 20)),
        },
        PlanMember {
            plan_id: "plan-other".to_owned(),
            user_id: "foreign-only".to_owned(),
            status: MemberStatus::Active,
            snoozed_until_sgt: None,
        },
        member("alice", MemberStatus::Active, None),
        member("bob", MemberStatus::Active, Some(date(2027, 1, 10))),
    ];
    let balances = BTreeMap::from([
        ("alice".to_owned(), 1000),
        ("bob".to_owned(), 1000),
        ("foreign-only".to_owned(), 500),
    ]);
    let sent_offsets = BTreeSet::new();

    let actions = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(date(2027, 1, 1)),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 4),
    });

    assert_eq!(
        actions,
        vec![ReminderAction {
            plan_id: "plan-1".to_owned(),
            cycle_id: "cycle-2027-01".to_owned(),
            member_user_id: "alice".to_owned(),
            offset_days: 3,
            tone: ReminderTone::Gentle,
            amount_owed_cents: 1000,
        }]
    );
}

#[test]
fn six_cycle_pay_ahead_prepay_absorbs_six_debits_then_reminds_on_seventh() {
    let mut plan = sample_plan(PlanStatus::Active, vec![1, 3, 7]);
    plan.total_cents = 700;
    let members = vec![
        member("host-1", MemberStatus::Active, None),
        member("alice", MemberStatus::Active, None),
    ];

    let mut entries = vec![LedgerEntry {
        id: "prepay-1".to_owned(),
        plan_id: plan.id.clone(),
        cycle_id: None,
        member_user_id: "alice".to_owned(),
        kind: LedgerEntryKind::CreditPrepay,
        amount_cents: 2100, // S$21.00 = 6 * 350 cents
        note: Some("6-month prepay".to_owned()),
        actor_user_id: "host-1".to_owned(),
        created_at: "2027-01-01T00:00:00Z".to_owned(),
    }];

    let sent_offsets = BTreeSet::new();
    let mut due_date = date(2027, 1, 1);

    for cycle_num in 1..=7u64 {
        let cycle_id = format!("cycle-{cycle_num}");
        let cycle_key = format!("2027-{cycle_num:02}");
        let debits = build_cycle_debits(
            &CycleDebitRequest {
                plan: &plan,
                members: &members,
                cycle_id: &cycle_id,
                cycle_key: &cycle_key,
                cycle_index: cycle_num - 1,
                created_at: "2027-01-01T00:00:00Z",
            },
            |uid| format!("debit-{cycle_num}-{uid}"),
        )
        .expect("cycle debits should build");
        assert_eq!(debits.len(), 1);
        assert_eq!(debits[0].amount_cents, 350);

        entries.extend(debits);
        let balances = compute_member_balances(&entries).expect("balances should compute");

        let today_sgt = CivilDate::new(due_date.year(), due_date.month(), due_date.day() + 3)
            .expect("valid date");
        let actions = evaluate_reminders(&ReminderEvalInput {
            plan: &plan,
            latest_cycle: CycleRef {
                id: &cycle_id,
                due_date,
            },
            members: &members,
            balances: &balances,
            debts_since: &BTreeMap::new(),
            pending_claims: &[],
            sent_offsets: &sent_offsets,
            today_sgt,
        });

        if cycle_num <= 6 {
            assert!(
                actions.is_empty(),
                "expected no reminder on cycle {cycle_num}, balance={:?}",
                balances.get("alice")
            );
        } else {
            assert_eq!(
                actions,
                vec![ReminderAction {
                    plan_id: "plan-1".to_owned(),
                    cycle_id: "cycle-7".to_owned(),
                    member_user_id: "alice".to_owned(),
                    offset_days: 3,
                    tone: ReminderTone::Gentle,
                    amount_owed_cents: 350,
                }]
            );
        }

        due_date = advance_cycle_date(plan.anchor_day, due_date, plan.cadence)
            .expect("valid next cycle date");
    }
}

#[test]
fn member_reminder_offset_defers_recent_debt_and_evaluate_prevents_regression() {
    let due = date(2027, 1, 1);
    let late_debt = Some(date(2027, 1, 6));
    // Only 2 days since late debt began -> no day-3 reminder yet; day 9 -> day-3 reminder fires.
    assert_eq!(
        member_reminder_offset(&[3, 7, 14], due, late_debt, date(2027, 1, 8)),
        None
    );
    assert_eq!(
        member_reminder_offset(&[3, 7, 14], due, late_debt, date(2027, 1, 9)),
        Some(3)
    );

    // Lowering reminder_days mid-cycle ([3, 7, 14] -> [3, 5, 14]) after day 7 was already sent
    // must NOT regress and re-fire a day-5 reminder.
    let plan = sample_plan(PlanStatus::Active, vec![3, 5, 14]);
    let members = vec![member("alice", MemberStatus::Active, None)];
    let balances = BTreeMap::from([("alice".to_owned(), 500)]);
    let sent_offsets = BTreeSet::from([("alice".to_owned(), 7)]);
    let actions = evaluate_reminders(&ReminderEvalInput {
        plan: &plan,
        latest_cycle: cycle(due),
        members: &members,
        balances: &balances,
        debts_since: &BTreeMap::new(),
        pending_claims: &[],
        sent_offsets: &sent_offsets,
        today_sgt: date(2027, 1, 10),
    });
    assert!(
        actions.is_empty(),
        "must not regress to offset 5 after 7 was sent"
    );
}
