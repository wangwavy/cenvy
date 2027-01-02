//! Money and messages: who is billed, who is reminded, and what happens when Telegram is down.

mod common;

use common::*;

const DOWN: &str = "error sending request";

fn due_in_january() -> PlanSpec {
    PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    }
}

#[tokio::test]
async fn a_hand_charge_counts_for_a_quarterly_bill_that_moved_to_another_month() {
    let w = World::new(PlanSpec {
        cadence: Cadence::Quarterly,
        next_bill_date: "2027-02-25",
        anchor_day: 25,
        ..PlanSpec::default()
    })
    .await;
    w.tap("2027-02-10T04:00:00Z", HOST, "mem:pln-1:b2027-02:20")
        .await;
    assert_eq!(w.balance(ALICE).await, 500);

    w.set_next_bill("2027-03-05").await;
    w.tick("2027-03-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 500, "it is the same bill");
    assert_eq!(w.balance(BOB).await, 500);

    w.set_next_bill("2027-06-05").await;
    w.tick("2027-06-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 1_000, "the next one is not");
}

#[tokio::test]
async fn a_month_can_only_be_charged_ahead_while_it_has_a_bill_coming() {
    let w = billed_world().await;
    w.tap("2027-01-20T04:00:00Z", HOST, "mem:pln-1:cs:20").await;
    assert!(
        !w.labels().iter().any(|l| l.contains("bill")),
        "January is billed and February has not begun: {:?}",
        w.labels()
    );
    w.tap("2027-02-01T04:00:00Z", HOST, "mem:pln-1:cs:20").await;
    assert!(w.labels()[0].contains("Feb 2027 bill"), "{:?}", w.labels());
}

#[tokio::test]
async fn a_bill_arrives_after_two_days_offline_and_only_once() {
    let w = World::new(due_in_january()).await;
    w.api.fail_when(|_, _| Some(api_error(0, DOWN)));
    for hour in 1..48 {
        let day = 5 + hour / 24;
        w.tick(&format!("2027-01-{day:02}T{:02}:30:00Z", hour % 24))
            .await;
    }
    w.api.take();
    w.api.fail_when(|_, _| None);
    w.tick("2027-01-07T10:00:00Z").await;
    w.tick("2027-01-07T12:00:00Z").await;
    for chat in [GROUP, ALICE, BOB] {
        assert_eq!(w.api.sent_to(chat).len(), 1);
    }
}

#[tokio::test]
async fn a_bill_nobody_could_receive_for_a_week_is_given_up_on() {
    let w = World::new(due_in_january()).await;
    w.api
        .fail_when(|_, _| Some(api_error(500, "Internal Server Error")));
    for day in 5..=18 {
        w.tick(&format!("2027-01-{day:02}T02:00:00Z")).await;
    }
    let pending =
        "SELECT COUNT(*) FROM outbox_messages WHERE status = 'pending' AND dedupe_key LIKE 'bill%'";
    assert_eq!(w.count(pending).await, 0);
    let failed = w.activity().await;
    assert!(failed.iter().any(|(event, _)| event == "bill_failed"));
}

#[tokio::test]
async fn a_bill_telegram_never_confirms_is_sent_three_times_at_most() {
    let w = World::new(due_in_january()).await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, GROUP)).then(|| api_error(504, "Gateway Timeout"))
    });
    for hour in 2..14 {
        w.tick(&format!("2027-01-05T{hour:02}:00:00Z")).await;
    }
    assert_eq!(w.api.sent_to(GROUP).len(), 3, "each may be one more copy");
    let host = w.said_to(HOST);
    assert!(host.contains("never confirmed"), "{host}");
    assert_eq!(w.api.sent_to(HOST).len(), 1, "told once");
}

