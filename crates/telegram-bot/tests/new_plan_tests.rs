//! Setting up a plan, and bringing one from a private chat to a group.

mod common;

use common::*;
use storage::PlanRecord;

const NOW: &str = "2027-01-10T04:00:00Z";
/// Someone who has never used the bot, so no PayNow details are saved for them.
const NEW: i64 = 900;

async fn plans_of(w: &World, host: i64) -> Vec<PlanRecord> {
    let mut plans = w
        .repo
        .list_plans_for_user(&host.to_string())
        .await
        .expect("plans");
    plans.retain(|p| p.plan.host_user_id == host.to_string());
    plans
}

/// Starts a setup in the group and answers the questions up to the screen to check.
async fn group_setup(w: &World, user: i64, name: &str, day: &str) {
    let text = json!({
        "text": "/newplan",
        "chat": { "id": GROUP, "type": "supergroup", "title": "Flatmates" },
    });
    w.message(NOW, user, GROUP, text).await;
    w.answer(NOW, user, GROUP, &w.question(), name).await;
    w.answer(NOW, user, GROUP, &w.question(), day).await;
}

async fn tap_in_group(w: &World, user: i64, label: &str) {
    let data = w.button(label);
    w.tap_on(NOW, user, GROUP, "", &data).await.expect("tap");
}

fn nobody_saw(w: &World, secret: &str) {
    let calls = w.api.calls.lock().expect("lock");
    for (method, payload) in calls.iter() {
        assert!(!payload.to_string().contains(secret), "{method}: {payload}");
    }
}

#[tokio::test]
async fn a_first_plan_takes_three_answers_and_one_tap() {
    let w = World::new(PlanSpec::default()).await;
    group_setup(&w, NEW, "Netflix & Chill 25.98", "15").await;
    let check = w.screen();
    assert!(check.contains("<b>3/3</b>"), "{check}");
    assert!(
        check.contains("Netflix &amp; Chill") && check.contains("25.98"),
        "{check}"
    );
    assert!(check.contains("monthly"), "{check}");
    assert!(
        check.contains("Split between you and everyone who joins"),
        "{check}"
    );

    tap_in_group(&w, NEW, "Looks Good").await;
    let question = w.question();
    assert!(
        question.1["text"]
            .as_str()
            .is_some_and(|t| t.contains("PayNow"))
    );
    assert_eq!(question.1["reply_markup"]["selective"], json!(true));
    w.api.take();
    w.answer(NOW, NEW, GROUP, &question, "98765432").await;

    assert_eq!(w.calls_of("deleteMessage"), 1);
    nobody_saw(&w, "98765432");
    assert_eq!(w.count("SELECT COUNT(*) FROM setup_sessions").await, 0);
    let card = w.api.sent_to(GROUP).pop().expect("card");
    assert_eq!(card["ephemeral"], Value::Null, "everyone must see the card");
    assert!(w.labels().iter().any(|l| l.contains("Join Plan")));
    assert!(w.labels().iter().any(|l| l.contains("Get DMs")));

    let plans = plans_of(&w, NEW).await;
    assert_eq!(plans.len(), 1);
    let plan = &plans[0].plan;
    assert_eq!(plan.name, "Netflix & Chill");
    assert_eq!(plan.total_cents, 2_598);
    assert_eq!(plan.cadence, Cadence::Monthly);
    assert_eq!(plan.anchor_day, 15);
    assert_eq!(plan.next_bill_date.to_string(), "2027-01-15");
    assert!(plan.host_participates);
    assert_eq!(plan.split_seats, None);
    assert_eq!(plan.rounding_mode, RoundingMode::HostSafeCeil);
    assert_eq!(plan.reminder_days, vec![3, 7, 14]);
    assert_eq!(plans[0].chat_title.as_deref(), Some("Flatmates"));
    assert_eq!(plans[0].paynow_proxy_mask, "+65 **** 5432");
    let proxy = w.repo.get_decrypted_plan_proxy(&plan.id).await;
    assert_eq!(proxy.expect("proxy").expect("some").value(), "+6598765432");
    let members = w.repo.list_plan_members(&plan.id).await.expect("members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, NEW.to_string());
}

#[tokio::test]
async fn the_next_plan_needs_no_paynow_details_again() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Cloud Storage 9.90").await;
    w.say(NOW, HOST, "5").await;
    let check = w.screen();
    assert!(
        check.contains("Friends pay to <code>+65 **** 4567</code>"),
        "{check}"
    );

    let create = w.button("Create Plan");
    w.tap(NOW, HOST, &create).await;
    // A second tap that was already on its way.
    w.tap(NOW, HOST, &create).await;
    let plans = plans_of(&w, HOST).await;
    assert_eq!(plans.len(), 2);
    let new = plans.iter().find(|p| p.plan.id != PLAN).expect("new plan");
    assert_eq!(new.plan.chat_id, HOST.to_string());
    let proxy = w.repo.get_decrypted_plan_proxy(&new.plan.id).await;
    assert_eq!(proxy.expect("proxy").expect("some").value(), "+6591234567");
}

