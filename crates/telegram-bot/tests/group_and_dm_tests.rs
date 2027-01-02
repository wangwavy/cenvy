//! People who are in the group, only in the bot's own chat, in both, or in neither.

mod common;

use common::*;

const CARA: i64 = 40;
const DAN: i64 = 50;
const NOW: &str = "2027-01-10T04:00:00Z";

/// Adds someone to the plan who has never opened a chat with the bot.
async fn add_without_dms(w: &World, uid: i64, name: &str) {
    let id = uid.to_string();
    w.repo
        .upsert_user(&id, name, None, Some(false), None, NOW)
        .await
        .expect("user");
    w.repo
        .upsert_plan_member(PLAN, &id, MemberStatus::Active, NOW)
        .await
        .expect("member");
}

async fn turn_dms_off(w: &World, uid: i64) {
    w.repo
        .set_user_dm_enabled(&uid.to_string(), false, NOW)
        .await
        .expect("dm off");
}

async fn gets_dms(w: &World, uid: i64) -> bool {
    let user = w.repo.get_user(&uid.to_string()).await.expect("user");
    user.expect("some").dm_enabled
}

/// Telegram's notice that the bot itself was added, removed, blocked or unblocked in a chat.
async fn bot_becomes(w: &World, now: &str, chat_id: i64, status: &str) {
    let chat_type = if chat_id < 0 { "supergroup" } else { "private" };
    let bot = json!({ "id": 999, "is_bot": true, "first_name": "Cenvy", "username": "TestBot" });
    w.update(
        now,
        json!({
            "update_id": w.next_query.fetch_add(1, Ordering::Relaxed),
            "my_chat_member": {
                "chat": { "id": chat_id, "type": chat_type },
                "from": { "id": ALICE, "first_name": "Alice" },
                "date": 0,
                "old_chat_member": { "status": "member", "user": bot },
                "new_chat_member": { "status": status, "user": bot },
            }
        }),
    )
    .await
    .expect("handled");
}

async fn leaves_group(w: &World, uid: i64) {
    w.set_member_in_group(uid, Ok(json!({ "status": "left" })))
        .await;
    let person = json!({ "left_chat_member": { "id": uid, "first_name": "X" } });
    w.message(NOW, uid, GROUP, person).await;
}

/// The two lines the Members screen shows for someone.
fn member_lines(screen: &str, name: &str) -> String {
    let lines: Vec<&str> = screen.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.contains(name))
        .unwrap_or_else(|| panic!("{name} is not on {screen}"));
    lines[at..(at + 2).min(lines.len())].join("\n")
}

#[tokio::test]
async fn the_host_sees_where_each_member_can_be_reached() {
    let w = World::new(PlanSpec::default()).await;
    add_without_dms(&w, CARA, "Cara").await;
    add_without_dms(&w, DAN, "Dan").await;
    add_without_dms(&w, 60, "Eve").await;
    w.set_member_in_group(BOB, Ok(json!({ "status": "left" })))
        .await;
    w.set_member_in_group(DAN, Ok(json!({ "status": "left" })))
        .await;
    let unknown = api_error(400, "Bad Request: PARTICIPANT_ID_INVALID");
    w.set_member_in_group(60, Err(unknown)).await;

    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    let screen = w.screen();
    for (name, place) in [
        ("Alice", "Group + DM"),
        ("Bob", "DM only"),
        ("Cara", "Group only"),
        ("Dan", "⚠️ Can't be reached"),
        ("Eve", "No DM"),
    ] {
        let lines = member_lines(&screen, name);
        assert!(lines.ends_with(place), "{name}: {lines}");
    }

    // What was just learned is not asked again.
    w.api.take();
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    assert_eq!(w.calls_of("getChatMember"), 0);

    w.tap(NOW, HOST, "mem:pln-1:v:50").await;
    let page = w.screen();
    assert!(page.contains("⚠️ Can't be reached"), "{page}");
    assert!(page.contains("Send them your invite"), "{page}");
    assert!(
        w.labels().iter().any(|l| l.contains("Invite")),
        "{:?}",
        w.labels()
    );
    w.tap(NOW, HOST, "mem:pln-1:v:20").await;
    assert!(w.screen().contains("Gets bills in the group and by DM."));
    assert!(
        !w.labels().iter().any(|l| l.contains("Invite")),
        "{:?}",
        w.labels()
    );
}

