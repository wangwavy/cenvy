//! Regression tests for billing-date, double-send, and delivery edge cases.

mod common;

use common::*;

// ---------------------------------------------------------------------------
// Billing dates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rewind_never_lands_on_a_month_that_was_already_billed() {
    let w = World::new(PlanSpec {
        anchor_day: 25,
        next_bill_date: "2027-01-25",
        ..PlanSpec::default()
    })
    .await;
    let now = "2027-01-10T04:00:00Z";
    w.change_bill_day(now, 10).await;
    w.tick(now).await;
    assert_eq!(w.next_bill().await, "2027-02-10");

    w.tap(now, HOST, "ed:pln-1:rewind").await;
    assert_eq!(
        w.next_bill().await,
        "2027-02-10",
        "January is already billed, so the schedule must not go back to it"
    );
}

#[tokio::test]
async fn rewind_still_undoes_a_skip() {
    let w = World::new(PlanSpec::default()).await;
    for _ in 0..2 {
        w.tap("2027-01-10T04:00:00Z", HOST, "ed:pln-1:skipok").await;
    }
    assert_eq!(w.next_bill().await, "2027-04-05");
    w.tap("2027-01-10T04:00:00Z", HOST, "ed:pln-1:rewind").await;
    assert_eq!(w.next_bill().await, "2027-03-05");
    w.tap("2027-01-10T04:00:00Z", HOST, "ed:pln-1:rewind").await;
    assert_eq!(w.next_bill().await, "2027-02-05");
}

#[tokio::test]
async fn a_change_of_how_often_keeps_a_skipped_bill_skipped() {
    let now = "2027-01-10T04:00:00Z";
    let w = World::new(PlanSpec::default()).await;
    w.set_next_bill("2027-04-05").await;
    w.tap(now, HOST, "ed:pln-1:cad_quarterly").await;
    assert_eq!(w.next_bill().await, "2027-04-05");

    let w = World::new(PlanSpec::default()).await;
    w.tap(now, HOST, "ed:pln-1:cad_quarterly").await;
    assert_eq!(w.next_bill().await, "2027-02-05");
}

#[tokio::test]
async fn scheduler_moves_past_a_month_billed_earlier_instead_of_stalling() {
    let w = World::new(PlanSpec {
        anchor_day: 25,
        next_bill_date: "2027-01-25",
        ..PlanSpec::default()
    })
    .await;
    w.set_next_bill("2027-01-10").await;
    w.tick("2027-01-10T04:00:00Z").await;
    // A database written by an older build can already hold the bad date.
    w.set_next_bill("2027-01-25").await;

    w.tick("2027-01-25T02:00:00Z").await;
    assert_eq!(w.next_bill().await, "2027-02-25");
    w.tick("2027-02-25T02:00:00Z").await;
    assert_eq!(w.count("SELECT COUNT(*) FROM billing_cycles").await, 2);
    assert_eq!(w.balance(ALICE).await, 1_000);
}

#[tokio::test]
async fn changing_bill_day_or_cadence_keeps_a_paid_yearly_period() {
    let w = World::new(PlanSpec {
        cadence: Cadence::Yearly,
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tick("2027-01-05T02:00:00Z").await;
    assert_eq!(w.next_bill().await, "2028-01-05");
    let now = "2027-01-10T04:00:00Z";

    w.tap(now, HOST, "ed:pln-1:cad_yearly").await;
    assert_eq!(w.next_bill().await, "2028-01-05", "same cadence re-picked");

    w.tap(now, HOST, "ed:pln-1:day").await;
    w.say(now, HOST, "6").await;
    assert_eq!(w.next_bill().await, "2028-01-06", "bill day changed");

    w.tap(now, HOST, "ed:pln-1:cad_quarterly").await;
    assert_eq!(w.next_bill().await, "2028-01-06", "the year is paid for");
    assert!(w.api.last_toast().contains("6 Jan"), "it says so");
}

#[tokio::test]
async fn changing_bill_day_later_in_a_billed_month_waits_for_the_next_month() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tick("2027-01-05T02:00:00Z").await;
    let now = "2027-01-10T04:00:00Z";
    w.tap(now, HOST, "ed:pln-1:day").await;
    w.say(now, HOST, "25").await;
    assert_eq!(w.next_bill().await, "2027-02-25");
}

#[tokio::test]
async fn changing_bill_day_keeps_a_skipped_bill_skipped() {
    let w = World::new(PlanSpec::default()).await;
    w.set_next_bill("2027-03-05").await;
    let now = "2027-01-10T04:00:00Z";
    w.tap(now, HOST, "ed:pln-1:day").await;
    w.say(now, HOST, "31").await;
    assert_eq!(w.next_bill().await, "2027-03-31");
}

#[tokio::test]
async fn a_late_catch_up_bill_does_not_send_a_final_reminder_with_it() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    // The bot was offline from 4 Jan to 25 Jan.
    w.tick("2027-01-25T02:00:00Z").await;
    let reminders: Vec<Value> = w
        .api
        .take()
        .into_iter()
        .map(|(_, p)| p)
        .filter(|p| p["text"].as_str().is_some_and(|t| t.contains("reminder")))
        .collect();
    assert!(reminders.is_empty(), "{reminders:?}");

    // Three days after the members actually saw the bill, the first reminder goes out.
    w.tick("2027-01-28T02:00:00Z").await;
    let gentle = w
        .api
        .take()
        .into_iter()
        .filter(|(_, p)| {
            p["text"]
                .as_str()
                .is_some_and(|t| t.contains("friendly reminder"))
        })
        .count();
    assert!(gentle > 0);
}

// ---------------------------------------------------------------------------
// Reminders
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tapping_remind_twice_reminds_once() {
    let w = billed_world().await;
    w.tap("2027-01-06T04:00:00Z", HOST, "rmd:pln-1").await;
    w.tap("2027-01-06T04:00:03Z", HOST, "rmd:pln-1").await;

    assert_eq!(w.api.sent_to(GROUP).len(), 1);
    assert_eq!(w.api.sent_to(ALICE).len(), 1);
    assert_eq!(w.api.sent_to(BOB).len(), 1);
    assert!(
        w.api.last_toast().contains("Already reminded"),
        "{}",
        w.api.last_toast()
    );

    w.api.take();
    w.tap("2027-01-06T04:11:00Z", HOST, "rmd:pln-1").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1, "works again after a while");
}

#[tokio::test]
async fn a_manual_reminder_replaces_the_scheduled_one_for_that_day() {
    let w = billed_world().await;
    // 8 Jan is the first reminder day. The host taps Remind before the 9 AM run.
    w.tap("2027-01-08T00:00:00Z", HOST, "rmd:pln-1").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1);
    w.api.take();

    w.tick("2027-01-08T02:00:00Z").await;
    assert!(w.api.sent_to(ALICE).is_empty(), "already reminded today");
    assert!(w.api.sent_to(GROUP).is_empty());

    w.tick("2027-01-12T02:00:00Z").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1, "the next one still goes out");
}