#[tokio::test]
async fn another_paynow_can_be_used_for_one_plan() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Cloud Storage 9.90").await;
    w.say(NOW, HOST, "5").await;
    w.tap(NOW, HOST, &w.button("Other PayNow")).await;
    w.say(NOW, HOST, "87654321").await;
    let plans = plans_of(&w, HOST).await;
    let new = plans.iter().find(|p| p.plan.id != PLAN).expect("new plan");
    assert_eq!(new.paynow_proxy_mask, "+65 **** 4321");
    let old = plans.iter().find(|p| p.plan.id == PLAN).expect("old plan");
    assert_eq!(old.paynow_proxy_mask, "+65 **** 4567");
}

#[tokio::test]
async fn a_price_that_is_missing_or_wrong_is_asked_for() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, NEW, "/newplan").await;
    w.say(NOW, NEW, "Shared Fibre").await;
    assert!(
        w.screen()
            .contains("How much is the whole <b>Shared Fibre</b> bill")
    );
    w.say(NOW, NEW, "a lot").await;
    assert!(w.screen().contains("I need the price"));
    w.say(NOW, NEW, "S$45").await;
    assert!(w.screen().contains("<b>2/3</b>"));
    for bad in ["0", "32", "first", "5 6", "5x"] {
        w.say(NOW, NEW, bad).await;
        assert!(
            w.screen().contains("<code>1</code> to <code>31</code>"),
            "{bad}"
        );
    }
    w.say(NOW, NEW, "31").await;
    let check = w.screen();
    assert!(
        check.contains("45.00") && check.contains("31 Jan"),
        "{check}"
    );
}

#[tokio::test]
async fn every_choice_on_the_last_screen_is_kept() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Insurance 1,200").await;
    w.say(NOW, HOST, "20").await;
    for _ in 0..3 {
        w.tap(NOW, HOST, &w.button("🔁")).await;
    }
    assert!(w.screen().contains("yearly"), "{}", w.screen());
    w.tap(NOW, HOST, &w.button("I Pay a Share: Yes")).await;
    assert!(w.screen().contains("You only collect"));
    w.tap(NOW, HOST, &w.button("Split:")).await;
    w.tap(NOW, HOST, "st:seats:back").await;
    assert!(w.labels().contains(&"👥 Split: Whoever Joins".to_owned()));
    w.tap(NOW, HOST, "st:seats:4").await;
    assert!(w.screen().contains("Split 4 ways"));
    w.tap(NOW, HOST, &w.button("Create Plan")).await;

    let plans = plans_of(&w, HOST).await;
    let plan = &plans.iter().find(|p| p.plan.id != PLAN).expect("new").plan;
    assert_eq!(plan.cadence, Cadence::Yearly);
    assert_eq!(plan.split_seats, Some(4));
    assert!(!plan.host_participates);
    let members = w.repo.list_plan_members(&plan.id).await.expect("members");
    assert!(members.is_empty(), "a host who only collects has no share");
}