#[tokio::test]
async fn a_private_plan_only_talks_about_dms() {
    let w = World::new(PlanSpec {
        chat_id: HOST,
        ..PlanSpec::default()
    })
    .await;
    add_without_dms(&w, CARA, "Cara").await;
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    let screen = w.screen();
    assert!(
        member_lines(&screen, "Alice").ends_with("   DM"),
        "{screen}"
    );
    assert!(member_lines(&screen, "Cara").ends_with("Can't be reached"));
    assert!(!screen.to_lowercase().contains("group"), "{screen}");
    assert_eq!(w.calls_of("getChatMember"), 0);
}

#[tokio::test]
async fn only_the_host_sees_who_cannot_be_reached() {
    let w = billed_world().await;
    add_without_dms(&w, CARA, "Cara").await;
    w.set_member_in_group(CARA, Ok(json!({ "status": "left" })))
        .await;
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    w.tap(NOW, HOST, "nav:status").await;
    assert!(w.screen().contains("⚠️"), "{}", w.screen());
    w.tap(NOW, ALICE, "nav:status").await;
    assert!(!w.screen().contains("⚠️"), "{}", w.screen());
}

#[tokio::test]
async fn joining_by_link_from_outside_the_group_works_and_counts_once() {
    let w = World::new(PlanSpec::default()).await;
    w.set_member_in_group(DAN, Ok(json!({ "status": "left" })))
        .await;
    add_without_dms(&w, DAN, "Dan").await;
    // The host had already added them by hand, and now they open the link, twice.
    for _ in 0..2 {
        w.message(NOW, DAN, DAN, json!({ "text": "/start join_pln-1" }))
            .await;
    }
    let members = w.repo.list_plan_members(PLAN).await.expect("members");
    let dan = DAN.to_string();
    assert_eq!(members.iter().filter(|m| m.user_id == dan).count(), 1);
    assert!(gets_dms(&w, DAN).await);
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    let screen = w.screen();
    assert!(
        member_lines(&screen, "Someone").ends_with("DM only"),
        "{screen}"
    );
}

#[tokio::test]
async fn the_host_hears_once_who_got_no_bill() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    add_without_dms(&w, CARA, "Cara").await;
    add_without_dms(&w, DAN, "Dan").await;
    w.set_member_in_group(CARA, Ok(json!({ "status": "left" })))
        .await;
    w.tick("2027-01-05T02:00:00Z").await;
    let host = w.said_to(HOST);
    assert!(host.contains("I couldn't send the"), "{host}");
    assert!(host.contains("Cara") && !host.contains("Dan"), "{host}");
    assert!(host.contains("Send them your invite"), "{host}");

    w.api.take();
    for now in ["2027-01-05T02:15:00Z", "2027-01-08T02:00:00Z"] {
        w.tick(now).await;
    }
    let host = w.said_to(HOST);
    assert!(!host.contains("I couldn't send"), "{host}");

    // Once Cara opens the invite, the next reminder reaches her.
    w.message(
        "2027-01-09T02:00:00Z",
        CARA,
        CARA,
        json!({ "text": "/start join_pln-1" }),
    )
    .await;
    w.api.take();
    w.tick("2027-01-12T02:00:00Z").await;
    assert!(!w.said_to(CARA).is_empty());
}

#[tokio::test]
async fn blocking_the_bot_turns_dms_off_and_unblocking_brings_them_back() {
    let w = World::new(PlanSpec::default()).await;
    w.say(NOW, ALICE, "/start").await;
    bot_becomes(&w, NOW, ALICE, "kicked").await;
    assert!(!gets_dms(&w, ALICE).await);
    w.tap(NOW, HOST, "mem:pln-1:v:20").await;
    assert!(
        w.screen().contains("They turned my DMs off."),
        "{}",
        w.screen()
    );
    bot_becomes(&w, NOW, ALICE, "member").await;
    assert!(gets_dms(&w, ALICE).await);

    // Someone who never pressed Start has not agreed to messages.
    add_without_dms(&w, CARA, "Cara").await;
    bot_becomes(&w, NOW, CARA, "member").await;
    assert!(!gets_dms(&w, CARA).await);
}

