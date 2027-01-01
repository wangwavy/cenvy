use std::collections::BTreeMap;

use ledger_core::{
    Cadence, CivilDate, ClaimStatus, CycleSplitInput, CycleSplitResult, ExtractedReceipt,
    LedgerEntry, LedgerEntryKind, LedgerError, MemberStatus, OneOffParticipant, OneOffSplitInput,
    PaymentClaim, Plan, PlanMember, PlanStatus, ReceiptLineItem, ReceiptVerification, ReminderTone,
    RoundingMode, compute_cycle_shares, compute_one_off_split, verify_receipt_totals,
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

#[test]
fn one_off_split_equal_and_exact_modes() {
    let equal = compute_one_off_split(&OneOffSplitInput {
        total_cents: 1000,
        payer_user_id: "payer",
        participants: &[
            OneOffParticipant {
                user_id: "payer",
                exact_cents: None,
            },
            OneOffParticipant {
                user_id: "bob",
                exact_cents: None,
            },
            OneOffParticipant {
                user_id: "alice",
                exact_cents: None,
            },
        ],
    })
    .unwrap();
    assert_eq!(
        equal,
        BTreeMap::from([("alice".to_string(), 334), ("bob".to_string(), 334)])
    );

    let exact = compute_one_off_split(&OneOffSplitInput {
        total_cents: 2000,
        payer_user_id: "payer",
        participants: &[
            OneOffParticipant {
                user_id: "payer",
                exact_cents: Some(500),
            },
            OneOffParticipant {
                user_id: "alice",
                exact_cents: Some(800),
            },
            OneOffParticipant {
                user_id: "bob",
                exact_cents: Some(0),
            },
            OneOffParticipant {
                user_id: "charlie",
                exact_cents: Some(300),
            },
        ],
    })
    .unwrap();
    // Payer excluded, 0-cent bob omitted, 400 leftover covered by payer
    assert_eq!(
        exact,
        BTreeMap::from([("alice".to_string(), 800), ("charlie".to_string(), 300)])
    );
}

#[test]
fn one_off_split_rejects_invalid_inputs_and_overflow() {
    // Zero total
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: 0,
            payer_user_id: "payer",
            participants: &[OneOffParticipant {
                user_id: "alice",
                exact_cents: None,
            }],
        }),
        Err(LedgerError::InvalidAmount)
    );

    // Empty participants
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: 100,
            payer_user_id: "payer",
            participants: &[],
        }),
        Err(LedgerError::InvalidParticipants)
    );

    // Duplicate participant
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: 100,
            payer_user_id: "payer",
            participants: &[
                OneOffParticipant {
                    user_id: "alice",
                    exact_cents: None,
                },
                OneOffParticipant {
                    user_id: "alice",
                    exact_cents: None,
                },
            ],
        }),
        Err(LedgerError::InvalidParticipants)
    );

    // Empty user_id or payer_user_id
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: 100,
            payer_user_id: "",
            participants: &[OneOffParticipant {
                user_id: "alice",
                exact_cents: None,
            }],
        }),
        Err(LedgerError::InvalidParticipants)
    );
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: 100,
            payer_user_id: "payer",
            participants: &[OneOffParticipant {
                user_id: "",
                exact_cents: None,
            }],
        }),
        Err(LedgerError::InvalidParticipants)
    );

    // Mixed mode
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: 100,
            payer_user_id: "payer",
            participants: &[
                OneOffParticipant {
                    user_id: "alice",
                    exact_cents: Some(50),
                },
                OneOffParticipant {
                    user_id: "bob",
                    exact_cents: None,
                },
            ],
        }),
        Err(LedgerError::InvalidParticipants)
    );

    // Exact sum exceeds total_cents
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: 100,
            payer_user_id: "payer",
            participants: &[
                OneOffParticipant {
                    user_id: "alice",
                    exact_cents: Some(60),
                },
                OneOffParticipant {
                    user_id: "bob",
                    exact_cents: Some(41),
                },
            ],
        }),
        Err(LedgerError::InvalidAmount)
    );

    // Equal split u64 overflow: per = ceil(u64::MAX / 2) = 2^63, per * 2 overflows u64
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: u64::MAX,
            payer_user_id: "payer",
            participants: &[
                OneOffParticipant {
                    user_id: "payer",
                    exact_cents: None,
                },
                OneOffParticipant {
                    user_id: "alice",
                    exact_cents: None,
                },
            ],
        }),
        Err(LedgerError::ArithmeticOverflow)
    );

    // Exact sum u64 overflow
    assert_eq!(
        compute_one_off_split(&OneOffSplitInput {
            total_cents: u64::MAX,
            payer_user_id: "payer",
            participants: &[
                OneOffParticipant {
                    user_id: "alice",
                    exact_cents: Some(u64::MAX),
                },
                OneOffParticipant {
                    user_id: "bob",
                    exact_cents: Some(1),
                },
            ],
        }),
        Err(LedgerError::ArithmeticOverflow)
    );
}