#[tokio::test]
async fn a_bill_queued_before_a_week_switched_off_still_gets_its_tries() {
    let w = World::new(due_in_january()).await;
    w.api.fail_when(|_, _| Some(api_error(0, DOWN)));
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.fail_when(|_, _| {
        Some(TelegramApiError {
            retry_after_sec: Some(5),
            ..api_error(429, "Too Many Requests")
        })
    });
    w.tick("2027-01-13T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tick("2027-01-13T03:00:00Z").await;
    assert!(w.said_to(GROUP).contains("Total:"), "{}", w.said_to(GROUP));
}

#[tokio::test]
async fn one_plan_that_cannot_be_read_does_not_hold_up_the_other_messages() {
    let w = World::new(due_in_january()).await;
    w.sql(
        "INSERT INTO plans SELECT 'pln-2', chat_id, 'Zed', host_user_id, paynow_proxy_type,
            paynow_proxy_enc, paynow_proxy_mask, total_cents, cadence, anchor_day, rounding_mode,
            host_participates, reminder_days_json, next_bill_date, cycle_count, status,
            created_at, updated_at, chat_title, split_seats, topic_id, skipped_until FROM plans WHERE id = ?",
        &[PLAN],
    )
    .await;
    w.repo
        .upsert_plan_member("pln-2", "20", MemberStatus::Active, "2027-01-01T00:00:00Z")
        .await
        .expect("member");
    w.api.fail_when(|_, _| Some(api_error(0, DOWN)));
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.sql("UPDATE plans SET cadence = 'weekly?' WHERE id = ?", &[PLAN])
        .await;
    let now = "2027-01-05T03:00:00Z";
    let result = run_scheduled_tick(&w.ctx(now), ScheduledTickOptions::default()).await;
    assert!(result.is_err(), "the problem is still reported");
    assert!(w.said_to(GROUP).contains("Zed"), "{}", w.said_to(GROUP));
}

#[tokio::test]
async fn a_bill_refused_by_a_closed_topic_waits_and_the_host_hears_why() {
    let w = World::new(due_in_january()).await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, GROUP))
            .then(|| api_error(400, "Bad Request: TOPIC_CLOSED"))
    });
    for hour in 2..14 {
        w.tick(&format!("2027-01-05T{hour:02}:00:00Z")).await;
    }
    assert!(w.said_to(HOST).contains("can't post in"));
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tick("2027-01-06T02:00:00Z").await;
    assert!(w.said_to(GROUP).contains("Total:"), "{}", w.said_to(GROUP));
}

#[tokio::test]
async fn a_bill_telegram_refuses_for_good_is_reported_to_the_host() {
    let w = World::new(due_in_january()).await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, GROUP)).then(|| api_error(400, "Bad Request: SOMETHING"))
    });
    for hour in 2..14 {
        w.tick(&format!("2027-01-05T{hour:02}:00:00Z")).await;
    }
    let host = w.said_to(HOST);
    assert!(host.contains("didn't accept the Jan 2027 bill"), "{host}");
}

#[tokio::test]
async fn someone_who_never_opened_the_bot_counts_as_having_no_dms() {
    let w = World::new(due_in_january()).await;
    w.set_member_in_group(BOB, Ok(json!({ "status": "left" })))
        .await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, BOB))
            .then(|| api_error(400, "Bad Request: chat not found"))
    });
    w.tick("2027-01-05T02:00:00Z").await;
    w.tick("2027-01-05T02:15:00Z").await;
    assert_eq!(w.api.sent_to(BOB).len(), 1, "not tried again and again");
    let host = w.said_to(HOST);
    assert!(host.contains("<b>Bob</b>"), "{host}");
    assert!(!host.contains("Alice"), "{host}");
}

#[tokio::test]
async fn thirty_people_out_of_reach_are_all_named_once() {
    let w = World::new(due_in_january()).await;
    for person in 0..30 {
        let uid = 5_000 + person;
        w.repo
            .upsert_user(
                &uid.to_string(),
                &format!("Guest{person:02}"),
                None,
                Some(false),
                None,
                "2027-01-01T00:00:00Z",
            )
            .await
            .expect("user");
        w.repo
            .upsert_plan_member(
                PLAN,
                &uid.to_string(),
                MemberStatus::Active,
                "2027-01-01T00:00:00Z",
            )
            .await
            .expect("member");
        w.set_member_in_group(uid, Ok(json!({ "status": "left" })))
            .await;
    }
    for minute in 0..4 {
        w.tick(&format!("2027-01-05T02:0{minute}:00Z")).await;
    }
    let host = w.said_to(HOST);
    for person in 0..30 {
        let name = format!("Guest{person:02}");
        assert_eq!(host.matches(&name).count(), 1, "{name} in {host}");
    }
}