#[tokio::test]
async fn a_host_learns_that_a_member_left_the_group() {
    let w = billed_world().await;
    leaves_group(&w, ALICE).await;
    let host = w.said_to(HOST);
    assert!(host.contains("Alice") && host.contains("left"), "{host}");
    assert!(host.contains("They still get their bills by DM."), "{host}");
    assert_eq!(
        w.balance(ALICE).await,
        500,
        "leaving does not settle anything"
    );
    assert_eq!(member_status(&w, ALICE).await, MemberStatus::Active);

    w.api.take();
    turn_dms_off(&w, BOB).await;
    leaves_group(&w, BOB).await;
    let host = w.said_to(HOST);
    assert!(host.contains("they get no bills now"), "{host}");
    assert!(w.labels().iter().any(|l| l.contains("Open Member")));

    // People with no part in any plan come and go unnoticed.
    w.api.take();
    leaves_group(&w, 777).await;
    assert!(w.api.take().is_empty());

    // The host is free to leave too. Everything still works from their own chat.
    leaves_group(&w, HOST).await;
    assert!(w.api.take().is_empty());
    w.tap(NOW, HOST, "nav:status").await;
    assert!(w.screen().contains("Music"), "{}", w.screen());
}

#[tokio::test]
async fn a_member_who_left_is_reminded_by_dm_and_not_named_in_the_group() {
    let w = billed_world().await;
    leaves_group(&w, ALICE).await;
    w.api.take();
    w.tick("2027-01-12T02:00:00Z").await;
    assert!(
        !w.said_to(ALICE).is_empty(),
        "she still owes, so she is reminded"
    );
    let group = w.said_to(GROUP);
    assert!(group.contains("Bob") && !group.contains("Alice"), "{group}");

    // Coming back counts right away.
    w.set_member_in_group(ALICE, Ok(json!({ "status": "member" })))
        .await;
    let back = json!({ "new_chat_members": [{ "id": ALICE, "first_name": "Alice" }] });
    w.message("2027-01-13T02:00:00Z", ALICE, GROUP, back).await;
    w.api.take();
    w.tick("2027-01-19T02:00:00Z").await;
    assert!(w.said_to(GROUP).contains("Alice"), "{}", w.said_to(GROUP));
}

#[tokio::test]
async fn one_message_covers_all_plans_someone_left_behind() {
    let w = billed_world().await;
    w.repo
        .create_plan(&CreatePlanInput {
            id: "pln-2".to_owned(),
            chat_id: GROUP.to_string(),
            chat_title: None,
            name: "Gym".to_owned(),
            host_user_id: HOST.to_string(),
            proxy: PayNowProxy::parse("91234567").expect("proxy"),
            total_cents: 5_000,
            cadence: Cadence::Monthly,
            anchor_day: 1,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: true,
            split_seats: None,
            reminder_days: vec![3],
            next_bill_date: date("2027-02-01"),
            now_iso: NOW.to_owned(),
        })
        .await
        .expect("plan");
    w.repo
        .upsert_plan_member("pln-2", &ALICE.to_string(), MemberStatus::Active, NOW)
        .await
        .expect("member");
    leaves_group(&w, ALICE).await;
    let host = w.api.sent_to(HOST);
    assert_eq!(host.len(), 1);
    let text = host[0]["text"].as_str().expect("text");
    assert!(text.contains("Music") && text.contains("Gym"), "{text}");
}

#[tokio::test]
async fn being_removed_from_the_group_is_told_once_and_bills_go_by_dm() {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    let day_before = "2027-01-04T02:00:00Z";
    bot_becomes(&w, day_before, GROUP, "kicked").await;
    bot_becomes(&w, day_before, GROUP, "left").await;
    assert_eq!(w.api.sent_to(HOST).len(), 1);
    assert!(
        w.said_to(HOST).contains("I can't post in"),
        "{}",
        w.said_to(HOST)
    );

    w.api.take();
    w.api.fail_when(|method, payload| {
        let refused = is_chat(payload, GROUP);
        refused.then(|| api_error(403, &format!("Forbidden: bot was kicked ({method})")))
    });
    w.tick("2027-01-05T02:00:00Z").await;
    assert_eq!(w.balance(ALICE).await, 500, "the month is still billed");
    assert!(
        !w.said_to(ALICE).is_empty(),
        "and Alice has DMs, so she gets it"
    );
    assert!(!w.said_to(HOST).contains("I can't post in"), "told already");

    // Back in the group: it says so, and the bill that waited is posted.
    w.api.fail_when(|_, _| None);
    w.api.take();
    let now = "2027-01-06T02:00:00Z";
    bot_becomes(&w, now, GROUP, "member").await;
    let added = json!({
        "new_chat_members": [
            { "id": 999, "is_bot": true, "first_name": "Cenvy", "username": "TestBot" }
        ]
    });
    w.message(now, HOST, GROUP, added).await;
    assert!(w.said_to(GROUP).contains("your plans are still here"));
    w.api.take();
    w.tick("2027-01-06T12:00:00Z").await;
    assert!(w.said_to(GROUP).contains("Music"), "{}", w.said_to(GROUP));

    // If it happens again, the host hears about it again.
    w.api.take();
    bot_becomes(&w, "2027-01-07T02:00:00Z", GROUP, "kicked").await;
    assert_eq!(w.api.sent_to(HOST).len(), 1);
}

