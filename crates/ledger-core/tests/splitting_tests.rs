use std::collections::BTreeMap;

use ledger_core::{
    Cadence, CivilDate, ClaimStatus, CycleSplitInput, CycleSplitResult, LedgerEntry,
    LedgerEntryKind, LedgerError, MemberStatus, PaymentClaim, Plan, PlanMember, PlanStatus,
    ReminderTone, RoundingMode, compute_cycle_shares,
};

#[test]
fn domain_types_construct_and_compare() {
    let plan = Plan {
        id: "plan-1".to_string(),
        chat_id: "chat-1".to_string(),
        name: "Netflix".to_string(),
        host_user_id: "host".to_string(),
        total_cents: 2590,
        cadence: Cadence::Monthly,
        anchor_day: 15,
        rounding_mode: RoundingMode::FairRotation,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 1, 0],
        next_bill_date: CivilDate::new(2027, 2, 15).unwrap(),
        cycle_count: 0,
        status: PlanStatus::Active,
    };
    assert_eq!(plan.status, PlanStatus::Active);

    let member = PlanMember {
        plan_id: plan.id.clone(),
        user_id: "alice".to_string(),
        status: MemberStatus::Paused,
        snoozed_until_sgt: Some(CivilDate::new(2027, 3, 1).unwrap()),
    };
    assert_eq!(member.status, MemberStatus::Paused);

    let entry = LedgerEntry {
        id: "entry-1".to_string(),
        plan_id: plan.id.clone(),
        cycle_id: Some("2027-02".to_string()),
        member_user_id: "alice".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 648,
        note: None,
        actor_user_id: "system".to_string(),
        created_at: "2027-02-15T00:00:00Z".to_string(),
    };
    assert_eq!(entry.kind, LedgerEntryKind::Debit);

    let claim = PaymentClaim {
        id: "claim-1".to_string(),
        plan_id: plan.id,
        member_user_id: "alice".to_string(),
        amount_cents: 648,
        proof_file_id: Some("file-1".to_string()),
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: "2027-02-15T01:00:00Z".to_string(),
        reviewed_at: None,
    };
    assert_eq!(claim.status, ClaimStatus::Pending);
    assert_ne!(ReminderTone::Gentle, ReminderTone::Final);
}

#[test]
fn cycle_shares_host_safe_ceil_with_and_without_host() {
    let result = compute_cycle_shares(&CycleSplitInput {
        total_cents: 1000,
        billable_member_ids: &["bob", "alice", "bob"],
        host_participates: true,
        rounding_mode: RoundingMode::HostSafeCeil,
        cycle_index: 0,
        split_seats: None,
    })
    .unwrap();

    assert_eq!(
        result,
        CycleSplitResult {
            shares: BTreeMap::from([("alice".to_string(), 334), ("bob".to_string(), 334)]),
            host_share_cents: 334,
            over_collection_cents: 2,
        }
    );

    let without_host = compute_cycle_shares(&CycleSplitInput {
        total_cents: 1000,
        billable_member_ids: &["charlie", "alice", "bob"],
        host_participates: false,
        rounding_mode: RoundingMode::HostSafeCeil,
        cycle_index: 5,
        split_seats: None,
    })
    .unwrap();

    assert_eq!(
        without_host,
        CycleSplitResult {
            shares: BTreeMap::from([
                ("alice".to_string(), 334),
                ("bob".to_string(), 334),
                ("charlie".to_string(), 334),
            ]),
            host_share_cents: 0,
            over_collection_cents: 2,
        }
    );

    let exact = compute_cycle_shares(&CycleSplitInput {
        total_cents: 900,
        billable_member_ids: &["alice", "bob"],
        host_participates: true,
        rounding_mode: RoundingMode::HostSafeCeil,
        cycle_index: 0,
        split_seats: None,
    })
    .unwrap();
    assert_eq!(exact.host_share_cents, 300);
    assert_eq!(exact.over_collection_cents, 0);
}

#[test]
fn cycle_shares_empty_billable_members_has_no_divide_by_zero() {
    for host_participates in [false, true] {
        for rounding_mode in [RoundingMode::HostSafeCeil, RoundingMode::FairRotation] {
            let res = compute_cycle_shares(&CycleSplitInput {
                total_cents: 1500,
                billable_member_ids: &[],
                host_participates,
                rounding_mode,
                cycle_index: 3,
                split_seats: None,
            })
            .unwrap();
            assert_eq!(
                res,
                CycleSplitResult {
                    shares: BTreeMap::new(),
                    host_share_cents: 1500,
                    over_collection_cents: 0,
                }
            );
        }
    }
}

