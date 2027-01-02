//! Which bills go out after the host changes, skips or forgets something.

mod common;

use common::*;

const NOW: &str = "2027-02-10T04:00:00Z";

async fn plan_due(next_bill_date: &'static str, anchor_day: u8) -> World {
    World::new(PlanSpec {
        anchor_day,
        next_bill_date,
        ..PlanSpec::default()
    })
    .await
}

#[tokio::test]
async fn a_skipped_bill_stays_skipped_when_the_day_changes_after_it() {
    let w = plan_due("2027-02-20", 20).await;
    w.tap(NOW, HOST, "ed:pln-1:skipok").await;
    assert_eq!(w.next_bill().await, "2027-03-20");
    // Its day has passed, so the date alone no longer shows that February was skipped.
    w.change_bill_day("2027-02-22T04:00:00Z", 25).await;
    assert_eq!(w.next_bill().await, "2027-03-25");

    let w = plan_due("2027-02-20", 20).await;
    w.tap(NOW, HOST, "ed:pln-1:skipok").await;
    for day in [5, 15] {
        w.change_bill_day(NOW, day).await;
    }
    assert_eq!(w.next_bill().await, "2027-03-15");
}

#[tokio::test]
async fn a_day_that_has_passed_can_be_corrected() {
    let w = plan_due("2027-02-20", 20).await;
    w.change_bill_day(NOW, 5).await;
    assert_eq!(w.next_bill().await, "2027-03-05");
    w.change_bill_day(NOW, 15).await;
    assert_eq!(w.next_bill().await, "2027-02-15");
}

#[tokio::test]
async fn changing_how_often_keeps_the_next_bill_date() {
    for (from, to) in [
        (Cadence::Monthly, "cad_yearly"),
        (Cadence::Yearly, "cad_monthly"),
    ] {
        let w = World::new(PlanSpec {
            cadence: from,
            next_bill_date: "2027-01-05",
            ..PlanSpec::default()
        })
        .await;
        w.tick("2027-01-05T02:00:00Z").await;
        let next = w.next_bill().await;
        w.tap(NOW_JAN, HOST, &format!("ed:pln-1:{to}")).await;
        assert_eq!(w.next_bill().await, next, "{to}");
        let toast = w.api.last_toast();
        assert!(
            toast.contains("still") && toast.contains("S$10.00"),
            "{toast}"
        );
        // Skipped bills stay skipped too, also on a plan that was never billed.
        w.tap(NOW_JAN, HOST, "ed:pln-1:skipok").await;
        let skipped_to = w.next_bill().await;
        w.tap(NOW_JAN, HOST, "ed:pln-1:cad_quarterly").await;
        assert_eq!(w.next_bill().await, skipped_to);
    }
}

const NOW_JAN: &str = "2027-01-10T04:00:00Z";

#[tokio::test]
async fn a_year_paid_ahead_can_be_billed_sooner() {
    let w = World::new(PlanSpec {
        cadence: Cadence::Yearly,
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tick("2027-01-05T02:00:00Z").await;
    w.tap(NOW_JAN, HOST, "ed:pln-1:cad_monthly").await;
    w.tap(NOW_JAN, HOST, &w.button("Back")).await;
    w.tap(NOW_JAN, HOST, &w.button("Bill Sooner")).await;
    assert_eq!(w.next_bill().await, "2027-02-05");
    assert!(!w.labels().iter().any(|l| l.contains("Undo Skip")));
}

#[tokio::test]
async fn bills_missed_while_the_bot_was_off_are_not_dropped_by_an_edit() {
    // Off since December, and the host changes something before the first tick.
    let edits: [&[&str]; 4] = [
        &["ed:pln-1:cad_yearly"],
        &["ed:pln-1:day", "28"],
        &["ed:pln-1:price", "30.00"],
        &["ed:pln-1:pause"],
    ];
    for edit in edits {
        let w = plan_due("2026-12-05", 5).await;
        w.tap(NOW, HOST, edit[0]).await;
        if let Some(answer) = edit.get(1) {
            w.say(NOW, HOST, answer).await;
        }
        assert_eq!(
            w.balance(ALICE).await,
            1_500,
            "December to February: {edit:?}"
        );
    }
}

#[tokio::test]
async fn a_share_of_nothing_is_never_charged() {
    let w = World::new(PlanSpec::default()).await;
    w.sql(
        "UPDATE plans SET total_cents = 1, rounding_mode = 'fair_rotation'",
        &[],
    )
    .await;
    for uid in [ALICE, BOB] {
        w.tap(NOW_JAN, HOST, &format!("mem:pln-1:cx0:{uid}")).await;
        w.tap(NOW_JAN, HOST, &format!("mem:pln-1:b2027-02:{uid}"))
            .await;
    }
    w.tick("2027-02-05T02:00:00Z").await;
    assert_eq!(w.count("SELECT COUNT(*) FROM billing_cycles").await, 1);
}

#[tokio::test]
async fn an_impatient_second_tap_does_not_charge_twice() {
    let w = billed_world().await;
    w.tap(NOW_JAN, HOST, "mem:pln-1:cs:20").await;
    let extra = w.button("Extra");
    w.tap(NOW_JAN, HOST, &extra).await;
    // Telegram hung for half a minute, and the button kept spinning.
    w.tap("2027-01-10T04:00:40Z", HOST, &extra).await;
    assert_eq!(w.balance(ALICE).await, 1_000);
    w.charge_extra("2027-01-10T04:01:00Z", ALICE).await;
    assert_eq!(w.balance(ALICE).await, 1_500, "a third share on purpose");
}

#[tokio::test]
async fn stale_undo_skip_never_acts_as_bill_sooner_and_unskip_clears_flag() {
    // 1. Undoing a skip back to earliest clears `skipped_until`.
    let w = World::new(PlanSpec {
        cadence: Cadence::Monthly,
        next_bill_date: "2027-02-05",
        ..PlanSpec::default()
    })
    .await;
    w.tap(NOW_JAN, HOST, "ed:pln-1:skipok_2027-02-05").await;
    assert_eq!(w.next_bill().await, "2027-03-05");
    let undo_btn = w.button("Undo Skip");
    assert!(undo_btn.contains("unskip_"), "{undo_btn}");
    w.tap(NOW_JAN, HOST, &undo_btn).await;
    assert_eq!(w.next_bill().await, "2027-02-05");
    let rec = w.repo.get_plan("pln-1").await.expect("get").expect("plan");
    assert_eq!(rec.skipped_until, None);

    // 2. An old `unskip_<date>` button cannot trigger Bill Sooner when nothing is skipped.
    let w2 = World::new(PlanSpec {
        cadence: Cadence::Yearly,
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w2.tick("2027-01-05T02:00:00Z").await;
    w2.tap(NOW_JAN, HOST, "ed:pln-1:cad_monthly").await;
    let before = w2.next_bill().await;
    w2.tap(NOW_JAN, HOST, &format!("ed:pln-1:unskip_{before}"))
        .await;
    assert_eq!(w2.next_bill().await, before);
}