#[tokio::test]
async fn a_new_group_is_greeted_with_one_clear_step() {
    let w = World::new(PlanSpec {
        chat_id: HOST,
        ..PlanSpec::default()
    })
    .await;
    bot_becomes(&w, NOW, GROUP, "member").await;
    assert!(
        w.api.take().is_empty(),
        "the join notice brings the greeting"
    );
    let added = json!({
        "new_chat_members": [
            { "id": 999, "is_bot": true, "first_name": "Cenvy", "username": "testbot" },
            { "id": 777, "first_name": "New Friend" }
        ]
    });
    w.message(NOW, ALICE, GROUP, added).await;
    assert_eq!(w.api.sent_to(GROUP).len(), 1);
    assert_eq!(w.labels(), ["➕ New Plan"]);

    // Another bot joining is not this one.
    w.api.take();
    let other = json!({
        "new_chat_members": [
            { "id": 5, "is_bot": true, "first_name": "Other", "username": "OtherBot" }
        ]
    });
    w.message(NOW, ALICE, GROUP, other).await;
    assert!(w.api.take().is_empty());
}

#[tokio::test]
async fn a_charge_by_hand_is_told_to_the_member_or_the_host_is_asked_to() {
    let w = World::new(PlanSpec::default()).await;
    w.charge_extra(NOW, ALICE).await;
    assert_eq!(w.balance(ALICE).await, 500);
    let alice = w.said_to(ALICE);
    assert!(alice.contains("Music") && alice.contains("5.00"), "{alice}");

    turn_dms_off(&w, BOB).await;
    w.api.take();
    w.charge_extra(NOW, BOB).await;
    assert_eq!(w.balance(BOB).await, 500);
    assert!(w.said_to(BOB).is_empty());
    let calls = w.api.take();
    let all = calls.iter().map(|(_, p)| p.to_string()).collect::<String>();
    assert!(all.contains("They have no DMs, so let them know."), "{all}");
}

#[tokio::test]
async fn a_claim_sent_from_a_dm_can_be_confirmed_in_the_group() {
    let w = billed_world().await;
    claim(&w, ALICE, NOW).await;
    let first = w.button("Confirm");
    w.tap_on(NOW, HOST, GROUP, "", &first).await.expect("tap");
    let confirm = w.button("Yes");
    w.tap_on(NOW, HOST, GROUP, "", &confirm).await.expect("tap");
    assert_eq!(w.balance(ALICE).await, 0);
    // A late tap on the copy in the host's own chat changes nothing more.
    w.tap(NOW, HOST, &confirm).await;
    assert_eq!(w.balance(ALICE).await, 0);
}

#[tokio::test]
async fn two_people_on_the_same_button_each_pay_their_own_share() {
    let w = billed_world().await;
    for uid in [ALICE, BOB] {
        w.tap_on(NOW, uid, GROUP, "", "paid:pln-1")
            .await
            .expect("tap");
    }
    assert_eq!(w.count("SELECT COUNT(*) FROM payment_claims").await, 2);
    // Someone from the group who is not in the plan has nothing to pay.
    w.tap_on(NOW, 777, GROUP, "", "paid:pln-1")
        .await
        .expect("tap");
    assert_eq!(w.count("SELECT COUNT(*) FROM payment_claims").await, 2);
}

#[tokio::test]
async fn in_their_own_chat_members_see_only_their_own_balance() {
    let w = billed_world().await;
    claim(&w, BOB, NOW).await;
    w.api.take();
    w.say(NOW, ALICE, "/status").await;
    let own = w.screen();
    assert!(own.contains("Music") && own.contains("5.00"), "{own}");
    assert!(!own.contains("id=30"), "{own}");
    w.tap(NOW, ALICE, "hist:pln-1").await;
    assert!(!w.screen().contains("claimed"), "{}", w.screen());

    // The group and the host still see everyone.
    w.tap_on(NOW, ALICE, GROUP, "", "nav:status")
        .await
        .expect("tap");
    assert!(w.screen().contains("id=30"), "{}", w.screen());
    w.tap(NOW, HOST, "hist:pln-1").await;
    assert!(w.screen().contains("claimed"), "{}", w.screen());
}
