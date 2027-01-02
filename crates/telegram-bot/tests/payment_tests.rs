//! What I Paid stands for, and who hears what came of it.

mod common;

use common::*;

const DAY: &str = "2027-01-20T02:00:00Z";

/// A private plan whose January bill has gone out.
async fn january() -> World {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        chat_id: HOST,
        ..PlanSpec::default()
    })
    .await;
    w.tick("2027-01-05T02:00:00Z").await;
    w
}

async fn waiting(w: &World) -> Vec<u64> {
    let claims = w.repo.list_pending_claims(PLAN).await.expect("claims");
    claims.iter().map(|claim| claim.amount_cents).collect()
}

fn refuse(w: &World, chat_id: i64, err: TelegramApiError) {
    w.api
        .fail_when(move |m, p| (m == "sendMessage" && is_chat(p, chat_id)).then(|| err.clone()));
}

#[tokio::test]
async fn i_paid_under_an_old_bill_is_for_that_bill() {
    let w = january().await;
    let paid = w.button("I Paid");
    w.tick("2027-02-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 1_000);
    for _ in 0..2 {
        w.tap("2027-02-06T02:00:00Z", ALICE, &paid).await;
        assert_eq!(waiting(&w).await, [500]);
    }
    // February's own button adds to it, and covers both.
    w.tap("2027-02-06T02:01:00Z", ALICE, "pu:pln-1:500:1000")
        .await;
    assert_eq!(waiting(&w).await, [1_000]);
}

#[tokio::test]
async fn i_paid_under_the_rest_counts_what_was_confirmed_in_between() {
    let w = january().await;
    w.tap(DAY, ALICE, &w.button("I Paid")).await;
    w.owe(ALICE, 300, DAY).await;
    // The QR asks for the S$3.00 that is not waiting for the host yet.
    w.tap(DAY, ALICE, "qr:pln-1").await;
    let rest = w.button("I Paid S$3.00");
    let claims = w.repo.list_pending_claims(PLAN).await.expect("claims");
    w.tap(DAY, HOST, &format!("ok2:{}", claims[0].id)).await;
    w.owe(ALICE, 700, DAY).await;
    w.tap(DAY, ALICE, &rest).await;
    assert_eq!(waiting(&w).await, [300], "S$7.00 was added after that QR");
}

#[tokio::test]
async fn the_host_hears_when_a_member_could_not_be_told() {
    let busy = TelegramApiError {
        retry_after_sec: Some(5),
        ..api_error(429, "Too Many Requests")
    };
    for answer in ["ok2", "no"] {
        let w = january().await;
        w.tap(DAY, ALICE, &w.button("I Paid")).await;
        let claims = w.repo.list_pending_claims(PLAN).await.expect("claims");
        refuse(&w, ALICE, busy.clone());
        w.tap(DAY, HOST, &format!("{answer}:{}", claims[0].id))
            .await;
        assert!(w.screen().contains("couldn't tell them"), "{}", w.screen());
    }
}

#[tokio::test]
async fn the_host_gets_one_card_per_payment() {
    let w = january().await;
    let paid = w.button("I Paid");
    refuse(&w, HOST, api_error(0, "error sending request"));
    w.tap(DAY, ALICE, &paid).await;
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tap("2027-01-20T02:00:20Z", ALICE, &paid).await;
    w.tick("2027-01-20T02:01:00Z").await;
    let cards = texts(&w.api.sent_to(HOST));
    assert_eq!(cards.len(), 1, "{cards:?}");
}

#[tokio::test]
async fn reminders_that_were_never_tried_survive_a_stop() {
    let w = january().await;
    w.api.take();
    *w.api.hang_on.lock().expect("lock") = Some(ALICE);
    let moment = std::time::Duration::from_millis(50);
    let stopped = tokio::time::timeout(moment, w.tick("2027-01-19T02:00:00Z")).await;
    assert!(stopped.is_err());
    *w.api.hang_on.lock().expect("lock") = None;
    for time in ["02:10", "02:30", "05:00"] {
        w.tick(&format!("2027-01-19T{time}:00Z")).await;
    }
    assert_eq!(w.api.sent_to(BOB).len(), 1, "nobody tried his");
    assert!(w.api.sent_to(ALICE).is_empty(), "hers may have arrived");
}

#[tokio::test]
async fn remind_takes_the_place_of_reminders_that_still_wait() {
    let w = january().await;
    w.api
        .fail_when(|m, _| (m == "sendMessage").then(|| api_error(0, "error sending request")));
    w.tick("2027-01-08T01:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tap("2027-01-08T01:15:00Z", HOST, "rmd:pln-1").await;
    w.tick("2027-01-08T01:16:00Z").await;
    let got = texts(&w.api.sent_to(ALICE));
    assert_eq!(got.len(), 1, "{got:?}");
}

#[tokio::test]
async fn a_busy_telegram_is_not_blamed_on_the_member() {
    let w = january().await;
    refuse(&w, BOB, api_error(429, "Too Many Requests"));
    w.tap(DAY, HOST, "rmd:pln-1").await;
    let toast = w.api.last_toast();
    assert!(
        toast.contains("Bob") && !toast.contains("hasn't started"),
        "{toast}"
    );
}

#[tokio::test]
async fn removed_member_early_paid_is_explained_and_stranger_is_hidden() {
    let w = World::new(PlanSpec::default()).await;
    // Stranger not in plan gets opaque "Plan not found." on both owed and early Paid callbacks.
    w.tap(DAY, 999, "paid:pln-1").await;
    assert_eq!(w.api.last_toast(), "Plan not found.");
    w.tap(DAY, 999, "pe:pln-1:500").await;
    assert_eq!(w.api.last_toast(), "Plan not found.");

    // Former member who left/was removed with 0 balance gets clear guidance on early Paid QR.
    w.tap(DAY, HOST, &format!("mem:pln-1:rmok:{ALICE}")).await;
    w.tap(DAY, ALICE, "pe:pln-1:500").await;
    assert!(
        w.api.last_toast().contains("no longer in this plan"),
        "{}",
        w.api.last_toast()
    );
}
