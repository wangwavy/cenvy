//! Where a group and private chats meet: nothing private is shown in a group, and nobody is left
//! out because of what the bot knew before.

mod common;

use common::*;

const STRANGER: i64 = 777;
const OTHER_GROUP: i64 = -1_009_999;
const NOW: &str = "2027-01-10T04:00:00Z";
const LATER: &str = "2027-01-10T05:00:00Z";
const ANONYMOUS_ADMIN: i64 = 1_087_968_824;

async fn plan_record(w: &World) -> storage::PlanRecord {
    w.repo.get_plan(PLAN).await.expect("plan").expect("some")
}

async fn dms_off(w: &World, uid: i64) {
    w.repo
        .set_user_dm_enabled(&uid.to_string(), false, NOW)
        .await
        .expect("off");
}

fn shown_to_all(w: &World, chat_id: i64) -> String {
    let mut sent = w.api.sent_to(chat_id);
    sent.retain(|p| p["ephemeral_message_parameters"].is_null());
    texts(&sent).join("\n")
}

async fn private_world() -> World {
    let w = World::new(PlanSpec {
        chat_id: HOST,
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.take();
    w
}

#[tokio::test]
async fn a_paynow_number_never_stays_in_the_group() {
    for who in [HOST, ANONYMOUS_ADMIN] {
        let w = World::new(PlanSpec::default()).await;
        w.tap_on(NOW, HOST, GROUP, "⚙️ Manage Plan", "ed:pln-1:paynow")
            .await
            .expect("tap");
        let mut question = w.question();
        if who == HOST {
            w.answer(NOW, HOST, GROUP, &question, "9123").await;
            question = w.question();
        }
        w.api.take();
        // Too late by now, or not from someone the bot can see.
        w.answer("2027-01-10T04:20:00Z", who, GROUP, &question, "98765432")
            .await;
        assert_eq!(w.calls_of("deleteMessage"), 1, "{}", w.screen());
    }
}

#[tokio::test]
async fn a_waiting_payment_card_follows_the_plan() {
    let w = billed_world().await;
    dms_off(&w, HOST).await;
    w.api.fail_when(|m, p| {
        (m == "sendMessage" && is_chat(p, GROUP)).then(|| api_error(500, "Internal Server Error"))
    });
    w.tap(NOW, ALICE, "paid:pln-1").await;
    w.api.fail_when(|_, _| None);
    w.tap_on(NOW, HOST, OTHER_GROUP, "", "mvh:pln-1")
        .await
        .expect("tap");
    w.api.take();
    w.tick(LATER).await;
    assert!(w.said_to(GROUP).is_empty(), "{}", w.said_to(GROUP));
    assert!(w.said_to(OTHER_GROUP).contains("S$5.00"));
}

#[tokio::test]
async fn a_move_asks_and_tells_people_who_left_and_still_owe() {
    let w = private_world().await;
    for uid in [ALICE, BOB] {
        w.tap(NOW, uid, "lv2:pln-1").await;
    }
    w.message(
        NOW,
        HOST,
        GROUP,
        json!({ "text": "/start@TestBot move_pln-1" }),
    )
    .await;
    assert_eq!(plan_record(&w).await.plan.chat_id, HOST.to_string());
    w.api.take();
    w.tap_on(NOW, HOST, GROUP, "", "mvh:pln-1")
        .await
        .expect("tap");
    assert!(w.said_to(ALICE).contains("People there see who owes what"));
}

#[tokio::test]
async fn leaving_a_deleted_topic_keeps_the_new_one() {
    let w = World::new(PlanSpec::default()).await;
    w.repo.set_plan_topic(PLAN, Some(7)).await.expect("topic");
    w.api.fail_when(|_, p| {
        (p["message_thread_id"] == json!(7))
            .then(|| api_error(400, "Bad Request: message thread not found"))
    });
    let message = json!({
        "message_id": 5, "message_thread_id": 9, "is_topic_message": true,
        "chat": { "id": OTHER_GROUP, "type": "supergroup" },
    });
    let tap = json!({
        "id": "cq", "data": "mvh:pln-1",
        "from": { "id": HOST, "first_name": "Host" }, "message": message,
    });
    w.update(NOW, json!({ "update_id": 1, "callback_query": tap }))
        .await
        .expect("tap");
    let record = plan_record(&w).await;
    assert_eq!(record.plan.chat_id, OTHER_GROUP.to_string());
    assert_eq!(record.topic_id, Some(9));
}

#[tokio::test]
async fn a_group_that_allows_messages_again_gets_reminders_again() {
    let w = billed_world().await;
    dms_off(&w, BOB).await;
    // An admin turns off messages for everyone. Telegram doesn't tell a bot about that.
    w.api.fail_when(|m, p| {
        let text = "Bad Request: not enough rights to send text messages to the chat";
        (m == "sendMessage" && is_chat(p, GROUP)).then(|| api_error(400, text))
    });
    for hour in 2..5 {
        for minute in ["00", "15", "30", "45"] {
            w.tick(&format!("2027-01-08T0{hour}:{minute}:00Z")).await;
        }
    }
    w.api.fail_when(|_, _| None);
    w.api.take();
    w.tick("2027-01-12T02:00:00Z").await;
    assert!(w.said_to(GROUP).contains("Bob"), "{}", w.said_to(GROUP));
    w.tap("2027-01-12T03:00:00Z", HOST, "mem:pln-1:list:0")
        .await;
    assert!(!w.screen().contains("can't post"), "{}", w.screen());
}

#[tokio::test]
async fn an_upgraded_group_is_not_closed() {
    let w = World::new(PlanSpec::default()).await;
    let old = json!({ "id": GROUP, "type": "group" });
    let new = json!({ "id": OTHER_GROUP, "type": "supergroup" });
    let updates = [
        json!({ "my_chat_member": { "chat": old, "new_chat_member": { "status": "left" } } }),
        json!({ "my_chat_member": { "chat": new, "new_chat_member": { "status": "member" } } }),
        json!({ "message": { "message_id": 1, "chat": old, "migrate_to_chat_id": OTHER_GROUP } }),
    ];
    for (id, mut update) in updates.into_iter().enumerate() {
        update["update_id"] = json!(id);
        w.update(NOW, update).await.expect("handled");
    }
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    assert!(!w.screen().contains("can't post"), "{}", w.screen());
}

#[tokio::test]
async fn someone_who_left_is_not_named_when_telegram_will_not_say() {
    for by_hand in [true, false] {
        let w = billed_world().await;
        dms_off(&w, BOB).await;
        let left = json!({ "left_chat_member": { "id": BOB, "first_name": "Bob" } });
        w.message("2027-01-07T02:00:00Z", BOB, GROUP, left).await;
        let silence = api_error(400, "Bad Request: member list is inaccessible");
        w.set_member_in_group(BOB, Err(silence)).await;
        w.api.take();
        if by_hand {
            w.tap("2027-01-07T02:30:00Z", HOST, "rmd:pln-1").await;
        } else {
            w.tick("2027-01-08T02:00:00Z").await;
        }
        assert!(!w.said_to(GROUP).contains("Bob"), "by hand: {by_hand}");
    }
}

#[tokio::test]
async fn i_paid_says_so_when_nobody_can_reach_the_host() {
    let w = billed_world().await;
    dms_off(&w, HOST).await;
    let left = json!({ "left_chat_member": { "id": HOST, "first_name": "Host" } });
    w.message(NOW, HOST, GROUP, left).await;
    w.tap(NOW, ALICE, "paid:pln-1").await;
    assert!(
        w.api.last_toast().contains("can't reach the host"),
        "{}",
        w.screen()
    );

    // A host who erased their data is left alone.
    let w = private_world().await;
    w.tap(NOW, HOST, "ed:pln-1:archok").await;
    w.tap(NOW, HOST, "nav:forget").await;
    w.api.take();
    w.tap(NOW, ALICE, "paid:pln-1").await;
    assert!(w.said_to(HOST).is_empty(), "{}", w.said_to(HOST));
}

#[tokio::test]
async fn only_people_in_the_plan_can_pay_for_it() {
    let w = World::new(PlanSpec::default()).await;
    w.tap(NOW, ALICE, "qr:pln-1").await;
    let paid = w.button("I Paid");
    w.tap(NOW, HOST, "mem:pln-1:rmok:20").await;
    w.api.take();
    w.tap(NOW, ALICE, &paid).await;
    w.tap(NOW, STRANGER, &paid).await;
    // Someone in the group gets a way in, before they pay anything.
    for data in [paid.as_str(), "qr:pln-1"] {
        w.tap_on(NOW, STRANGER, GROUP, "", data).await.expect("tap");
        assert!(w.api.last_toast().contains("Join Plan"));
    }
    assert!(w.said_to(HOST).is_empty(), "{}", w.said_to(HOST));
    assert_eq!(w.calls_of("sendPhoto"), 0);
}

#[tokio::test]
async fn checking_a_payment_from_a_private_list_stays_private() {
    let w = billed_world().await;
    w.tap(NOW, ALICE, "paid:pln-1").await;
    w.api.take();
    // A message that only one person sees has no ID.
    w.tap_under(NOW, HOST, GROUP, 0, "⚙️ Manage Plan", "pnd:pln-1")
        .await
        .expect("list");
    for (label, text) in [
        ("S$5.00", "⏳ Payments to Confirm — Music"),
        ("Yes, I Got It", "⚠️ Verify in your bank app"),
    ] {
        let data = w.button(label);
        w.tap_under(NOW, HOST, GROUP, 0, text, &data)
            .await
            .expect(label);
    }
    assert_eq!(w.balance(ALICE).await, 0);
    assert!(
        shown_to_all(&w, GROUP).is_empty(),
        "{}",
        shown_to_all(&w, GROUP)
    );
}
