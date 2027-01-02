//! Safeguards that could be taken out of the code without any other test noticing.

mod common;

use common::*;
use ledger_core::{LedgerEntry, LedgerEntryKind, MemberStatus};
use serde_json::json;

#[tokio::test]
async fn resuming_on_the_bill_day_keeps_todays_bill() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tap("2027-01-04T02:00:00Z", HOST, "ed:pln-1:pause").await;
    w.tap("2027-01-05T00:30:00Z", HOST, "ed:pln-1:resume").await;
    assert_eq!(w.next_bill().await, "2027-01-05");
}

#[tokio::test]
async fn an_old_qr_for_more_than_the_debt_claims_only_the_debt() {
    let w = billed_world().await;
    let now = "2027-01-06T02:00:00Z";
    w.owe(ALICE, -300, now).await;
    let tap = json!({
        "update_id": 1,
        "callback_query": {
            "id": "q",
            "from": { "id": ALICE, "first_name": "Alice" },
            "message": {
                "message_id": 7,
                "chat": { "id": ALICE, "type": "private" },
                "caption": "Music (2027-01) — S$5.00\nx",
            },
            "data": "paid:pln-1",
        }
    });
    w.update(now, tap).await.expect("tap");
    let pending = w.repo.list_pending_claims(PLAN).await.expect("claims");
    assert_eq!(pending[0].amount_cents, 200);
}

#[tokio::test]
async fn clearing_old_messages_keeps_the_ones_still_waiting() {
    let w = World::new(PlanSpec::default()).await;
    w.repo
        .enqueue_outbox("o", "k", "5", "sendMessage", "{}", "2026-01-01T00:00:00Z")
        .await
        .expect("queue");
    w.repo
        .purge_expired("2027-01-10T00:00:00Z", "2026-10-10T00:00:00Z")
        .await
        .expect("purge");
    assert_eq!(w.count("SELECT COUNT(*) FROM outbox_messages").await, 1);
}

#[tokio::test]
async fn everyone_in_a_big_plan_is_reminded() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    let joined = "2027-01-01T00:00:00Z";
    for uid in 100..130 {
        let uid = uid.to_string();
        w.repo
            .upsert_user(&uid, "N", None, Some(true), None, joined)
            .await
            .expect("user");
        w.repo
            .upsert_plan_member(PLAN, &uid, MemberStatus::Active, joined)
            .await
            .expect("member");
    }
    w.tick("2027-01-05T02:00:00Z").await;
    for minute in 0..5 {
        w.tick(&format!("2027-01-05T02:{minute:02}:30Z")).await;
    }
    w.api.take();
    // Who is in the group is asked for 25 people at a time, and the rest follow.
    for quarter in 0..4 {
        w.tick(&format!("2027-01-08T02:{:02}:30Z", quarter * 15))
            .await;
    }
    for uid in 100..130 {
        assert_eq!(w.api.sent_to(uid).len(), 1, "reminders to {uid}");
    }
}

#[tokio::test]
async fn a_reminder_cut_off_while_it_was_sent_is_not_repeated() {
    let w = billed_world().await;
    *w.api.hang_on.lock().expect("lock") = Some(BOB);
    let died = std::time::Duration::from_millis(200);
    let _ = tokio::time::timeout(died, w.tick("2027-01-08T02:00:00Z")).await;
    *w.api.hang_on.lock().expect("lock") = None;
    w.api.take();
    w.tick("2027-01-08T05:00:00Z").await;
    assert!(w.api.sent_to(BOB).is_empty());
}

#[tokio::test]
async fn nobody_is_charged_ahead_for_a_month_that_was_billed() {
    let w = billed_world().await;
    let now = "2027-01-06T00:00:00Z";
    w.repo
        .upsert_user("50", "Dan", None, None, None, now)
        .await
        .expect("user");
    let entry = LedgerEntry {
        id: "z".to_owned(),
        plan_id: PLAN.to_owned(),
        cycle_id: None,
        member_user_id: "50".to_owned(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 5,
        note: Some("2027-01".to_owned()),
        actor_user_id: HOST.to_string(),
        created_at: now.to_owned(),
    };
    let charged = w
        .repo
        .charge_ahead_of_cycle(&entry, &["2027-01".to_owned()])
        .await
        .expect("charge");
    assert!(!charged);
}

#[tokio::test]
async fn remind_reaches_a_big_group_and_its_answer_counts_everyone() {
    let w = World::new(PlanSpec::default()).await;
    let now = "2027-01-06T02:00:00Z";
    for uid in 100..125 {
        let id = uid.to_string();
        w.repo
            .upsert_user(&id, "N", None, Some(true), None, now)
            .await
            .expect("user");
        w.repo
            .upsert_plan_member(PLAN, &id, MemberStatus::Active, now)
            .await
            .expect("member");
        w.owe(uid, 500, now).await;
    }
    w.tap(now, HOST, "rmd:pln-1").await;
    for uid in 100..125 {
        assert_eq!(w.api.sent_to(uid).len(), 1, "reminders to {uid}");
    }
    let toast = w.api.last_toast();
    assert!(toast.contains("25 people"), "{toast}");
}