#[tokio::test]
async fn remind_right_after_the_scheduled_reminder_is_refused() {
    let w = billed_world().await;
    w.tick("2027-01-08T02:00:00Z").await;
    w.api.take();
    w.tap("2027-01-08T02:01:00Z", HOST, "rmd:pln-1").await;
    assert!(w.api.sent_to(ALICE).is_empty());
    assert!(w.api.last_toast().contains("Already reminded"));
}

#[tokio::test]
async fn a_reminder_that_reached_nobody_can_be_tried_again_at_once() {
    let w = billed_world().await;
    w.api
        .fail_when(|m, _| (m == "sendMessage").then(|| api_error(500, "Internal Server Error")));
    w.tap("2027-01-06T04:00:00Z", HOST, "rmd:pln-1").await;
    assert!(w.activity().await.iter().all(|(e, _)| e != "reminder_sent"));

    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tap("2027-01-06T04:00:10Z", HOST, "rmd:pln-1").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1);
}

#[tokio::test]
async fn a_failed_group_post_does_not_stop_the_private_reminders() {
    let w = billed_world().await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, GROUP))
            .then(|| api_error(400, "Bad Request: not enough rights to send text messages"))
    });
    w.tap("2027-01-06T04:00:00Z", HOST, "rmd:pln-1").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1);
    assert_eq!(w.api.sent_to(BOB).len(), 1);
    let (_, detail) = w.activity().await.remove(0);
    assert_eq!(detail, "DM only: 2");
}

#[tokio::test]
async fn remind_covers_everyone_the_scheduled_reminder_would() {
    let w = billed_world().await;
    for (uid, status) in [(ALICE, MemberStatus::Paused), (BOB, MemberStatus::Removed)] {
        w.repo
            .upsert_plan_member(PLAN, &uid.to_string(), status, "2027-01-05T03:00:00Z")
            .await
            .expect("status");
    }
    w.tap("2027-01-06T04:00:00Z", HOST, "rmd:pln-1").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1, "paused but still owes");
    assert_eq!(w.api.sent_to(BOB).len(), 1, "removed but still owes");
}

#[tokio::test]
async fn group_membership_is_read_the_way_telegram_reports_it() {
    for (answer, in_group) in [
        (Ok(json!({ "status": "member" })), true),
        (
            Ok(json!({ "status": "restricted", "is_member": true })),
            true,
        ),
        (
            Ok(json!({ "status": "restricted", "is_member": false })),
            false,
        ),
        (Ok(json!({ "status": "left" })), false),
        (
            Err(api_error(400, "Bad Request: PARTICIPANT_ID_INVALID")),
            false,
        ),
        (Err(api_error(400, "Bad Request: user not found")), false),
        (
            Err(api_error(400, "Bad Request: member list is inaccessible")),
            true,
        ),
        (Err(api_error(500, "Internal Server Error")), true),
    ] {
        let w = billed_world().await;
        w.set_member_in_group(BOB, answer.clone()).await;
        w.tap("2027-01-06T04:00:00Z", HOST, "rmd:pln-1").await;
        let named = texts(&w.api.sent_to(GROUP)).concat().contains("Bob");
        assert_eq!(named, in_group, "{answer:?}");
    }
}

#[tokio::test]
async fn scheduled_reminders_do_not_name_someone_who_left_the_group() {
    let w = billed_world().await;
    w.set_member_in_group(BOB, Ok(json!({ "status": "left" })))
        .await;
    w.tick("2027-01-08T02:00:00Z").await;
    let group = texts(&w.api.sent_to(GROUP)).concat();
    assert!(group.contains("Alice") && !group.contains("Bob"), "{group}");
    assert_eq!(w.api.sent_to(BOB).len(), 1, "still reminded in private");
}

#[tokio::test]
async fn a_member_nobody_could_reach_is_reminded_once_they_start_the_bot() {
    let w = billed_world().await;
    w.set_member_in_group(BOB, Ok(json!({ "status": "left" })))
        .await;
    w.repo
        .set_user_dm_enabled("30", false, "2027-01-05T03:00:00Z")
        .await
        .expect("dm off");
    w.tick("2027-01-08T02:00:00Z").await;
    assert!(w.api.sent_to(BOB).is_empty());

    w.repo
        .set_user_dm_enabled("30", true, "2027-01-08T03:00:00Z")
        .await
        .expect("dm on");
    w.tick("2027-01-08T04:00:00Z").await;
    assert_eq!(w.api.sent_to(BOB).len(), 1);
    assert_eq!(w.api.sent_to(ALICE).len(), 1, "not reminded again");
}

#[tokio::test]
async fn group_reminders_notify_the_people_they_name() {
    let w = billed_world().await;
    w.tap("2027-01-06T04:00:00Z", HOST, "rmd:pln-1").await;
    let group = texts(&w.api.sent_to(GROUP)).concat();
    // Only a user-ID mention notifies; a t.me profile link does not.
    assert!(
        group.contains(r#"<a href="tg://user?id=20">Alice</a>"#),
        "{group}"
    );
}

#[tokio::test]
async fn messages_name_the_bot_that_is_actually_running() {
    let w = billed_world().await;
    for uid in [ALICE, BOB] {
        w.set_member_in_group(uid, Ok(json!({ "status": "left" })))
            .await;
        w.repo
            .set_user_dm_enabled(&uid.to_string(), false, "2027-01-05T03:00:00Z")
            .await
            .expect("dm off");
    }
    w.tap("2027-01-06T04:00:00Z", HOST, "rmd:pln-1").await;
    let toast = w.api.last_toast();
    assert!(
        toast.contains("@TestBot") && !toast.contains("@CenvyBot"),
        "{toast}"
    );
}

#[tokio::test]
async fn a_reminder_that_never_arrives_shows_up_in_the_activity_log() {
    let w = billed_world().await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, BOB))
            .then(|| api_error(403, "Forbidden: bot was blocked by the user"))
    });
    w.tick("2027-01-08T02:00:00Z").await;
    let failed: Vec<_> = w
        .repo
        .list_recent_activity(PLAN, 50)
        .await
        .expect("activity")
        .into_iter()
        .filter(|row| row.event_type == "reminder_failed")
        .map(|row| row.target_user_id)
        .collect();
    assert_eq!(failed, [Some("30".to_owned())]);

    w.api.fail_when(|_, _| None);
    w.tap("2027-01-08T03:00:00Z", HOST, "hist:pln-1").await;
    let shown = w.api.take().into_iter().any(|(_, p)| {
        p["text"]
            .as_str()
            .is_some_and(|t| t.contains("Could not deliver a reminder to Bob"))
    });
    assert!(shown);
}

// ---------------------------------------------------------------------------
// Delivery queue
// ---------------------------------------------------------------------------