#[tokio::test]
async fn a_reminder_left_over_from_before_gives_way_to_the_newer_one() {
    let w = billed_world().await;
    w.api.fail_when(|_, _| Some(api_error(0, DOWN)));
    w.tick("2027-01-08T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tick("2027-01-12T02:00:00Z").await;
    assert_eq!(w.api.sent_to(ALICE).len(), 1, "{}", w.said_to(ALICE));
}

#[tokio::test]
async fn a_second_debt_in_the_same_month_gets_its_own_reminders() {
    let w = billed_world().await;
    w.tick("2027-01-08T02:00:00Z").await;
    w.tap("2027-01-09T03:00:00Z", HOST, "mem:pln-1:mp:20").await;
    w.tap("2027-01-09T03:00:30Z", HOST, "mem:pln-1:mp:30").await;
    w.charge_extra("2027-01-25T03:00:00Z", ALICE).await;
    w.api.take();
    w.tick("2027-01-28T02:00:00Z").await;
    w.tick("2027-01-29T02:00:00Z").await;
    assert!(w.said_to(ALICE).contains("reminder"));
    assert_eq!(w.api.sent_to(ALICE).len(), 1, "and only one of them");
}

#[tokio::test]
async fn one_unreachable_send_is_enough_to_wait_for_the_next_tick() {
    let w = World::new(due_in_january()).await;
    w.api.fail_when(|_, _| Some(api_error(0, DOWN)));
    w.tick("2027-01-05T02:00:00Z").await;
    assert_eq!(w.calls_of("sendMessage"), 1, "each would time out in turn");
    assert_eq!(
        w.count("SELECT COUNT(*) FROM outbox_messages WHERE status = 'pending'")
            .await,
        3
    );
}

#[tokio::test]
async fn a_bill_that_waited_shows_the_balances_of_now() {
    let w = World::new(due_in_january()).await;
    w.api.fail_when(|_, _| Some(api_error(0, DOWN)));
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.tap("2027-01-05T03:00:00Z", HOST, "mem:pln-1:mp:20").await;
    w.api.take();

    w.tick("2027-01-05T04:00:00Z").await;
    let group = w.said_to(GROUP);
    assert!(group.contains("Alice</a> — Paid ✅"), "{group}");
    assert!(group.contains("Bob</a> — Owes <b>S$5.00</b>"), "{group}");
    assert_eq!(w.said_to(ALICE), "", "she has nothing left to pay");
    assert!(!w.said_to(BOB).is_empty());
}

#[tokio::test]
async fn erasing_someone_takes_their_name_out_of_what_is_still_queued() {
    let w = World::new(due_in_january()).await;
    w.api.fail_when(|_, _| Some(api_error(0, DOWN)));
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.tap("2027-01-05T03:00:00Z", ALICE, "nav:forget").await;
    let left = w
        .count("SELECT COUNT(*) FROM outbox_messages WHERE payload_json LIKE '%Alice%'")
        .await;
    assert_eq!(left, 0);
    w.api.take();
    w.tick("2027-01-05T04:00:00Z").await;
    let group = w.said_to(GROUP);
    assert!(group.contains("Former Member"), "{group}");
    assert!(!group.contains("Alice"), "{group}");
}

#[tokio::test]
async fn a_new_debt_starts_its_own_reminders() {
    let w = billed_world().await;
    w.tap("2027-01-06T03:00:00Z", HOST, "mem:pln-1:mp:20").await;
    w.tap("2027-01-06T03:00:30Z", HOST, "mem:pln-1:mp:30").await;
    // Charged for something else, 20 days after the bill.
    w.charge_extra("2027-01-25T03:00:00Z", ALICE).await;
    w.api.take();

    w.tick("2027-01-26T02:00:00Z").await;
    w.tick("2027-01-27T02:00:00Z").await;
    assert_eq!(w.said_to(GROUP) + &w.said_to(ALICE), "", "nothing so soon");
    w.tick("2027-01-28T02:00:00Z").await;
    let text = w.said_to(ALICE);
    assert!(!text.is_empty(), "three days later");
    assert!(!text.contains("Final"), "{text}");
}

#[tokio::test]
async fn people_outside_the_group_are_not_looked_up_on_every_tick() {
    let w = billed_world().await;
    w.sql("UPDATE users SET dm_enabled = 0", &[]).await;
    for uid in [ALICE, BOB] {
        w.set_member_in_group(uid, Ok(json!({ "status": "left" })))
            .await;
    }
    for minute in 0..60 {
        w.tick(&format!("2027-01-08T02:{minute:02}:00Z")).await;
    }
    assert_eq!(w.calls_of("getChatMember"), 2);
    w.tick("2027-01-08T05:30:00Z").await;
    assert_eq!(w.calls_of("getChatMember"), 4, "looked up again later");
}

#[tokio::test]
async fn a_reminder_telegram_did_not_confirm_is_not_sent_twice() {
    let w = billed_world().await;
    w.api
        .fail_when(|m, _| (m == "sendMessage").then(|| api_error(408, "timed out")));
    w.tap("2027-01-08T01:00:00Z", HOST, "rmd:pln-1").await;
    let toast = w.api.last_toast();
    assert!(toast.contains("didn't confirm"), "{toast}");
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tap("2027-01-08T01:01:00Z", HOST, "rmd:pln-1").await;
    w.tick("2027-01-08T02:00:00Z").await;
    assert_eq!(w.said_to(ALICE), "");
    assert_eq!(w.said_to(GROUP), "");
}

#[tokio::test]
async fn remind_follows_a_group_that_became_a_supergroup() {
    let w = billed_world().await;
    let new_chat = -1_009_999;
    w.api.fail_when(move |m, p| {
        (m == "sendMessage" && is_chat(p, GROUP)).then(|| TelegramApiError {
            migrate_to_chat_id: Some(new_chat),
            ..api_error(400, "group chat was upgraded to a supergroup chat")
        })
    });
    w.tap("2027-01-08T01:00:00Z", HOST, "rmd:pln-1").await;
    assert_eq!(w.api.sent_to(new_chat).len(), 1);
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("plan");
    assert_eq!(plan.plan.chat_id, new_chat.to_string());
}

#[tokio::test]
async fn one_unreadable_plan_does_not_stop_the_others() {
    let w = World::new(due_in_january()).await;
    w.sql(
        "INSERT INTO plans SELECT 'pln-0', chat_id, name, host_user_id, paynow_proxy_type,
            paynow_proxy_enc, paynow_proxy_mask, total_cents, 'weekly?', anchor_day, rounding_mode,
            host_participates, reminder_days_json, next_bill_date, cycle_count, status,
            created_at, updated_at, chat_title, split_seats, topic_id, skipped_until FROM plans WHERE id = ?",
        &[PLAN],
    )
    .await;
    let now = "2027-01-05T02:00:00Z";
    let result = run_scheduled_tick(&w.ctx(now), ScheduledTickOptions::default()).await;
    assert!(result.is_err(), "the problem is still reported");
    assert_eq!(w.balance(ALICE).await, 500);
}

#[tokio::test]
async fn a_private_screenshot_is_never_posted_in_the_group() {
    let w = billed_world().await;
    claim(&w, ALICE, "2027-01-06T04:00:00Z").await;
    let attach = w.button("Screenshot");
    w.tap("2027-01-06T04:01:00Z", ALICE, &attach).await;
    w.api.fail_when(|m, p| {
        (m == "sendPhoto" && is_chat(p, HOST)).then(|| api_error(403, "Forbidden: bot was blocked"))
    });
    w.api.take();
    let photo =
        json!({ "photo": [{ "file_id": "f", "file_unique_id": "u", "width": 1, "height": 1 }] });
    w.message("2027-01-06T04:02:00Z", ALICE, ALICE, photo).await;
    assert_eq!(w.api.sent_to(GROUP).len(), 0);
    let reply = w.said_to(ALICE);
    assert!(reply.contains("couldn't reach the host"), "{reply}");
}

#[tokio::test]
async fn a_screenshot_sent_as_a_file_or_text_gets_an_answer() {
    let w = billed_world().await;
    claim(&w, ALICE, "2027-01-06T04:00:00Z").await;
    let attach = w.button("Screenshot");
    w.tap("2027-01-06T04:01:00Z", ALICE, &attach).await;
    let file = json!({ "document": { "file_id": "f", "mime_type": "image/png" } });
    w.message("2027-01-06T04:02:00Z", ALICE, ALICE, file).await;
    assert!(
        w.screen().contains("as a photo, not as a file"),
        "{}",
        w.screen()
    );
    w.say("2027-01-06T04:02:30Z", ALICE, "here it is").await;
    assert!(
        w.screen().contains("as a photo, or /cancel"),
        "{}",
        w.screen()
    );

    let photo =
        json!({ "photo": [{ "file_id": "f", "file_unique_id": "u", "width": 1, "height": 1 }] });
    w.message("2027-01-06T04:03:00Z", ALICE, ALICE, photo).await;
    assert_eq!(w.calls_of("sendPhoto"), 1, "the question stayed open");
}

#[tokio::test]
async fn old_history_is_cleared_and_recent_history_kept() {
    let w = billed_world().await;
    let sent = "SELECT COUNT(*) FROM outbox_messages";
    let before = w.count(sent).await;
    w.tick("2027-02-05T02:00:00Z").await;
    assert!(w.count(sent).await > before);
    w.tick("2027-04-20T02:00:00Z").await;
    let january = "SELECT COUNT(*) FROM outbox_messages WHERE dedupe_key LIKE '%2027-01%'";
    assert_eq!(w.count(january).await, 0);
    let february = "SELECT COUNT(*) FROM outbox_messages WHERE dedupe_key LIKE '%2027-02%'";
    assert!(w.count(february).await > 0);
}

#[tokio::test]
async fn many_plans_on_one_day_get_one_round_of_reminders_each() {
    let w = World::new(due_in_january()).await;
    let now = "2027-01-01T00:00:00Z";
    for plan in 2..=8 {
        let id = format!("pln-{plan}");
        w.repo
            .create_plan(&CreatePlanInput {
                id: id.clone(),
                chat_id: (GROUP - plan).to_string(),
                chat_title: None,
                name: format!("Plan {plan}"),
                host_user_id: HOST.to_string(),
                proxy: PayNowProxy::parse("91234567").expect("proxy"),
                total_cents: 1_000,
                cadence: Cadence::Monthly,
                anchor_day: 5,
                rounding_mode: RoundingMode::HostSafeCeil,
                host_participates: false,
                split_seats: None,
                reminder_days: vec![3],
                next_bill_date: date("2027-01-05"),
                now_iso: now.to_owned(),
            })
            .await
            .expect("plan");
        for person in 0..6 {
            let uid = (1_000 * plan + person).to_string();
            w.repo
                .upsert_user(&uid, "Friend", None, Some(true), None, now)
                .await
                .expect("user");
            w.repo
                .upsert_plan_member(&id, &uid, MemberStatus::Active, now)
                .await
                .expect("member");
        }
    }
    for minute in 0..10 {
        w.tick(&format!("2027-01-05T02:{minute:02}:00Z")).await;
    }
    w.api.take();

    for minute in 0..40 {
        w.tick(&format!("2027-01-08T02:{minute:02}:00Z")).await;
    }
    for plan in 2..=8 {
        assert_eq!(w.api.sent_to(GROUP - plan).len(), 1, "group of plan {plan}");
        for person in 0..6 {
            let uid = 1_000 * plan + person;
            assert_eq!(w.api.sent_to(uid).len(), 1, "person {uid}");
        }
    }
}

#[tokio::test]
async fn queued_group_reminder_is_dropped_when_plan_moves_to_dms() {
    let w = billed_world().await;
    // Trigger day+3 reminder enqueue, while Telegram is down so it stays queued in outbox.
    w.api.fail_when(|method, payload| {
        if method == "sendMessage" && payload["chat_id"] == json!(GROUP.to_string()) {
            return Some(TelegramApiError {
                status_code: 0,
                description: DOWN.to_owned(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        None
    });
    w.tick("2027-01-08T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.api.take();

    // Host moves the plan to DMs (removes it from the old group).
    w.repo
        .move_plan(
            PLAN,
            &GROUP.to_string(),
            &HOST.to_string(),
            None,
            "2027-01-08T02:05:00Z",
        )
        .await
        .expect("move plan to DMs");

    // Next drain tick must NOT send the stale group reminder to the old group or to host DM.
    w.tick("2027-01-08T03:00:00Z").await;
    assert!(
        w.api.sent_to(GROUP).is_empty(),
        "old group must not receive reminder after move"
    );
    assert!(
        w.api.sent_to(HOST).is_empty(),
        "host DM must not receive stale group reminder"
    );
}

#[tokio::test]
async fn two_members_blocking_bill_dm_both_notify_host() {
    let w = World::new(PlanSpec {
        chat_id: HOST,
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.api.fail_when(|method, payload| {
        let chat = payload["chat_id"].as_str().unwrap_or("");
        if method == "sendMessage" && (chat == ALICE.to_string() || chat == BOB.to_string()) {
            return Some(TelegramApiError {
                status_code: 403,
                description: "Forbidden: bot was blocked by the user".to_owned(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        None
    });
    w.tick("2027-01-05T02:00:00Z").await;
    // Drain the queued missed-bill notices to host on the next tick.
    w.tick("2027-01-05T02:15:00Z").await;

    let host_text = w.said_to(HOST);
    assert!(
        host_text.contains("Alice"),
        "host should be told Alice missed the bill: {host_text}"
    );
    assert!(
        host_text.contains("Bob"),
        "host should be told Bob missed the bill: {host_text}"
    );
}
