//! Joining, leaving, settling, and what the bot says when an answer comes late or in the wrong place.

mod common;

use common::*;

const NOW: &str = "2027-01-10T04:00:00Z";
const LATER: &str = "2027-01-10T09:00:00Z";

async fn status_screen(w: &World, user: i64) -> (String, Vec<String>) {
    w.api.take();
    w.tap(NOW, user, "nav:status").await;
    (w.screen(), w.labels())
}

// ---------------------------------------------------------------------------
// Answers to old questions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_reply_to_an_old_question_is_not_taken_as_the_newest_answer() {
    let w = billed_world().await;
    w.tap(NOW, HOST, "mem:pln-1:cr:20").await;
    let about_alice = w.question();
    w.tap(NOW, HOST, "mem:pln-1:cr:30").await;
    let about_bob = w.question();

    w.answer(NOW, HOST, HOST, &about_alice, "5").await;
    assert_eq!(w.balance(ALICE).await, 500);
    assert_eq!(w.balance(BOB).await, 500, "not Bob's payment");
    assert!(
        w.screen().contains("replaced by a newer one"),
        "{}",
        w.screen()
    );

    w.answer(NOW, HOST, HOST, &about_bob, "5").await;
    assert_eq!(w.balance(BOB).await, 0);
}

#[tokio::test]
async fn two_answers_to_one_question_count_once() {
    let w = billed_world().await;
    w.tap(NOW, HOST, "mem:pln-1:cc:20").await;
    let question = w.question();
    w.answer(NOW, HOST, HOST, &question, "3").await;
    w.answer(NOW, HOST, HOST, &question, "3").await;
    assert_eq!(w.balance(ALICE).await, 800);
    assert!(w.screen().contains("took too long"), "{}", w.screen());
}

#[tokio::test]
async fn a_late_paynow_number_is_still_deleted_from_the_group() {
    let w = billed_world().await;
    w.tap_on(NOW, HOST, GROUP, "", "ed:pln-1:paynow")
        .await
        .expect("tap");
    let question = w.question();
    w.api.take();
    w.answer(LATER, HOST, GROUP, &question, "98765432").await;
    assert_eq!(w.calls_of("deleteMessage"), 1);
    assert!(w.screen().contains("nothing was saved"), "{}", w.screen());

    w.api.take();
    w.api
        .fail_when(|m, _| (m == "deleteMessage").then(|| api_error(400, "not enough rights")));
    w.answer(LATER, HOST, GROUP, &question, "98765432").await;
    assert!(w.screen().contains("delete your message"), "{}", w.screen());
}

#[tokio::test]
async fn ordinary_group_chat_is_never_an_answer() {
    let w = billed_world().await;
    w.tap_on(NOW, HOST, GROUP, "", "ed:pln-1:name")
        .await
        .expect("tap");
    w.api.take();
    w.message(NOW, HOST, GROUP, json!({ "text": "lunch at 1?" }))
        .await;
    w.message(NOW, ALICE, GROUP, json!({ "text": "98765432" }))
        .await;
    assert!(w.api.take().is_empty());
}

#[tokio::test]
async fn names_are_tidied_and_cannot_be_a_paynow_number() {
    let w = billed_world().await;
    w.tap(NOW, HOST, "ed:pln-1:name").await;
    w.say(NOW, HOST, "+65 9876 5432").await;
    assert!(
        w.screen().contains("looks like a PayNow number"),
        "{}",
        w.screen()
    );
    w.say(NOW, HOST, "  Family\n\n  Music ").await;
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("plan");
    assert_eq!(plan.plan.name, "Family Music");

    w.tap(NOW, HOST, "mem:pln-1:nn:20").await;
    w.say(NOW, HOST, "98765432").await;
    assert!(
        w.screen().contains("looks like a PayNow number"),
        "{}",
        w.screen()
    );
}

// ---------------------------------------------------------------------------
// Adding people
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_private_message_always_gets_an_answer() {
    let w = billed_world().await;
    for (extra, answer) in [
        (json!({ "text": "hello?" }), "I only understand buttons"),
        (json!({ "text": "/balance" }), "/help"),
        (json!({ "text": "98765432" }), "I deleted it"),
        (json!({ "contact": { "phone_number": "1" } }), "Add Member"),
        (
            json!({ "photo": [{
                "file_id": "f", "file_unique_id": "u", "width": 1, "height": 1,
            }] }),
            "payment screenshot",
        ),
    ] {
        w.api.take();
        w.message(NOW, ALICE, ALICE, extra.clone()).await;
        assert!(w.screen().contains(answer), "{extra}: {}", w.screen());
        assert!(w.labels().contains(&"📊 My Plans".to_owned()));
        let deleted = usize::from(extra["text"] == "98765432");
        assert_eq!(w.calls_of("deleteMessage"), deleted, "{extra}");

        // People in a group are talking to each other.
        w.api.take();
        w.message(NOW, ALICE, GROUP, extra.clone()).await;
        assert!(w.api.take().is_empty(), "{extra}");
    }
    // Telegram's own notices, such as a changed timer, are not from anybody.
    w.message(NOW, ALICE, ALICE, json!({})).await;
    assert!(w.api.take().is_empty());
}