async fn tick_and_die_while_sending_to(w: &World, chat_id: i64, now_iso: &str) {
    *w.api.hang_on.lock().expect("lock") = Some(chat_id);
    let limit = std::time::Duration::from_millis(200);
    assert!(tokio::time::timeout(limit, w.tick(now_iso)).await.is_err());
    *w.api.hang_on.lock().expect("lock") = None;
}

#[tokio::test]
async fn bills_sent_before_a_crash_are_not_sent_again() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    let joined = "2027-01-02T00:00:00Z";
    w.repo
        .upsert_user("40", "Cara", None, Some(true), None, joined)
        .await
        .expect("user");
    w.repo
        .upsert_plan_member(PLAN, "40", MemberStatus::Active, joined)
        .await
        .expect("member");
    // The group card, Alice's and Bob's go out, then the process dies during the fourth message.
    tick_and_die_while_sending_to(&w, 40, "2027-01-05T02:00:00Z").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1);

    w.api.take();
    w.tick("2027-01-05T02:30:00Z").await;
    assert!(w.api.sent_to(GROUP).is_empty(), "group card sent twice");
    assert!(w.api.sent_to(ALICE).is_empty(), "private card sent twice");
    assert!(w.api.sent_to(BOB).is_empty(), "private card sent twice");
    assert_eq!(w.api.sent_to(40).len(), 1, "the unsent one still goes out");
}

#[tokio::test]
async fn reminders_sent_before_a_crash_are_never_sent_again() {
    let w = billed_world().await;
    tick_and_die_while_sending_to(&w, BOB, "2027-01-08T02:00:00Z").await;
    assert_eq!(w.api.sent_to(GROUP).len(), 1);
    assert_eq!(w.api.sent_to(ALICE).len(), 1);

    w.api.take();
    w.tick("2027-01-08T05:00:00Z").await;
    assert!(w.api.sent_to(GROUP).is_empty());
    assert!(w.api.sent_to(ALICE).is_empty());
}

#[tokio::test]
async fn a_reminder_that_telegram_refused_for_now_is_retried() {
    let w = billed_world().await;
    w.api
        .fail_when(|m, _| (m == "sendMessage").then(|| api_error(503, "Service Unavailable")));
    w.tick("2027-01-08T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tick("2027-01-08T05:00:00Z").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1);
}

#[tokio::test]
async fn a_charge_is_never_saved_without_its_bills() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    // The process dies on the very first send, right after the charge was saved.
    tick_and_die_while_sending_to(&w, GROUP, "2027-01-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 500);
    w.tick("2027-01-05T02:30:00Z").await;
    assert_eq!(w.api.sent_to(GROUP).len(), 1);
    assert_eq!(w.api.sent_to(ALICE).len(), 1);
    assert_eq!(w.balance(ALICE).await, 500);
}

#[tokio::test]
async fn a_reminder_whose_answer_got_lost_is_not_sent_again() {
    let w = billed_world().await;
    w.api
        .fail_when(|m, _| (m == "sendMessage").then(|| api_error(408, "operation timed out")));
    w.tick("2027-01-08T02:00:00Z").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1);

    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tick("2027-01-08T05:00:00Z").await;
    assert!(w.api.sent_to(ALICE).is_empty());
    assert!(w.api.sent_to(GROUP).is_empty());
}

#[tokio::test]
async fn a_bill_whose_answer_got_lost_is_still_retried() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.api
        .fail_when(|m, _| (m == "sendMessage").then(|| api_error(408, "operation timed out")));
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tick("2027-01-05T05:00:00Z").await;
    assert_eq!(
        w.api.sent_to(ALICE).len(),
        1,
        "a missing bill is worse than two"
    );
}

#[tokio::test]
async fn delivered_messages_do_not_stay_in_the_database() {
    let w = billed_world().await;
    assert_eq!(
        w.count("SELECT COUNT(*) FROM outbox_messages WHERE status = 'sent'")
            .await,
        3
    );
    assert_eq!(
        w.count("SELECT COUNT(*) FROM outbox_messages WHERE payload_json != ''")
            .await,
        0
    );
}

#[tokio::test]
async fn one_broken_plan_does_not_stop_billing_for_the_others() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    // `pln-0` sorts first and its ledger can no longer be summed.
    w.sql(
        "INSERT INTO plans SELECT 'pln-0', chat_id, name, host_user_id, paynow_proxy_type,
            paynow_proxy_enc, paynow_proxy_mask, total_cents, cadence, anchor_day, rounding_mode,
            host_participates, reminder_days_json, next_bill_date, cycle_count, status,
            created_at, updated_at, chat_title, split_seats, topic_id, skipped_until FROM plans WHERE id = ?",
        &[PLAN],
    )
    .await;
    w.repo
        .upsert_plan_member("pln-0", "20", MemberStatus::Active, "2027-01-01T00:00:00Z")
        .await
        .expect("member");
    for id in ["big-1", "big-2"] {
        w.repo
            .append_ledger_entry(&LedgerEntry {
                id: id.to_owned(),
                plan_id: "pln-0".to_owned(),
                cycle_id: None,
                member_user_id: "20".to_owned(),
                kind: LedgerEntryKind::Adjustment,
                amount_cents: i64::MAX,
                note: None,
                actor_user_id: "10".to_owned(),
                created_at: "2027-01-01T00:00:00Z".to_owned(),
            })
            .await
            .expect("entry");
    }

    let now = "2027-01-05T02:00:00Z";
    let result = run_scheduled_tick(&w.ctx(now), ScheduledTickOptions::default()).await;
    assert!(result.is_err(), "the problem is still reported");
    assert_eq!(w.balance(ALICE).await, 500);
    assert!(
        !w.api.sent_to(ALICE).is_empty(),
        "the bill is delivered too"
    );
}

// ---------------------------------------------------------------------------
// Billing cards
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_automatic_billing_card_updates_after_a_payment() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.take();
    w.tap("2027-01-05T03:00:00Z", HOST, "mem:pln-1:mp:20").await;
    let edited = w
        .api
        .take()
        .into_iter()
        .any(|(m, p)| m == "editMessageText" && is_chat(&p, GROUP));
    assert!(edited, "the group card still shows Alice as owing");
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_automatic_billing_card_uses_nicknames() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.repo
        .set_member_nickname(PLAN, "20", Some("Ally"), "2027-01-02T00:00:00Z")
        .await
        .expect("nickname");
    w.tick("2027-01-05T02:00:00Z").await;
    let card = texts(&w.api.sent_to(GROUP)).concat();
    assert!(card.contains("Ally") && !card.contains("Alice"), "{card}");
}

#[tokio::test]
async fn a_name_with_no_letters_also_shows_the_username() {
    let w = billed_world().await;
    w.sql(
        "UPDATE users SET display_name = ? WHERE telegram_user_id = '20'",
        &["1\u{20e3}"],
    )
    .await;
    w.tap("2027-01-06T04:00:00Z", HOST, "rmd:pln-1").await;
    let group = texts(&w.api.sent_to(GROUP)).concat();
    assert!(group.contains("1\u{20e3} (@alice_sg)"), "{group}");
}

