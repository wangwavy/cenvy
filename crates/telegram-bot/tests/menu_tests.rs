//! Finding the way around: what each person sees, and where each screen leads.

mod common;

use common::*;

const NOW: &str = "2027-01-10T04:00:00Z";
/// In the group, but not in any plan.
const CAROL: i64 = 40;

async fn group_status(w: &World, user: i64) -> Vec<String> {
    w.tap_on(NOW, user, GROUP, "", "nav:status")
        .await
        .expect("tap");
    w.labels()
}

async fn tap_card(w: &World, user: i64, text: &str, data: &str) {
    w.tap_under(NOW, user, GROUP, 88, text, data)
        .await
        .expect("tap");
}

#[tokio::test]
async fn someone_who_has_not_joined_can_join_from_the_balances() {
    let w = billed_world().await;
    let labels = group_status(&w, CAROL).await;
    assert!(labels.contains(&"🙋 Join Plan".to_owned()), "{labels:?}");
    assert!(
        !labels.iter().any(|l| l.contains("I Paid")),
        "they owe nothing: {labels:?}"
    );
    let join = w.button("Join Plan");
    w.tap_on(NOW, CAROL, GROUP, "", &join).await.expect("tap");
    let labels = group_status(&w, CAROL).await;
    assert!(
        labels.iter().any(|l| l.contains("Leave Plan")),
        "{labels:?}"
    );
    assert!(!labels.iter().any(|l| l.contains("Join")), "{labels:?}");
}

#[tokio::test]
async fn joining_from_the_card_shows_on_it_and_tells_the_host() {
    let w = World::new(PlanSpec::default()).await;
    let card = "✅ Music — S$10.00 (Monthly)\n\nTap Join Plan below, or share with friends outside this group.";
    tap_card(&w, CAROL, card, "join:pln-1").await;
    let edits = w.calls_to("editMessageText");
    let text = edits[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("Joined: Alice, Bob, Tapper"), "{text}");
    assert_eq!(edits[0]["message_id"], 88);
    assert!(w.said_to(HOST).contains("joined <b>Music</b>"));

    // Any other message of the bot stays as it is, and a second tap says nothing new.
    w.api.take();
    tap_card(&w, CAROL, card, "join:pln-1").await;
    tap_card(&w, 41, "Music · Jan 2027", "join:pln-1").await;
    assert_eq!(w.calls_of("editMessageText"), 0);
    assert_eq!(w.api.sent_to(HOST).len(), 1, "only about the new person");
}

#[tokio::test]
async fn a_new_member_hears_their_own_share() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, CAROL, "/start join_pln-1").await;
    let welcome = w.said_to(CAROL);
    assert!(
        welcome.contains("Your share: <b>S$3.34</b>, monthly. It changes"),
        "{welcome}"
    );
    assert!(welcome.contains("Next bill: 5 Feb 2027"), "{welcome}");
    w.button("Leave Plan");
}

#[tokio::test]
async fn start_opens_the_plan_of_someone_who_is_in_one() {
    let w = World::new(PlanSpec::default()).await;
    w.repo
        .set_user_dm_enabled(&BOB.to_string(), false, NOW)
        .await
        .expect("dms off");
    w.say(NOW, BOB, "/start").await;
    let said = w.said_to(BOB);
    assert!(said.contains("come here from now on"), "{said}");
    assert!(w.screen().contains("<b>Music</b>"), "{}", w.screen());
    w.api.take();
    w.say(NOW, BOB, "/start").await;
    assert_eq!(w.api.sent_to(BOB).len(), 1, "said once");

    w.say(NOW, CAROL, "/start").await;
    assert!(w.screen().contains("Split shared bills"), "{}", w.screen());
}

#[tokio::test]
async fn adding_someone_who_never_opened_the_bot_offers_their_invite() {
    let w = World::new(PlanSpec {
        chat_id: HOST,
        ..PlanSpec::default()
    })
    .await;
    w.tap(NOW, HOST, "mem:pln-1:add:0").await;
    let request = w.question().1["reply_markup"]["keyboard"][0][0]["request_users"]["request_id"]
        .as_i64()
        .expect("request");
    let picked = json!({ "users_shared": {
        "request_id": request, "users": [{ "user_id": CAROL, "first_name": "Carol" }] } });
    w.message(NOW, HOST, HOST, picked).await;
    assert!(
        w.screen().contains("can't send bills to <b>Carol</b>"),
        "{}",
        w.screen()
    );
    assert!(w.labels().iter().any(|l| l.contains("Copy Invite")));

    // Alice has DMs, so there is nothing to warn about.
    w.api.take();
    w.say(NOW, HOST, "/addmember @alice_sg").await;
    assert!(!w.said_to(HOST).contains("can't send bills"));
}

#[tokio::test]
async fn addmember_asks_which_plan_with_buttons() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Films 22.98").await;
    w.say(NOW, HOST, "5").await;
    w.tap(NOW, HOST, &w.button("Create Plan")).await;
    w.say(NOW, HOST, "/addmember").await;
    assert_eq!(w.labels().len(), 2, "{:?}", w.labels());
    w.tap(NOW, HOST, &w.button("Films")).await;
    let question = w.question().1.to_string();
    assert!(question.contains("Films"), "{question}");
}