#[tokio::test]
async fn typing_cancel_ends_a_question_and_is_never_the_answer() {
    let w = billed_world().await;
    for word in ["cancel", "Stop"] {
        w.tap(NOW, HOST, "ed:pln-1:name").await;
        w.say(NOW, HOST, word).await;
        assert!(w.screen().contains("Nothing was changed"), "{}", w.screen());
    }
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("plan");
    assert_eq!(plan.plan.name, "Music");
    assert_eq!(w.count("SELECT COUNT(*) FROM setup_sessions").await, 0);
}

#[tokio::test]
async fn add_member_works_in_a_group() {
    let w = World::new(PlanSpec::default()).await;
    w.repo
        .upsert_user("40", "Carol Secret", Some("carol"), Some(true), None, NOW)
        .await
        .expect("user");
    w.tap_on(NOW, HOST, GROUP, "", "mem:pln-1:add:0")
        .await
        .expect("tap");
    let question = w.question();
    assert_eq!(question.1["reply_markup"]["selective"], json!(true));
    w.answer(NOW, HOST, GROUP, &question, "@nobody_here").await;
    let question = w.question();
    w.api.take();
    w.answer(NOW, HOST, GROUP, &question, "@carol").await;
    assert_eq!(member_status(&w, 40).await, MemberStatus::Active);

    let group = w.said_to(GROUP);
    assert!(
        group.contains("@carol") && !group.contains("Secret"),
        "{group}"
    );
    let told = w.said_to(40);
    assert!(told.contains("added you to <b>Music</b>"), "{told}");
    w.tap(NOW, 40, "lv2:pln-1").await;
    assert_eq!(member_status(&w, 40).await, MemberStatus::Removed);
}

#[tokio::test]
async fn a_contact_picked_too_late_gets_an_answer() {
    let w = World::new(PlanSpec::default()).await;
    w.tap(NOW, HOST, "mem:pln-1:add:0").await;
    let request = w.question().1["reply_markup"]["keyboard"][0][0]["request_users"]["request_id"]
        .as_i64()
        .expect("request");
    let picked = json!({ "users_shared": {
        "request_id": request, "users": [{ "user_id": 40, "first_name": "Carol" }] } });
    w.message(LATER, HOST, HOST, picked).await;
    assert!(w.screen().contains("took too long"), "{}", w.screen());
    let calls = w.api.take();
    let (_, last) = calls.last().expect("reply");
    assert_eq!(last["reply_markup"]["remove_keyboard"], json!(true));
}

#[tokio::test]
async fn in_a_forum_topic_nobody_is_picked_by_accident() {
    let w = billed_world().await;
    let in_topic = |text: &str| {
        json!({
            "text": text,
            "message_thread_id": 7,
            "reply_to_message": {
                "message_id": 7,
                "chat": { "id": GROUP, "type": "supergroup" },
                "from": { "id": 40, "first_name": "Topic Starter" },
            }
        })
    };
    w.message(NOW, HOST, GROUP, in_topic("/addmember")).await;
    w.message(NOW, HOST, GROUP, in_topic("/credit 5")).await;
    assert_eq!(w.count("SELECT COUNT(*) FROM plan_members").await, 2);
    assert_eq!(
        w.count("SELECT COUNT(*) FROM ledger_entries WHERE member_user_id = '40'")
            .await,
        0
    );
}

#[tokio::test]
async fn an_anonymous_admin_is_told_why_it_cannot_work() {
    let w = World::new(PlanSpec::default()).await;
    let bot = json!({ "id": 1_087_968_824, "is_bot": true, "first_name": "Group" });
    w.message(NOW, HOST, GROUP, json!({ "text": "/newplan", "from": bot }))
        .await;
    assert!(w.screen().contains("posting anonymously"), "{}", w.screen());
    assert_eq!(w.count("SELECT COUNT(*) FROM setup_sessions").await, 0);
}

// ---------------------------------------------------------------------------
// Leaving, archiving and erasing with money still owed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn someone_who_left_can_still_be_settled_and_can_still_pay() {
    let w = billed_world().await;
    w.tap(NOW, ALICE, "lv2:pln-1").await;
    assert!(
        w.labels().iter().any(|l| l.contains("QR")),
        "{:?}",
        w.labels()
    );
    let host = w.said_to(HOST);
    assert!(
        host.contains("left <b>Music</b>") && host.contains("S$5.00"),
        "{host}"
    );

    let (text, labels) = status_screen(&w, ALICE).await;
    assert!(text.contains("Music"), "{text}");
    assert!(labels.iter().any(|l| l.contains("I Paid")), "{labels:?}");
    assert!(!labels.iter().any(|l| l.contains("Leave")), "{labels:?}");
    w.tap(NOW, ALICE, "snz:pln-1").await;
    assert!(w.api.last_toast().contains("No reminders until"));

    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    assert!(w.screen().contains("(left)"), "{}", w.screen());
    w.tap(NOW, HOST, "mem:pln-1:v:20").await;
    assert!(!w.labels().iter().any(|l| l.contains("Nickname")));
    let paid = w.button("Mark Paid");
    w.tap(NOW, HOST, &paid).await;
    assert_eq!(w.balance(ALICE).await, 0);

    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    assert!(!w.screen().contains("(left)"), "{}", w.screen());
    let (text, _) = status_screen(&w, ALICE).await;
    assert!(!text.contains("Music"), "{text}");
}