// ---------------------------------------------------------------------------
// Double taps and old buttons
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_recorded_charge_is_not_reported_as_an_error() {
    let w = World::new(PlanSpec::default()).await;
    w.api
        .fail_when(|m, _| (m != "answerCallbackQuery").then(|| api_error(500, "Internal Error")));
    w.tap("2027-01-10T04:00:00Z", HOST, "mem:pln-1:cx0:20")
        .await;
    assert_eq!(w.balance(ALICE).await, 500);
    assert!(
        w.api.last_toast().contains("Charged"),
        "{}",
        w.api.last_toast()
    );
}

#[tokio::test]
async fn mark_paid_settles_only_the_amount_the_host_was_looking_at() {
    let w = World::new(PlanSpec::default()).await;
    w.owe(ALICE, 500, "2027-01-10T04:00:00Z").await;
    w.tap("2027-01-10T04:00:00Z", HOST, "mem:pln-1:v:20").await;
    let seen = "👤 Alice — Music\nStatus: Active\nBalance: Owes S$5.00\nReach: Group + DM";

    // Another S$5 is added while the old screen is still open.
    w.owe(ALICE, 500, "2027-01-11T04:00:00Z").await;
    w.tap_on("2027-01-11T05:00:00Z", HOST, HOST, seen, "mem:pln-1:mp:20")
        .await
        .expect("tap");
    assert_eq!(w.balance(ALICE).await, 1_000);
    assert!(
        w.api.last_toast().contains("S$10.00"),
        "{}",
        w.api.last_toast()
    );

    let now = seen.replace("S$5.00", "S$10.00");
    w.tap_on("2027-01-11T05:00:05Z", HOST, HOST, &now, "mem:pln-1:mp:20")
        .await
        .expect("tap");
    assert_eq!(w.balance(ALICE).await, 0);
}

#[tokio::test]
async fn confirming_a_skip_twice_skips_one_bill() {
    let w = World::new(PlanSpec::default()).await;
    let now = "2027-01-10T04:00:00Z";
    w.tap(now, HOST, "ed:pln-1:skip").await;
    let yes = w.button("Yes, Skip");
    w.tap(now, HOST, &yes).await;
    assert_eq!(w.next_bill().await, "2027-03-05");
    w.tap(now, HOST, &yes).await;
    assert_eq!(w.next_bill().await, "2027-03-05");

    // The same prompt is still on screen after the plan has moved on.
    w.tick("2027-03-05T02:00:00Z").await;
    w.tap("2027-03-06T02:00:00Z", HOST, &yes).await;
    assert_eq!(w.next_bill().await, "2027-04-05");
}

#[tokio::test]
async fn rewinding_twice_by_accident_goes_back_once() {
    let w = World::new(PlanSpec::default()).await;
    let now = "2027-01-10T04:00:00Z";
    for _ in 0..3 {
        w.tap(now, HOST, "ed:pln-1:skipok").await;
    }
    assert_eq!(w.next_bill().await, "2027-05-05");
    w.tap(now, HOST, "ed:pln-1:menu").await;
    let rewind = w.button("Undo Skip");
    w.tap(now, HOST, &rewind).await;
    w.tap(now, HOST, &rewind).await;
    assert_eq!(w.next_bill().await, "2027-04-05");
}

#[tokio::test]
async fn confirm_all_covers_only_the_payments_the_host_was_shown() {
    let w = billed_world().await;
    claim(&w, ALICE, "2027-01-06T04:00:00Z").await;
    w.tap("2027-01-06T04:01:00Z", HOST, "bulk:pln-1").await;
    let prompt = "⚠️ Verify in your bank app\nConfirm ALL 1 pending payment (S$5.00) for Music?";

    claim(&w, BOB, "2027-01-06T04:02:00Z").await;
    w.tap_on("2027-01-06T04:03:00Z", HOST, HOST, prompt, "blk2:pln-1")
        .await
        .expect("tap");
    assert_eq!(w.balance(ALICE).await, 500, "asked again instead");
    assert_eq!(w.balance(BOB).await, 500);

    let yes = w.button("Yes, Confirm All");
    w.tap("2027-01-06T04:04:00Z", HOST, &yes).await;
    assert_eq!(w.balance(ALICE).await + w.balance(BOB).await, 0);
}

#[tokio::test]
async fn i_paid_under_an_old_qr_claims_what_that_qr_was_for() {
    let w = billed_world().await;
    // Alice saved the January QR for S$5, and February is billed before she taps I Paid.
    w.owe(ALICE, 500, "2027-02-05T02:00:00Z").await;
    w.update(
        "2027-02-06T04:00:00Z",
        json!({
            "update_id": 900,
            "callback_query": {
                "id": "cq-900",
                "from": { "id": ALICE, "first_name": "Alice" },
                "message": {
                    "message_id": 77,
                    "chat": { "id": ALICE, "type": "private" },
                    "caption": "Music (2027-01) — S$5.00\nPayNow: +65 •••• 4567 • Ref: MUSIC",
                },
                "data": "paid:pln-1",
            }
        }),
    )
    .await
    .expect("tap");
    assert_eq!(
        w.count("SELECT amount_cents FROM payment_claims WHERE status = 'pending'")
            .await,
        500
    );
}

#[tokio::test]
async fn old_buttons_cannot_bring_a_removed_member_back() {
    for action in ["p", "r", "rm", "rmok"] {
        let w = World::new(PlanSpec::default()).await;
        let now = "2027-01-10T04:00:00Z";
        w.tap(now, HOST, "mem:pln-1:rmok:20").await;
        w.tap(now, HOST, &format!("mem:pln-1:{action}:20")).await;
        assert_eq!(
            member_status(&w, ALICE).await,
            MemberStatus::Removed,
            "{action}"
        );
        let logged = w.activity().await.len();
        assert_eq!(logged, 1, "only the removal is logged");
    }
}

#[tokio::test]
async fn joining_again_changes_nothing() {
    let w = World::new(PlanSpec::default()).await;
    let now = "2027-01-10T04:00:00Z";
    for _ in 0..2 {
        w.tap_on(now, ALICE, GROUP, "", "join:pln-1")
            .await
            .expect("tap");
        w.say(now, ALICE, "/start join_pln-1").await;
    }
    assert!(w.activity().await.is_empty());

    // The host paused Bob. Tapping Join does not undo that.
    w.tap(now, HOST, "mem:pln-1:p:30").await;
    w.tap_on(now, BOB, GROUP, "", "join:pln-1")
        .await
        .expect("tap");
    w.say(now, BOB, "/start join_pln-1").await;
    assert_eq!(member_status(&w, BOB).await, MemberStatus::Paused);
}