#[tokio::test]
async fn a_payment_recorded_by_mistake_can_be_taken_back() {
    for by_hand in [true, false] {
        let w = billed_world().await;
        if by_hand {
            w.tap(NOW, HOST, "mem:pln-1:cr:20").await;
            w.say(NOW, HOST, "5").await;
            w.tap(NOW, HOST, "mem:pln-1:v:20").await;
        } else {
            w.tap(NOW, HOST, "mem:pln-1:mp:20").await;
        }
        assert_eq!(w.balance(ALICE).await, 0);
        let undo = w.button("Undo Payment (S$5.00)");
        w.api.take();
        w.tap(NOW, HOST, &undo).await;
        w.tap(NOW, HOST, &undo).await;
        assert_eq!(w.balance(ALICE).await, 500, "a double tap counts once");
        let told = w.api.sent_to(ALICE);
        assert_eq!(told.len(), 1);
        let text = told[0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("took back") && text.contains("owes <b>S$5.00</b>"),
            "{text}"
        );
        assert!(!w.labels().iter().any(|l| l.contains("Undo")));
        w.tap(NOW, ALICE, &undo).await;
        assert_eq!(w.balance(ALICE).await, 500, "only the host can");
    }

    // A payment from long ago is not a slip of the finger.
    let w = billed_world().await;
    w.tap(NOW, HOST, "mem:pln-1:mp:20").await;
    w.tap("2027-01-12T04:00:00Z", HOST, "mem:pln-1:v:20").await;
    assert!(!w.labels().iter().any(|l| l.contains("Undo")));
}

#[tokio::test]
async fn nobody_is_left_without_a_next_step() {
    let w = billed_world().await;
    claim(&w, ALICE, NOW).await;
    claim(&w, BOB, "2027-01-10T04:01:00Z").await;
    w.tap(NOW, HOST, "pnd:pln-1").await;
    w.tap(NOW, HOST, &w.button("(S$5.00)")).await;
    w.tap(NOW, HOST, &w.button("Yes, I Got It")).await;
    assert_eq!(edited_labels(&w, HOST), ["⏳ Payments to Confirm (1)"]);
    w.tap(NOW, BOB, "nav:status").await;
    w.tap(NOW, BOB, &w.button("Undo I Paid")).await;
    assert_eq!(edited_labels(&w, BOB), ["📂 Open Plan"]);
    w.say(NOW, BOB, "/cancel").await;
    assert_eq!(w.labels(), ["📊 My Plans"]);
}

/// The buttons of the newest message that was edited for someone.
fn edited_labels(w: &World, user: i64) -> Vec<String> {
    let edits = w.calls_to("editMessageText");
    let rows = edits
        .iter()
        .rev()
        .filter(|edit| is_chat(edit, user))
        .find_map(|edit| edit["reply_markup"]["inline_keyboard"].as_array());
    rows.expect("buttons")
        .iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|button| button["text"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn a_new_price_leaves_the_old_bill_alone() {
    let w = billed_world().await;
    w.tap(NOW, HOST, "ed:pln-1:price").await;
    w.say(NOW, HOST, "20").await;
    assert!(
        w.screen().contains("Bills already sent stay"),
        "{}",
        w.screen()
    );
    w.api.take();
    w.tap(NOW, HOST, "mem:pln-1:mp:20").await;
    let edits = w.calls_to("editMessageText");
    let card = edits.iter().find(|edit| is_chat(edit, GROUP));
    let text = card.expect("billing card")["text"].to_string();
    assert!(text.contains("Total: <b>S$10.00</b>"), "{text}");
}

#[tokio::test]
async fn a_plan_that_stopped_shows_no_next_bill() {
    let w = billed_world().await;
    w.tap(NOW, HOST, "ed:pln-1:pause").await;
    assert!(
        w.screen().contains("No bills while it's paused"),
        "{}",
        w.screen()
    );
    w.tap(NOW, HOST, &w.button("Resume Plan")).await;
    assert!(w.screen().contains("Next bill: 5 Feb 2027"));
    w.tap(NOW, HOST, "ed:pln-1:arch").await;
    assert!(w.screen().contains("can't undo this"), "{}", w.screen());
    w.tap(NOW, HOST, &w.button("Yes, Archive")).await;
    w.tap(NOW, ALICE, "nav:status").await;
    assert!(w.screen().contains("No more bills"), "{}", w.screen());
}

#[tokio::test]
async fn erasing_is_only_offered_when_it_can_be_done() {
    let w = World::new(PlanSpec::default()).await;
    for chat in [HOST, GROUP] {
        w.message(NOW, HOST, chat, json!({ "text": "/forget" }))
            .await;
        assert!(w.screen().contains("<b>Music</b>"), "{}", w.screen());
        assert_eq!(w.labels(), ["⚙️ Manage"]);
    }
    // The plan is in another chat, so its name stays there.
    w.message(NOW, HOST, -100_777, json!({ "text": "/forget" }))
        .await;
    assert!(!w.screen().contains("Music"), "{}", w.screen());
    w.say(NOW, ALICE, "/forget").await;
    assert!(w.labels().iter().any(|l| l.contains("Yes, Erase")));
}

#[tokio::test]
async fn members_can_read_their_own_history() {
    let w = billed_world().await;
    w.tap(NOW, ALICE, "nav:status").await;
    w.tap(NOW, ALICE, &w.button("Activity")).await;
    assert!(w.screen().contains("Recent Activity"), "{}", w.screen());
    w.tap(NOW, ALICE, &w.button("Back")).await;
    assert!(w.labels().iter().any(|l| l.contains("Leave Plan")));
}