#[tokio::test]
async fn an_archived_plan_stays_until_everyone_has_paid() {
    let w = billed_world().await;
    w.tap(NOW, HOST, "ed:pln-1:arch").await;
    assert!(
        w.screen().contains("<b>S$10.00</b> is still unpaid"),
        "{}",
        w.screen()
    );
    w.tap(NOW, HOST, "ed:pln-1:archok").await;

    let (_, labels) = status_screen(&w, HOST).await;
    assert!(labels[0].contains("Members"), "{labels:?}");
    assert!(!labels.iter().any(|l| l.contains("Remind")), "{labels:?}");
    let (_, labels) = status_screen(&w, ALICE).await;
    assert!(labels.iter().any(|l| l.contains("I Paid")), "{labels:?}");
    w.tap(NOW, HOST, "nav:edit").await;
    assert!(w.screen().contains("No plans yet"), "{}", w.screen());

    w.tap(NOW, HOST, "mem:pln-1:mp:20").await;
    w.tap(NOW, HOST, "mem:pln-1:cr:30").await;
    w.say(NOW, HOST, "5").await;
    assert_eq!(w.balance(ALICE).await + w.balance(BOB).await, 0);
    let (text, _) = status_screen(&w, HOST).await;
    assert!(!text.contains("Music"), "{text}");
}

#[tokio::test]
async fn forget_asks_first_and_then_tells_the_host() {
    let w = billed_world().await;
    w.say(NOW, ALICE, "/forget").await;
    assert!(
        w.screen().contains("you owe <b>S$5.00</b>"),
        "{}",
        w.screen()
    );
    let name = "SELECT COUNT(*) FROM users WHERE display_name = 'Former Member'";
    assert_eq!(w.count(name).await, 0);

    let yes = w.button("Yes, Erase");
    w.api.take();
    w.tap(NOW, ALICE, &yes).await;
    assert_eq!(w.count(name).await, 1);
    assert_eq!(w.balance(ALICE).await, 500, "the debt stays");
    let host = w.said_to(HOST);
    assert!(host.contains("erased their data and left"), "{host}");
}

// ---------------------------------------------------------------------------
// Buttons
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_double_tap_on_a_setting_does_not_undo_it() {
    let w = World::new(PlanSpec::default()).await;
    w.tap(NOW, HOST, "ed:pln-1:menu").await;
    let share = w.button("I Pay a Share: No");
    w.tap(NOW, HOST, &share).await;
    w.tap(NOW, HOST, &share).await;
    w.tap(NOW, HOST, "ed:pln-1:more").await;
    let cents = w.button("Round Up");
    w.tap(NOW, HOST, &cents).await;
    w.tap(NOW, HOST, &cents).await;
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("plan");
    assert!(plan.plan.host_participates);
    assert_eq!(plan.plan.rounding_mode, RoundingMode::FairRotation);
}

#[tokio::test]
async fn an_old_stop_button_does_not_end_something_else() {
    let w = billed_world().await;
    w.tap(NOW, HOST, "mem:pln-1:cr:20").await;
    let question = w.question();
    w.tap(NOW, HOST, "nav:cancel").await;
    w.answer(NOW, HOST, HOST, &question, "5").await;
    assert_eq!(w.balance(ALICE).await, 0);
}

#[tokio::test]
async fn a_tap_on_a_settled_payment_says_what_happened_to_it() {
    let w = billed_world().await;
    claim(&w, ALICE, NOW).await;
    let confirm = w.button("✅ Confirm");
    w.tap(NOW, ALICE, "nav:status").await;
    let undo = w.button("Undo I Paid");
    w.tap(NOW, ALICE, &undo).await;
    let card = "💸 Alice says they paid S$5.00 for Music";
    w.tap_on(NOW, HOST, HOST, card, &confirm)
        .await
        .expect("tap");
    assert!(w.screen().contains("undone by them"), "{}", w.screen());
}

#[tokio::test]
async fn nobody_has_paid_before_the_first_bill() {
    let w = World::new(PlanSpec::default()).await;
    let (text, _) = status_screen(&w, HOST).await;
    assert!(!text.contains("Everyone has paid"), "{text}");
    let w = billed_world().await;
    for uid in [ALICE, BOB] {
        w.tap(NOW, HOST, &format!("mem:pln-1:mp:{uid}")).await;
    }
    let (text, _) = status_screen(&w, HOST).await;
    assert!(text.contains("Everyone has paid"), "{text}");
}