#[test]
fn cycle_shares_fair_rotation_rotates_remainder_slots() {
    // Slots: [Host, "alice", "bob"], total = 100 => base 33, rem 1
    let c0 = compute_cycle_shares(&CycleSplitInput {
        total_cents: 100,
        billable_member_ids: &["bob", "alice"],
        host_participates: true,
        rounding_mode: RoundingMode::FairRotation,
        cycle_index: 0,
        split_seats: None,
    })
    .unwrap();
    assert_eq!(c0.host_share_cents, 34);
    assert_eq!(c0.shares["alice"], 33);
    assert_eq!(c0.shares["bob"], 33);
    assert_eq!(c0.over_collection_cents, 0);

    let c1 = compute_cycle_shares(&CycleSplitInput {
        total_cents: 100,
        billable_member_ids: &["bob", "alice"],
        host_participates: true,
        rounding_mode: RoundingMode::FairRotation,
        cycle_index: 1,
        split_seats: None,
    })
    .unwrap();
    assert_eq!(c1.host_share_cents, 33);
    assert_eq!(c1.shares["alice"], 34);
    assert_eq!(c1.shares["bob"], 33);

    let c2 = compute_cycle_shares(&CycleSplitInput {
        total_cents: 100,
        billable_member_ids: &["bob", "alice"],
        host_participates: true,
        rounding_mode: RoundingMode::FairRotation,
        cycle_index: 2,
        split_seats: None,
    })
    .unwrap();
    assert_eq!(c2.host_share_cents, 33);
    assert_eq!(c2.shares["alice"], 33);
    assert_eq!(c2.shares["bob"], 34);

    // Wraps back to cycle 0
    let c3 = compute_cycle_shares(&CycleSplitInput {
        total_cents: 100,
        billable_member_ids: &["bob", "alice"],
        host_participates: true,
        rounding_mode: RoundingMode::FairRotation,
        cycle_index: 3,
        split_seats: None,
    })
    .unwrap();
    assert_eq!(c3, c0);

    // Remainder = 2 across 3 slots without host: ["alice", "bob", "charlie"]
    let rem2_c1 = compute_cycle_shares(&CycleSplitInput {
        total_cents: 101,
        billable_member_ids: &["charlie", "alice", "bob"],
        host_participates: false,
        rounding_mode: RoundingMode::FairRotation,
        cycle_index: 1,
        split_seats: None,
    })
    .unwrap();
    assert_eq!(rem2_c1.host_share_cents, 0);
    assert_eq!(rem2_c1.shares["alice"], 33);
    assert_eq!(rem2_c1.shares["bob"], 34);
    assert_eq!(rem2_c1.shares["charlie"], 34);
    assert_eq!(rem2_c1.over_collection_cents, 0);

    // Huge cycle_index should not overflow
    let large_cycle = compute_cycle_shares(&CycleSplitInput {
        total_cents: 100,
        billable_member_ids: &["alice", "bob"],
        host_participates: true,
        rounding_mode: RoundingMode::FairRotation,
        cycle_index: u64::MAX,
        split_seats: None,
    })
    .unwrap();
    let sum: u64 = large_cycle.shares.values().sum::<u64>() + large_cycle.host_share_cents;
    assert_eq!(sum, 100);
}

#[test]
fn cycle_shares_rejects_invalid_inputs_and_overflow() {
    assert_eq!(
        compute_cycle_shares(&CycleSplitInput {
            total_cents: 0,
            billable_member_ids: &["alice"],
            host_participates: true,
            rounding_mode: RoundingMode::FairRotation,
            cycle_index: 0,
            split_seats: None,
        }),
        Err(LedgerError::InvalidAmount)
    );

    assert_eq!(
        compute_cycle_shares(&CycleSplitInput {
            total_cents: 500,
            billable_member_ids: &["alice", ""],
            host_participates: true,
            rounding_mode: RoundingMode::HostSafeCeil,
            cycle_index: 0,
            split_seats: None,
        }),
        Err(LedgerError::InvalidParticipants)
    );

    assert_eq!(
        compute_cycle_shares(&CycleSplitInput {
            total_cents: 500,
            billable_member_ids: &["   "],
            host_participates: false,
            rounding_mode: RoundingMode::FairRotation,
            cycle_index: 0,
            split_seats: None,
        }),
        Err(LedgerError::InvalidParticipants)
    );

    // u64::MAX with 2 slots in HostSafeCeil: per_slot = 2^63, per_slot * 2 overflows u64
    assert_eq!(
        compute_cycle_shares(&CycleSplitInput {
            total_cents: u64::MAX,
            billable_member_ids: &["alice"],
            host_participates: true,
            rounding_mode: RoundingMode::HostSafeCeil,
            cycle_index: 0,
            split_seats: None,
        }),
        Err(LedgerError::ArithmeticOverflow)
    );
}