#[tokio::test]
async fn a_number_in_a_name_is_not_taken_as_the_price() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Office 365").await;
    assert!(w.screen().contains("<b>Office 365</b>"), "{}", w.screen());
    w.say(NOW, HOST, "$12.98/month").await;
    w.say(NOW, HOST, "5th").await;
    let check = w.screen();
    assert!(
        check.contains("Office 365") && check.contains("S$12.98"),
        "{check}"
    );

    // Here the number turns out to be the price, so it leaves the name.
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Films 22").await;
    w.say(NOW, HOST, "22").await;
    assert!(
        w.screen().contains("is <b>Films</b> billed"),
        "{}",
        w.screen()
    );
}

#[tokio::test]
async fn every_answer_can_be_changed_on_the_last_screen() {
    let w = World::new(PlanSpec::default()).await;
    group_setup(&w, HOST, "Musik 9.00", "1").await;
    for (label, answer) in [
        ("Name", "Music Duo"),
        ("S$9.00", "S$1,012.50"),
        ("Day 1", "15"),
    ] {
        tap_in_group(&w, HOST, label).await;
        let question = w.question();
        let asked = question.1["text"].as_str().unwrap_or_default();
        assert!(
            asked.contains("tg://user?id=10") && !asked.contains("/3"),
            "{asked}"
        );
        w.answer(NOW, HOST, GROUP, &question, answer).await;
    }
    tap_in_group(&w, HOST, "Create Plan").await;
    let plans = plans_of(&w, HOST).await;
    let new = &plans.iter().find(|p| p.plan.id != PLAN).expect("new").plan;
    assert_eq!(
        (new.name.as_str(), new.total_cents, new.anchor_day),
        ("Music Duo", 101_250, 15)
    );
}

#[tokio::test]
async fn an_old_screen_never_makes_or_stops_the_newer_plan() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Films 22.98").await;
    w.say(NOW, HOST, "5").await;
    let create = w.button("Create Plan");
    let old = w.message_with(&create).expect("screen");
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Rent 1,500").await;
    w.say(NOW, HOST, "5").await;
    for data in [
        create.as_str(),
        "st:go:stop",
        "st:cad:yearly",
        "st:ask:name",
    ] {
        w.tap_under(NOW, HOST, HOST, old, "", data)
            .await
            .expect("tap");
        assert!(w.api.last_toast().contains("older message"), "{data}");
    }
    assert_eq!(plans_of(&w, HOST).await.len(), 1);
    w.tap(NOW, HOST, &create).await;
    let plans = plans_of(&w, HOST).await;
    let new = &plans.iter().find(|p| p.plan.id != PLAN).expect("new").plan;
    assert_eq!((new.name.as_str(), new.cadence), ("Rent", Cadence::Monthly));
}

#[tokio::test]
async fn stop_ends_the_setup_and_leads_on() {
    let w = World::new(PlanSpec::default()).await;
    group_setup(&w, HOST, "Films 22.98", "5").await;
    let create = w.button("Create Plan");
    tap_in_group(&w, HOST, "Stop").await;
    assert!(w.screen().contains("No plan was made"), "{}", w.screen());
    assert_eq!(w.labels(), ["📊 My Plans"]);
    w.tap_on(NOW, HOST, GROUP, "", &create).await.expect("tap");
    assert!(w.api.last_toast().contains("setup is over"));
    assert_eq!(plans_of(&w, HOST).await.len(), 1);
}

#[tokio::test]
async fn a_yearly_plan_starts_in_its_own_month() {
    for (day, label, month, next) in [
        ("20", "🔁 Yearly", "Aug 2027", "2027-08-20"),
        ("5", "🔁 Yearly", "Jan 2028", "2028-01-05"),
        ("31", "🔁 Quarterly", "Feb 2027", "2027-02-28"),
    ] {
        let w = World::new(PlanSpec::default()).await;
        w.say(NOW, HOST, "/newplan").await;
        w.say(NOW, HOST, "Insurance 1,200").await;
        w.say(NOW, HOST, day).await;
        while !w.labels().iter().any(|l| l.contains(label)) {
            w.tap(NOW, HOST, &w.button("🔁")).await;
        }
        w.tap(NOW, HOST, &w.button("First Bill")).await;
        w.tap(NOW, HOST, &w.button(month)).await;
        let year = month.trim_start_matches(|ch: char| !ch.is_ascii_digit());
        assert!(w.screen().contains(year), "{}", w.screen());
        w.tap(NOW, HOST, &w.button("Create Plan")).await;
        let plans = plans_of(&w, HOST).await;
        let new = &plans.iter().find(|p| p.plan.id != PLAN).expect("new").plan;
        assert_eq!(new.next_bill_date.to_string(), next, "{label} {month}");
    }

    // The month can be typed with the day, too.
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, HOST, "/newplan").await;
    w.say(NOW, HOST, "Insurance 1,200").await;
    w.say(NOW, HOST, "5 August").await;
    assert!(
        w.screen().contains("First bill: 5 Feb 2027"),
        "{}",
        w.screen()
    );
    for _ in 0..3 {
        w.tap(NOW, HOST, &w.button("🔁")).await;
    }
    assert!(
        w.screen().contains("First bill: 5 Aug 2027"),
        "{}",
        w.screen()
    );
}