#[test]
fn verify_receipt_totals_handles_match_mismatch_and_errors() {
    let matched = verify_receipt_totals(&ExtractedReceipt {
        items: vec![
            ReceiptLineItem {
                name: "Laksa".to_string(),
                qty: 2,
                line_total_cents: 1700,
            },
            ReceiptLineItem {
                name: "Teh".to_string(),
                qty: 1,
                line_total_cents: 250,
            },
        ],
        service_charge_cents: 195,
        gst_cents: 193,
        discount_cents: 100,
        reported_total_cents: 2238,
    })
    .unwrap();
    assert_eq!(
        matched,
        ReceiptVerification::Matched {
            computed_total_cents: 2238
        }
    );

    // Positive delta (computed > reported)
    let over = verify_receipt_totals(&ExtractedReceipt {
        items: vec![ReceiptLineItem {
            name: "Pasta".to_string(),
            qty: 1,
            line_total_cents: 1500,
        }],
        service_charge_cents: 150,
        gst_cents: 149,
        discount_cents: 0,
        reported_total_cents: 1790,
    })
    .unwrap();
    assert_eq!(
        over,
        ReceiptVerification::Mismatch {
            computed_total_cents: 1799,
            reported_total_cents: 1790,
            delta_cents: 9,
        }
    );

    // Negative delta (computed < reported)
    let under = verify_receipt_totals(&ExtractedReceipt {
        items: vec![ReceiptLineItem {
            name: "Coffee".to_string(),
            qty: 1,
            line_total_cents: 500,
        }],
        service_charge_cents: 0,
        gst_cents: 45,
        discount_cents: 50,
        reported_total_cents: 520,
    })
    .unwrap();
    assert_eq!(
        under,
        ReceiptVerification::Mismatch {
            computed_total_cents: 495,
            reported_total_cents: 520,
            delta_cents: -25,
        }
    );

    // Discount exceeds gross -> InvalidAmount
    assert_eq!(
        verify_receipt_totals(&ExtractedReceipt {
            items: vec![ReceiptLineItem {
                name: "Tea".to_string(),
                qty: 1,
                line_total_cents: 300,
            }],
            service_charge_cents: 0,
            gst_cents: 0,
            discount_cents: 301,
            reported_total_cents: 0,
        }),
        Err(LedgerError::InvalidAmount)
    );

    // Gross sum overflow
    assert_eq!(
        verify_receipt_totals(&ExtractedReceipt {
            items: vec![ReceiptLineItem {
                name: "Huge".to_string(),
                qty: 1,
                line_total_cents: u64::MAX,
            }],
            service_charge_cents: 1,
            gst_cents: 0,
            discount_cents: 0,
            reported_total_cents: 0,
        }),
        Err(LedgerError::ArithmeticOverflow)
    );

    // Signed delta overflow (u64::MAX - 0 doesn't fit in i64)
    assert_eq!(
        verify_receipt_totals(&ExtractedReceipt {
            items: vec![ReceiptLineItem {
                name: "Huge".to_string(),
                qty: 1,
                line_total_cents: u64::MAX,
            }],
            service_charge_cents: 0,
            gst_cents: 0,
            discount_cents: 0,
            reported_total_cents: 0,
        }),
        Err(LedgerError::ArithmeticOverflow)
    );

    // Signed delta underflow (0 - u64::MAX doesn't fit in i64)
    assert_eq!(
        verify_receipt_totals(&ExtractedReceipt {
            items: vec![],
            service_charge_cents: 0,
            gst_cents: 0,
            discount_cents: 0,
            reported_total_cents: u64::MAX,
        }),
        Err(LedgerError::ArithmeticOverflow)
    );
}