#[test]
fn compute_cycle_shares_respects_fixed_split_seats_when_partially_filled_and_expands_on_overflow() {
    // Partially filled: 1 billable member + host = 2 active_slots < split_seats (3) -> slot_count = 3.
    let partial = compute_cycle_shares(&CycleSplitInput {
        total_cents: 1500,
        billable_member_ids: &["alice"],
        host_participates: true,
        rounding_mode: RoundingMode::HostSafeCeil,
        cycle_index: 0,
        split_seats: Some(3),
    })
    .unwrap();
    assert_eq!(
        partial,
        CycleSplitResult {
            shares: BTreeMap::from([("alice".to_string(), 500)]),
            host_share_cents: 500,
            over_collection_cents: 0,
        }
    );

    // Partially filled with non-divisible total (1000 / 3 = 334 each; 2 active slots = 668 < 1000):
    // over_collection_cents must be 0, not 2, matching actual active collection.
    let partial_odd = compute_cycle_shares(&CycleSplitInput {
        total_cents: 1000,
        billable_member_ids: &["alice"],
        host_participates: true,
        rounding_mode: RoundingMode::HostSafeCeil,
        cycle_index: 0,
        split_seats: Some(3),
    })
    .unwrap();
    assert_eq!(
        partial_odd,
        CycleSplitResult {
            shares: BTreeMap::from([("alice".to_string(), 334)]),
            host_share_cents: 334,
            over_collection_cents: 0,
        }
    );

    // Overflow: 3 billable members + host = 4 active_slots > split_seats (3) -> slot_count = 4.
    let overflow = compute_cycle_shares(&CycleSplitInput {
        total_cents: 1500,
        billable_member_ids: &["alice", "bob", "charlie"],
        host_participates: true,
        rounding_mode: RoundingMode::HostSafeCeil,
        cycle_index: 0,
        split_seats: Some(3),
    })
    .unwrap();
    assert_eq!(
        overflow,
        CycleSplitResult {
            shares: BTreeMap::from([
                ("alice".to_string(), 375),
                ("bob".to_string(), 375),
                ("charlie".to_string(), 375),
            ]),
            host_share_cents: 375,
            over_collection_cents: 0,
        }
    );

    // FairRotation partially filled across 3 slots without panicking.
    let fair_c0 = compute_cycle_shares(&CycleSplitInput {
        total_cents: 1000,
        billable_member_ids: &["alice"],
        host_participates: true,
        rounding_mode: RoundingMode::FairRotation,
        cycle_index: 0,
        split_seats: Some(3),
    })
    .unwrap();
    assert_eq!(
        fair_c0,
        CycleSplitResult {
            shares: BTreeMap::from([("alice".to_string(), 333)]),
            host_share_cents: 334,
            over_collection_cents: 0,
        }
    );

    let fair_c1 = compute_cycle_shares(&CycleSplitInput {
        total_cents: 1000,
        billable_member_ids: &["alice"],
        host_participates: true,
        rounding_mode: RoundingMode::FairRotation,
        cycle_index: 1,
        split_seats: Some(3),
    })
    .unwrap();
    assert_eq!(
        fair_c1,
        CycleSplitResult {
            shares: BTreeMap::from([("alice".to_string(), 334)]),
            host_share_cents: 333,
            over_collection_cents: 0,
        }
    );

    // split_seats = Some(0) is invalid.
    assert_eq!(
        compute_cycle_shares(&CycleSplitInput {
            total_cents: 1500,
            billable_member_ids: &["alice"],
            host_participates: true,
            rounding_mode: RoundingMode::HostSafeCeil,
            cycle_index: 0,
            split_seats: Some(0),
        }),
        Err(LedgerError::InvalidParticipants)
    );
}