#[tokio::test]
async fn wrong_paynow_details_are_deleted_and_never_saved() {
    let w = World::new(PlanSpec::default()).await;
    group_setup(&w, NEW, "iCloud+ 13.98", "8").await;
    tap_in_group(&w, NEW, "Looks Good").await;
    w.api.take();
    w.answer(NOW, NEW, GROUP, &(0, json!({})), "ignored").await;
    assert_eq!(w.calls_of("deleteMessage"), 0, "that was not an answer");

    // The prompt above was taken out of the record, so ask for it again.
    let w = World::new(PlanSpec::default()).await;
    group_setup(&w, NEW, "iCloud+ 13.98", "8").await;
    tap_in_group(&w, NEW, "Looks Good").await;
    w.answer(NOW, NEW, GROUP, &w.question(), "12345678").await;
    assert_eq!(w.calls_of("deleteMessage"), 1);
    assert!(w.screen().contains("enter a valid SG mobile"));
    let saved = "SELECT COUNT(*) FROM setup_sessions WHERE state_json LIKE '%12345678%'";
    assert_eq!(w.count(saved).await, 0);
    assert!(plans_of(&w, NEW).await.is_empty());

    // If the bot may not delete it, the person has to.
    w.api.fail_when(|method, _| {
        (method == "deleteMessage").then(|| api_error(400, "Bad Request: message can't be deleted"))
    });
    w.answer(NOW, NEW, GROUP, &w.question(), "81234567").await;
    assert!(
        w.screen().contains("please delete your message"),
        "{}",
        w.screen()
    );
    nobody_saw(&w, "81234567");
    assert_eq!(plans_of(&w, NEW).await.len(), 1);
}

#[tokio::test]
async fn nobody_else_can_finish_or_change_a_setup() {
    let w = World::new(PlanSpec::default()).await;
    group_setup(&w, HOST, "Gym $50", "1").await;
    for label in ["🔁", "Create Plan", "Name", "Stop"] {
        tap_in_group(&w, ALICE, label).await;
    }
    assert!(plans_of(&w, ALICE).await.is_empty());
    assert_eq!(plans_of(&w, HOST).await.len(), 1);
    tap_in_group(&w, HOST, "Create Plan").await;
    assert_eq!(plans_of(&w, HOST).await.len(), 2);
}

#[tokio::test]
async fn a_setup_begun_before_an_update_starts_again() {
    let w = World::new(PlanSpec::default()).await;
    let old = r#"{"step":"HostSeat","name":"Gym","total_cents":5000,"prompt_message_id":7}"#;
    w.sql(
        "INSERT INTO setup_sessions (key, flow, state_json, expires_at) VALUES (?, 'newplan', ?, '2027-01-10T05:00:00Z')",
        &["10:10", old],
    )
    .await;
    w.tap(NOW, HOST, "st:rnd:ceil").await;
    assert!(
        w.api.last_toast().contains("setup is over"),
        "{}",
        w.api.last_toast()
    );
    w.say(NOW, HOST, "yes").await;
    assert!(w.screen().contains("nothing was saved"), "{}", w.screen());
    assert_eq!(w.count("SELECT COUNT(*) FROM setup_sessions").await, 0);
}