#[tokio::test]
async fn an_old_resume_button_cannot_skip_a_bill_that_is_due() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    // The bot was offline on the 5th, and the plan was never paused.
    w.tap("2027-01-07T00:00:00Z", HOST, "ed:pln-1:resume").await;
    assert_eq!(w.balance(ALICE).await, 500, "billed late, not skipped");
    assert_eq!(w.next_bill().await, "2027-02-05");
}

#[tokio::test]
async fn a_paused_member_who_gets_reminders_can_snooze_them() {
    let w = billed_world().await;
    w.tap("2027-01-06T04:00:00Z", HOST, "mem:pln-1:p:20").await;
    w.tap("2027-01-06T04:01:00Z", ALICE, "snz:pln-1").await;
    w.api.take();
    w.tap("2027-01-06T04:02:00Z", HOST, "rmd:pln-1").await;
    assert!(w.api.sent_to(ALICE).is_empty());
    assert_eq!(w.api.sent_to(BOB).len(), 1);
}

#[tokio::test]
async fn an_expired_tap_still_finishes_what_it_started() {
    let w = billed_world().await;
    claim(&w, ALICE, "2027-01-06T04:00:00Z").await;
    let confirm = w.button("✅ Confirm").replace("ok:", "ok2:");
    w.api.take();
    w.api.fail_when(|m, _| {
        (m == "answerCallbackQuery").then(|| api_error(400, "Bad Request: query is too old"))
    });
    w.tap("2027-01-06T04:01:00Z", HOST, &confirm).await;
    assert_eq!(w.balance(ALICE).await, 0);
    assert!(!w.api.sent_to(ALICE).is_empty(), "Alice is told");
}

#[tokio::test]
async fn a_payment_claim_survives_a_lost_answer_from_telegram() {
    let w = billed_world().await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, HOST)).then(|| api_error(408, "operation timed out"))
    });
    // The host may well have received the card, so its buttons have to keep working.
    w.sql("UPDATE plans SET chat_id = '10' WHERE id = ?", &[PLAN])
        .await;
    w.tap("2027-01-06T04:00:00Z", ALICE, "paid:pln-1").await;
    assert_eq!(
        w.count("SELECT COUNT(*) FROM payment_claims WHERE status = 'pending'")
            .await,
        1
    );
}

#[tokio::test]
async fn a_screenshot_nobody_received_is_not_called_sent() {
    let w = billed_world().await;
    claim(&w, ALICE, "2027-01-06T04:00:00Z").await;
    let attach = w.button("Screenshot");
    w.tap("2027-01-06T04:01:00Z", ALICE, &attach).await;
    w.api
        .fail_when(|m, _| (m == "sendPhoto").then(|| api_error(500, "Internal Server Error")));
    w.api.take();
    w.update(
        "2027-01-06T04:02:00Z",
        json!({
            "update_id": 901,
            "message": {
                "message_id": 901,
                "from": { "id": ALICE, "first_name": "Alice" },
                "chat": { "id": ALICE, "type": "private" },
                "photo": [{ "file_id": "f", "file_unique_id": "u", "width": 1, "height": 1 }],
            }
        }),
    )
    .await
    .expect("photo");
    let reply = texts(&w.api.sent_to(ALICE)).concat();
    assert!(reply.contains("couldn't reach the host"), "{reply}");
}

#[tokio::test]
async fn every_member_has_a_button_in_a_big_plan() {
    let w = World::new(PlanSpec::default()).await;
    let now = "2027-01-02T00:00:00Z";
    for uid in 100..130 {
        let uid = uid.to_string();
        w.repo
            .upsert_user(&uid, &format!("Friend {uid}"), None, None, None, now)
            .await
            .expect("user");
        w.repo
            .upsert_plan_member(PLAN, &uid, MemberStatus::Active, now)
            .await
            .expect("member");
    }
    w.tap(now, HOST, "mem:pln-1:list:0").await;
    assert_eq!(w.button("Friend 129"), "mem:pln-1:v:129");
}

// ---------------------------------------------------------------------------
// Group upgraded to a supergroup
// ---------------------------------------------------------------------------

const SUPERGROUP: i64 = -1_009_999;

async fn assert_moved_to_supergroup(w: &World) {
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("some");
    assert_eq!(plan.plan.chat_id, SUPERGROUP.to_string());
    let proxy = w.repo.get_decrypted_plan_proxy(PLAN).await.expect("proxy");
    assert!(proxy.is_some(), "PayNow details still readable");
}

#[tokio::test]
async fn plans_follow_a_group_that_becomes_a_supergroup() {
    let w = billed_world().await;
    w.update(
        "2027-01-06T04:00:00Z",
        json!({
            "update_id": 950,
            "message": {
                "message_id": 950,
                "chat": { "id": GROUP, "type": "group", "title": "Friends" },
                "migrate_to_chat_id": SUPERGROUP,
            }
        }),
    )
    .await
    .expect("migration");
    assert_moved_to_supergroup(&w).await;

    // Everything keeps working in the new chat.
    w.tap_on("2027-01-06T05:00:00Z", HOST, SUPERGROUP, "", "rmd:pln-1")
        .await
        .expect("remind");
    assert_eq!(w.api.sent_to(SUPERGROUP).len(), 1);
    w.tick("2027-02-05T02:00:00Z").await;
    assert_eq!(w.api.sent_to(SUPERGROUP).len(), 2);
}

#[tokio::test]
async fn a_missed_supergroup_notice_is_picked_up_from_the_failed_send() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, GROUP)).then(|| TelegramApiError {
            migrate_to_chat_id: Some(SUPERGROUP),
            ..api_error(
                400,
                "Bad Request: group chat was upgraded to a supergroup chat",
            )
        })
    });
    w.tick("2027-01-05T02:00:00Z").await;
    assert_moved_to_supergroup(&w).await;
    w.tick("2027-01-05T02:15:00Z").await;
    assert_eq!(w.api.sent_to(SUPERGROUP).len(), 1, "the bill arrives there");
}

// ---------------------------------------------------------------------------
// Big groups, changed usernames, and credits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn messages_stay_within_telegram_limits_in_a_big_group() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    let now = "2027-01-01T00:00:00Z";
    for uid in 1_000..1_150 {
        let uid = uid.to_string();
        let name = format!("{uid} {}", "Long Name ".repeat(6));
        w.repo
            .upsert_user(&uid, &name, None, Some(false), None, now)
            .await
            .expect("user");
        w.repo
            .upsert_plan_member(PLAN, &uid, MemberStatus::Active, now)
            .await
            .expect("member");
    }

    w.tick("2027-01-05T02:00:00Z").await;
    for uid in 1_000..1_030 {
        w.tap_on("2027-01-05T03:00:00Z", uid, GROUP, "", "paid:pln-1")
            .await
            .expect("claim");
    }
    w.api.take();
    w.tick("2027-01-08T02:00:00Z").await;
    for data in [
        "nav:status",
        "mem:pln-1:list:0",
        "pnd:pln-1",
        "ed:pln-1:menu",
    ] {
        w.tap("2027-01-08T05:00:00Z", HOST, data).await;
    }
    w.tap_on("2027-01-08T06:00:00Z", HOST, GROUP, "", "rmd:pln-1")
        .await
        .expect("remind");

    assert!(!w.api.sent_to(GROUP).is_empty(), "the group is reminded");
    for (method, payload) in w.api.take() {
        assert!(
            telegram_limit_error(&payload).is_none(),
            "{method} is too long: {payload}"
        );
    }
}