#[tokio::test]
async fn adding_the_bot_from_its_own_button_starts_the_setup() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, NEW, "/start").await;
    let calls = w.api.take();
    let start = calls
        .iter()
        .find(|(m, _)| m == "sendMessage")
        .map(|(_, p)| p.to_string())
        .expect("start");
    assert!(
        start.contains("https://t.me/TestBot?startgroup=new"),
        "{start}"
    );
    w.message(NOW, NEW, GROUP, json!({ "text": "/start@TestBot new" }))
        .await;
    let question = w.question();
    assert!(
        question.1["text"]
            .as_str()
            .is_some_and(|t| t.contains("<b>1/3</b>"))
    );
}

#[tokio::test]
async fn a_private_plan_moves_to_a_group_with_everything_it_has() {
    let w = World::new(PlanSpec {
        chat_id: HOST,
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tick("2027-01-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 500);
    w.tap(NOW, HOST, "ed:pln-1:more").await;
    let calls = w.api.take();
    let menu = calls.iter().map(|(_, p)| p.to_string()).collect::<String>();
    assert!(
        menu.contains("https://t.me/TestBot?startgroup=move_pln-1"),
        "{menu}"
    );

    let chosen = json!({
        "text": "/start@TestBot move_pln-1",
        "chat": { "id": GROUP, "type": "supergroup", "title": "Flatmates" },
    });
    w.message(NOW, ALICE, GROUP, chosen.clone()).await;
    assert!(
        w.screen().contains("Only the plan's host"),
        "{}",
        w.screen()
    );
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("some");
    assert_eq!(plan.plan.chat_id, HOST.to_string());

    w.message(NOW, HOST, GROUP, chosen.clone()).await;
    let yes = json!({
        "update_id": 1,
        "callback_query": {
            "id": "cq",
            "from": { "id": HOST, "first_name": "Host" },
            "message": {
                "message_id": 5,
                "chat": { "id": GROUP, "type": "supergroup", "title": "Flatmates" },
            },
            "data": w.button("Yes, Use It Here"),
        }
    });
    w.update(NOW, yes).await.expect("tap");
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("some");
    assert_eq!(plan.plan.chat_id, GROUP.to_string());
    assert_eq!(plan.chat_title.as_deref(), Some("Flatmates"));
    assert_eq!(plan.plan.next_bill_date.to_string(), "2027-02-05");
    let proxy = w.repo.get_decrypted_plan_proxy(PLAN).await.expect("proxy");
    assert_eq!(proxy.expect("some").value(), "+6591234567");
    assert_eq!(w.balance(ALICE).await, 500);
    assert!(w.labels().iter().any(|l| l.contains("Join Plan")));
    w.tap(NOW, HOST, "hist:pln-1").await;
    assert!(w.screen().contains("Moved to Flatmates"), "{}", w.screen());

    // Telegram sends the command again if they pick the same group twice.
    w.message(NOW, HOST, GROUP, chosen).await;
    let moves = w.activity().await;
    assert_eq!(
        moves.iter().filter(|(event, _)| event == "moved").count(),
        1
    );

    w.api.take();
    w.tick("2027-02-05T02:00:00Z").await;
    assert_eq!(
        w.api.sent_to(GROUP).len(),
        1,
        "the next bill goes to the group"
    );
    assert_eq!(w.balance(ALICE).await, 1_000);
}

#[tokio::test]
async fn a_bill_still_waiting_when_the_plan_moves_names_nobody_else() {
    let w = World::new(PlanSpec {
        chat_id: HOST,
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    // Nothing can be sent, so every private bill waits.
    w.api
        .fail_when(|m, _| (m == "sendMessage").then(|| api_error(500, "Internal Server Error")));
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.fail_when(|_, _| None);
    w.tap_on("2027-01-05T02:05:00Z", HOST, GROUP, "", "mvh:pln-1")
        .await
        .expect("tap");
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("some");
    assert_eq!(plan.plan.chat_id, GROUP.to_string());
    w.api.take();
    w.tick("2027-01-05T03:00:00Z").await;
    assert!(
        !w.said_to(ALICE).is_empty(),
        "Alice still gets her own bill"
    );
    assert!(!w.said_to(BOB).is_empty(), "Bob still gets his own bill");
    let group = w.said_to(GROUP);
    assert!(!group.contains("You owe"), "{group}");
}