#[tokio::test]
async fn a_username_belongs_to_whoever_used_it_last() {
    let w = World::new(PlanSpec::default()).await;
    // Bob takes the username Alice gave up. Later something else touches Alice's row.
    w.repo
        .upsert_user(
            &BOB.to_string(),
            "Bob",
            Some("Alice_SG"),
            None,
            None,
            "2027-01-02T00:00:00Z",
        )
        .await
        .expect("user");
    w.repo
        .set_user_dm_enabled(&ALICE.to_string(), false, "2027-01-03T00:00:00Z")
        .await
        .expect("dm flag");
    let found = w
        .repo
        .get_user_by_username("alice_sg")
        .await
        .expect("lookup")
        .expect("someone");
    assert_eq!(found.telegram_user_id, BOB.to_string());
}

#[tokio::test]
async fn credit_goes_to_the_hosts_own_plan_when_names_clash() {
    let w = World::new(PlanSpec::default()).await;
    w.repo
        .create_plan(&CreatePlanInput {
            id: "pln-0".to_owned(),
            chat_id: GROUP.to_string(),
            chat_title: None,
            name: "music".to_owned(),
            host_user_id: BOB.to_string(),
            proxy: PayNowProxy::parse("91234567").expect("proxy"),
            total_cents: 1_000,
            cadence: Cadence::Monthly,
            anchor_day: 5,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: false,
            split_seats: None,
            reminder_days: vec![3],
            next_bill_date: date("2027-02-05"),
            now_iso: "2026-12-01T00:00:00Z".to_owned(),
        })
        .await
        .expect("plan");
    say_as_reply(&w, "2027-01-06T04:00:00Z", HOST, ALICE, "/credit 5 Music").await;
    assert_eq!(w.balance(ALICE).await, -500);
}

// ---------------------------------------------------------------------------
// Members charged by hand before the bill
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_share_charged_by_hand_is_not_billed_again() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tap("2027-01-02T04:00:00Z", HOST, "mem:pln-1:cs:20").await;
    assert_eq!(w.balance(ALICE).await, 0, "the host is asked first");
    let bill = w.button("Jan 2027 bill");
    w.tap("2027-01-02T04:00:10Z", HOST, &bill).await;
    w.tap("2027-01-02T04:05:00Z", HOST, &bill).await;
    assert_eq!(w.balance(ALICE).await, 500, "charged once");

    w.api.take();
    w.tick("2027-01-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 500, "January is not charged twice");
    assert_eq!(w.balance(BOB).await, 500);
    assert!(
        w.api.sent_to(ALICE).is_empty(),
        "and she gets no second bill"
    );
    assert_eq!(w.api.sent_to(BOB).len(), 1);

    // It is part of January's bill now, so February is charged as usual.
    w.tick("2027-02-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 1_000);
}

#[tokio::test]
async fn the_bill_leaves_out_everyone_charged_by_hand() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    for uid in [ALICE, BOB] {
        let data = format!("mem:pln-1:b2027-01:{uid}");
        w.tap("2027-01-02T04:00:00Z", HOST, &data).await;
        let data = format!("mem:pln-1:mp:{uid}");
        w.tap("2027-01-02T04:00:10Z", HOST, &data).await;
    }
    w.api.take();
    w.tick("2027-01-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 0);
    assert!(w.api.sent_to(GROUP).is_empty(), "nobody is sent a bill");
    assert_eq!(w.next_bill().await, "2027-02-05");

    w.tick("2027-01-06T02:00:00Z").await;
    assert_eq!(w.balance(BOB).await, 0);
    w.tick("2027-02-05T02:00:00Z").await;
    assert_eq!(w.balance(BOB).await, 500);
}

#[tokio::test]
async fn an_extra_charge_comes_on_top_of_the_bill() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tap("2027-01-02T04:00:00Z", HOST, "mem:pln-1:cs:20").await;
    let extra = w.button("Extra S$5.00");
    w.tap("2027-01-02T04:00:10Z", HOST, &extra).await;
    w.tick("2027-01-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 1_000);
}

#[tokio::test]
async fn a_button_for_a_month_that_was_billed_since_charges_nothing() {
    let w = billed_world().await;
    let before = w.balance(ALICE).await;
    w.tap("2027-01-10T04:00:00Z", HOST, "mem:pln-1:b2027-01:20")
        .await;
    w.tap("2027-02-01T04:00:00Z", HOST, "mem:pln-1:b2027-01:20")
        .await;
    assert_eq!(w.balance(ALICE).await, before);
    assert!(w.api.last_toast().contains("Nothing was added"));
}

// ---------------------------------------------------------------------------
// Sending a bill sooner by moving the bill day to today
// ---------------------------------------------------------------------------

/// A plan billed on the 3rd, looked at on 2 January before the January bill.
async fn world_before_the_third() -> World {
    World::new(PlanSpec {
        anchor_day: 3,
        next_bill_date: "2027-01-03",
        ..PlanSpec::default()
    })
    .await
}

#[tokio::test]
async fn moving_the_bill_day_to_today_bills_the_month_once() {
    let w = world_before_the_third().await;
    // Alice was already charged by hand for January.
    w.tap("2027-01-02T03:00:00Z", HOST, "mem:pln-1:b2027-01:20")
        .await;

    // Noon in Singapore, so the sending hour has passed. The next check sends it.
    w.change_bill_day("2027-01-02T04:00:00Z", 2).await;
    assert_eq!(w.next_bill().await, "2027-01-02");
    assert!(
        texts(&w.api.sent_to(HOST))
            .join("\n")
            .contains("It goes out today.")
    );
    w.tick("2027-01-02T04:15:00Z").await;
    assert_eq!(w.balance(ALICE).await, 500, "her charge by hand counts");
    assert_eq!(w.balance(BOB).await, 500);

    w.change_bill_day("2027-01-02T04:20:00Z", 3).await;
    assert_eq!(w.next_bill().await, "2027-02-03");
    for now in ["2027-01-02T04:30:00Z", "2027-01-03T02:00:00Z"] {
        w.tick(now).await;
    }
    assert_eq!(w.balance(BOB).await, 500, "January is not billed again");

    w.tick("2027-02-03T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 1_000, "February is not skipped");
    assert_eq!(w.balance(BOB).await, 1_000);
    assert_eq!(w.count("SELECT COUNT(*) FROM billing_cycles").await, 2);
}

#[tokio::test]
async fn a_bill_moved_to_today_waits_for_the_sending_hour() {
    let w = world_before_the_third().await;
    // 4 AM in Singapore.
    w.change_bill_day("2027-01-01T20:00:00Z", 2).await;
    assert_eq!(w.next_bill().await, "2027-01-02");
    w.tick("2027-01-01T20:15:00Z").await;
    assert_eq!(w.balance(BOB).await, 0);
    w.tick("2027-01-02T01:00:00Z").await;
    assert_eq!(w.balance(BOB).await, 500);
}

#[tokio::test]
async fn moving_the_bill_day_back_before_it_goes_out_bills_on_the_old_day() {
    let w = world_before_the_third().await;
    w.change_bill_day("2027-01-02T04:00:00Z", 2).await;
    w.change_bill_day("2027-01-02T04:01:00Z", 3).await;
    w.tick("2027-01-02T04:15:00Z").await;
    assert_eq!(w.balance(BOB).await, 0);
    w.tick("2027-01-03T02:00:00Z").await;
    w.tick("2027-01-03T02:15:00Z").await;
    assert_eq!(w.balance(BOB).await, 500);
}

#[tokio::test]
async fn a_bill_day_that_has_passed_warns_that_the_month_is_lost() {
    let w = world_before_the_third().await;
    w.change_bill_day("2027-01-02T04:00:00Z", 1).await;
    assert_eq!(w.next_bill().await, "2027-02-01");
    let reply = texts(&w.api.sent_to(HOST)).join("\n");
    assert!(reply.contains("no bill for <b>Jan 2027</b>"), "{reply}");

    // Following the advice brings January back.
    w.change_bill_day("2027-01-02T04:01:00Z", 3).await;
    assert_eq!(w.next_bill().await, "2027-01-03");

    // Once January is billed, moving the day earlier loses nothing, so there is no warning.
    w.tick("2027-01-03T02:00:00Z").await;
    w.api.take();
    w.change_bill_day("2027-01-04T04:00:00Z", 1).await;
    assert_eq!(w.next_bill().await, "2027-02-01");
    let reply = texts(&w.api.sent_to(HOST)).join("\n");
    assert!(!reply.contains("no bill for"), "{reply}");
}

// ---------------------------------------------------------------------------
// Finding the way around
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_host_screen_leads_back_to_the_plan() {
    let w = billed_world().await;
    let now = "2027-01-06T04:00:00Z";
    w.tap(now, HOST, "nav:status").await;
    assert_eq!(
        w.labels(),
        ["👥 Members", "🔔 Remind", "💳 PayNow QR", "⚙️ Manage"]
    );
    let home = w.labels();

    for (path, screens_deep) in [
        (&["ed:pln-1:menu"][..], 1),
        (&["mem:pln-1:list:0"], 1),
        (&["pnd:pln-1"], 1),
        (&["ed:pln-1:sec_split"], 2),
        (&["ed:pln-1:sec_sched"], 2),
        (&["ed:pln-1:sec_plan"], 2),
        (&["ed:pln-1:more"], 2),
        (&["ed:pln-1:cad"], 3),
        (&["ed:pln-1:seats"], 3),
        (&["ed:pln-1:skip"], 2),
        (&["ed:pln-1:arch"], 3),
        (&["hist:pln-1"], 1),
        (&["mem:pln-1:v:20"], 2),
        (&["mem:pln-1:bal:20"], 3),
        (&["mem:pln-1:cfg:20"], 3),
        (&["mem:pln-1:cs:20"], 4),
        (&["mem:pln-1:rm:20"], 4),
    ] {
        for data in path {
            w.tap(now, HOST, data).await;
        }
        for _ in 0..screens_deep {
            let back = w.button("⬅️ Back");
            w.tap(now, HOST, &back).await;
        }
        assert_eq!(w.labels(), home, "back from {path:?}");
    }
    assert!(
        w.api.last_toast().is_empty(),
        "moving around shows no pop-up"
    );
}

#[tokio::test]
async fn payments_to_confirm_come_first() {
    let w = billed_world().await;
    w.tap("2027-01-06T04:00:00Z", ALICE, "paid:pln-1").await;
    w.tap("2027-01-06T04:01:00Z", HOST, "nav:status").await;
    assert_eq!(w.labels()[0], "⏳ Confirm Payments (1)");
    w.tap("2027-01-06T04:02:00Z", ALICE, "nav:status").await;
    assert_eq!(w.labels()[..2], ["📸 Screenshot", "↩️ Undo I Paid"]);
}

#[tokio::test]
async fn leaving_and_removing_ask_first() {
    let w = billed_world().await;
    let now = "2027-01-06T04:00:00Z";
    let active = "SELECT COUNT(*) FROM plan_members WHERE status = 'active'";
    let before = w.count(active).await;

    w.tap(now, ALICE, "lv:pln-1").await;
    w.tap(now, HOST, "mem:pln-1:rm:30").await;
    assert_eq!(
        w.count(active).await,
        before,
        "nothing happens on the first tap"
    );

    w.tap(now, HOST, "mem:pln-1:rm:30").await;
    let remove = w.button("Yes, Remove");
    w.tap(now, HOST, &remove).await;
    assert_eq!(w.count(active).await, before - 1);
    w.tap(now, ALICE, "lv:pln-1").await;
    let leave = w.button("Yes, Leave");
    w.tap(now, ALICE, &leave).await;
    assert_eq!(w.count(active).await, before - 2);
}

#[tokio::test]
async fn the_edit_screen_shows_each_value_and_stays_open() {
    let w = billed_world().await;
    let now = "2027-01-06T04:00:00Z";
    w.tap(now, HOST, "ed:pln-1:sec_split").await;
    let labels = w.labels();
    for wanted in ["💰 S$10.00", "👥 Split: Whoever Joins"] {
        assert!(labels.iter().any(|l| l == wanted), "{wanted} in {labels:?}");
    }
    let share = w.button("I Pay a Share: No");
    w.tap(now, HOST, &share).await;
    assert!(w.labels().iter().any(|l| l == "👤 I Pay a Share: Yes"));

    w.tap(now, HOST, "ed:pln-1:sec_sched").await;
    let sched_labels = w.labels();
    for wanted in ["📅 Day 5", "🔁 Monthly"] {
        assert!(
            sched_labels.iter().any(|l| l == wanted),
            "{wanted} in {sched_labels:?}"
        );
    }
}

#[tokio::test]
async fn charging_always_says_what_the_charge_is_for() {
    let w = billed_world().await;
    let now = "2027-01-06T04:00:00Z";
    w.tap(now, HOST, "mem:pln-1:cs:20").await;
    assert_eq!(
        w.balance(ALICE).await,
        500,
        "January is billed already, so one tap must not add another share"
    );
    assert_eq!(
        w.labels(),
        ["➕ Extra S$5.00", "✏️ Other Amount", "⬅️ Back"]
    );
    let extra = w.button("Extra");
    w.tap(now, HOST, &extra).await;
    assert_eq!(w.balance(ALICE).await, 1_000);
}

#[tokio::test]
async fn the_host_sees_how_much_is_still_to_collect() {
    let w = billed_world().await;
    let now = "2027-01-06T04:00:00Z";
    for (wanted, pay) in [
        ("Still to collect: <b>S$10.00</b>", Some(ALICE)),
        ("Still to collect: <b>S$5.00</b>", Some(BOB)),
        ("Everyone has paid ✅", None),
    ] {
        w.api.take();
        w.tap(now, HOST, "nav:status").await;
        let screen = texts(
            &w.api
                .take()
                .into_iter()
                .filter(|(m, _)| m == "editMessageText")
                .map(|(_, p)| p)
                .collect::<Vec<_>>(),
        )
        .join("\n");
        assert!(screen.contains(wanted), "{screen}");
        if let Some(uid) = pay {
            w.tap(now, HOST, &format!("mem:pln-1:mp:{uid}")).await;
        }
    }
}

/// Opens every screen with the longest names and largest amounts. `Api::record` checks each button.
#[tokio::test]
async fn no_button_is_ever_cut_off() {
    let names = [
        "Netflix Premium Family Streaming Bundle Shared With The Whole Gang Of Old Friends",
        "Supercalifragilisticexpialidociousnesssupercalifragilistic",
        "🎵🎶🎧🎤🎷🎸🎹🎺🎻🥁🎵🎶🎧🎤🎷🎸🎹🎺",
        "家庭影音共享計劃家庭影音共享計劃家庭影音共享計劃",
        "1️⃣",
    ];
    for name in names {
        let w = World::new(PlanSpec {
            next_bill_date: "2027-01-31",
            anchor_day: 31,
            ..PlanSpec::default()
        })
        .await;
        for sql in [
            "UPDATE plans SET name = ?",
            "UPDATE users SET display_name = ?",
            "UPDATE plan_members SET nickname = ?",
        ] {
            let short: String = name.chars().take(40).collect();
            let value = if sql.contains("nickname") {
                &short
            } else {
                name
            };
            w.sql(sql, &[value]).await;
        }
        w.sql("UPDATE plans SET total_cents = 99999999", &[]).await;
        // A second plan, so that the list of plans is shown too.
        w.repo
            .create_plan(&CreatePlanInput {
                id: "pln-2".to_owned(),
                chat_id: HOST.to_string(),
                chat_title: None,
                name: name.to_owned(),
                host_user_id: HOST.to_string(),
                proxy: PayNowProxy::parse("91234567").expect("proxy"),
                total_cents: 99_999_999,
                cadence: Cadence::Monthly,
                anchor_day: 1,
                rounding_mode: RoundingMode::HostSafeCeil,
                host_participates: true,
                split_seats: None,
                reminder_days: vec![3],
                next_bill_date: date("2027-02-01"),
                now_iso: "2027-01-01T00:00:00Z".to_owned(),
            })
            .await
            .expect("second plan");
        w.repo
            .upsert_plan_member("pln-2", "20", MemberStatus::Active, "2027-01-01T00:00:00Z")
            .await
            .expect("member");

        let before = "2027-01-30T04:00:00Z";
        w.tap(before, HOST, "mem:pln-1:cs:20").await;
        w.tap(before, HOST, "ed:pln-1:skip").await;
        w.tick("2027-01-31T02:00:00Z").await;
        let now = "2027-01-31T04:00:00Z";
        w.owe(ALICE, 99_999_999, now).await;
        for (user, taps) in [
            (
                ALICE,
                &[
                    "nav:status",
                    "qr:pln-1",
                    "paid:pln-1",
                    "nav:status",
                    "lv:pln-1",
                ][..],
            ),
            (BOB, &["paid:pln-1"]),
            (
                HOST,
                &[
                    "nav:status",
                    "nav:help",
                    "nav:edit",
                    "pnd:pln-1",
                    "bulk:pln-1",
                    "rmd:pln-1",
                    "qr:pln-1",
                    "hist:pln-1",
                    "mem:pln-1:list:0",
                    "mem:pln-1:v:20",
                    "mem:pln-1:cs:20",
                    "mem:pln-1:rm:20",
                    "mem:pln-1:add:0",
                    "ed:pln-1:menu",
                    "ed:pln-1:fields",
                    "ed:pln-1:cad",
                    "ed:pln-1:cad_semiannual",
                    "ed:pln-1:seats",
                    "ed:pln-1:seats_6",
                    "ed:pln-1:seat",
                    "ed:pln-1:rnd",
                    "ed:pln-1:skip",
                    "ed:pln-1:arch",
                    "ed:pln-1:pause",
                    "ed:pln-1:menu",
                ],
            ),
        ] {
            for data in taps {
                w.tap(now, user, data).await;
            }
        }
        w.say(now, HOST, "/status").await;
        w.say(now, HOST, "/help").await;
        w.say(now, HOST, "/start").await;

        // Setting up a plan, up to the card with its invite link.
        w.tap(now, HOST, "nav:new").await;
        let short: String = name.chars().take(80).collect();
        w.say(now, HOST, &short).await;
        w.say(now, HOST, "999999.99").await;
        w.say(now, HOST, "31").await;
        for data in [
            "st:cad:semiannual",
            "st:seat:no",
            "st:seats:ask",
            "st:seats:9",
            "st:go:ask",
        ] {
            w.tap(now, HOST, data).await;
        }
        w.api.take();
        w.say(now, HOST, "91234567").await;
        assert!(w.labels().contains(&"📋 Copy Invite".to_owned()));
    }
}

#[tokio::test]
async fn host_can_preview_qr_on_archived_plan_while_settled_member_cannot() {
    let w = billed_world().await;
    let now = "2027-01-06T04:00:00Z";
    w.tap(now, HOST, "ed:pln-1:archok").await;
    w.api.take();

    // Host can still preview QR on an archived plan.
    w.tap(now, HOST, "qr:pln-1").await;
    assert_eq!(
        w.calls_of("sendPhoto"),
        1,
        "host should get QR photo on archived plan"
    );

    // A settled non-host member cannot open QR on an archived plan.
    w.repo
        .append_ledger_entry(&ledger_core::LedgerEntry {
            id: "pay-alice".to_owned(),
            plan_id: PLAN.to_owned(),
            cycle_id: None,
            member_user_id: ALICE.to_string(),
            kind: ledger_core::LedgerEntryKind::PaymentConfirmed,
            amount_cents: 500,
            note: None,
            actor_user_id: HOST.to_string(),
            created_at: now.to_owned(),
        })
        .await
        .expect("settle alice");
    w.api.take();
    w.tap(now, ALICE, "qr:pln-1").await;
    assert_eq!(
        w.calls_of("sendPhoto"),
        0,
        "settled member must not get QR on archived plan"
    );
    assert!(
        w.api.last_toast().contains("archived"),
        "{}",
        w.api.last_toast()
    );
}
