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
    assert!(labels.iter().any(|l| l.contains("More")), "{labels:?}");
    assert!(!labels.iter().any(|l| l.contains("Join")), "{labels:?}");
    w.tap_on(NOW, CAROL, GROUP, "", &w.button("More"))
        .await
        .expect("more");
    assert!(
        w.labels().iter().any(|l| l.contains("Leave Plan")),
        "{:?}",
        w.labels()
    );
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
    assert!(said.contains("Welcome back to Cenvy"), "{said}");
    assert!(said.contains("come here from now on"), "{said}");
    assert!(said.contains("1 plan"), "{said}");
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["📊 My Plans".to_owned(), "➕ New Plan".to_owned()],
            vec!["👥 Add to Group".to_owned(), "❓ Help".to_owned()],
        ]
    );
    w.api.take();
    w.say(NOW, BOB, "/start").await;
    let again = w.said_to(BOB);
    assert_eq!(w.api.sent_to(BOB).len(), 1, "single welcome message");
    assert!(again.contains("Welcome back to Cenvy"), "{again}");
    assert!(!again.contains("come here from now on"), "{again}");

    w.say(NOW, CAROL, "/start").await;
    assert!(w.screen().contains("Split shared bills"), "{}", w.screen());
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["➕ New Plan".to_owned(), "👥 Add to Group".to_owned()],
            vec!["❓ Help".to_owned()],
        ]
    );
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
        } else {
            w.tap(NOW, HOST, "mem:pln-1:mp:20").await;
        }
        w.tap(NOW, HOST, "mem:pln-1:bal:20").await;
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
    w.tap(NOW, ALICE, &w.button("More")).await;
    w.tap(NOW, ALICE, &w.button("Activity")).await;
    assert!(w.screen().contains("Recent Activity"), "{}", w.screen());
    w.tap(NOW, ALICE, &w.button("Back")).await;
    assert!(w.labels().iter().any(|l| l.contains("More")));
}

#[tokio::test]
async fn plan_home_stays_compact_and_member_more_guards_access() {
    let w = billed_world().await;

    // Host single-plan view: compact 2 rows, no Activity/New Plan clutter.
    w.tap(NOW, HOST, "nav:status").await;
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["👥 Members".to_owned(), "🔔 Remind".to_owned()],
            vec!["💳 PayNow QR".to_owned(), "⚙️ Manage".to_owned()],
        ]
    );

    // Member single-plan view: PayNow/I Paid + Snooze/More (Activity & Leave Plan tucked in More).
    w.tap(NOW, ALICE, "nav:status").await;
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["💳 PayNow QR".to_owned(), "✅ I Paid".to_owned()],
            vec!["😴 Snooze 48h".to_owned(), "⋯ More".to_owned()],
        ]
    );

    // Opening More shows Activity + Leave Plan and Back isolated on its own row.
    let more = w.button("More");
    w.tap(NOW, ALICE, &more).await;
    assert!(w.screen().contains("Music › More"), "{}", w.screen());
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["📜 Activity".to_owned(), "🚪 Leave Plan".to_owned()],
            vec!["⬅️ Back".to_owned()],
        ]
    );
    w.tap(NOW, ALICE, &w.button("Back")).await;
    assert!(w.labels().iter().any(|l| l.contains("PayNow QR")));

    // Non-member and cross-group callers get opaque "Plan not found.".
    w.tap(NOW, CAROL, &more).await;
    assert_eq!(w.api.last_toast(), "Plan not found.");
    w.tap_on(NOW, ALICE, -100_999, "", &more)
        .await
        .expect("cross-group tap");
    assert_eq!(w.api.last_toast(), "Plan not found.");
}

#[tokio::test]
async fn manage_hub_groups_settings_by_frequency_and_keeps_legacy_routes() {
    let w = World::new(PlanSpec::default()).await;

    // 1. Manage root stays <= 4 rows with frequency-grouped 2-column hubs and isolated Back.
    w.tap(NOW, HOST, "ed:pln-1:menu").await;
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["⏭ Skip Bill".to_owned()],
            vec!["💰 Cost & Split".to_owned(), "📅 Schedule".to_owned()],
            vec!["⚙️ Plan & Group".to_owned(), "📜 Activity".to_owned()],
            vec!["⬅️ Back".to_owned()],
        ]
    );

    // 2. Manage › Cost & Split sub-hub and parent Back navigation.
    w.tap(NOW, HOST, "ed:pln-1:sec_split").await;
    assert!(
        w.screen().contains("Manage › Cost & Split"),
        "{}",
        w.screen()
    );
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["✏️ Name".to_owned(), "💰 S$10.00".to_owned()],
            vec!["👥 Split: Whoever Joins".to_owned()],
            vec!["👤 I Pay a Share: No".to_owned()],
            vec!["⚖️ Odd Cents: Round Up".to_owned()],
            vec!["⬅️ Back".to_owned()],
        ]
    );
    w.tap(NOW, HOST, "ed:pln-1:seat_yes").await;
    assert!(
        w.screen().contains("Manage › Cost & Split"),
        "{}",
        w.screen()
    );
    assert!(w.labels().iter().any(|l| l == "👤 I Pay a Share: Yes"));
    w.tap(NOW, HOST, "ed:pln-1:seats").await;
    assert_eq!(w.button("Back"), "ed:pln-1:sec_split");

    // 3. Manage › Schedule sub-hub and Cadence parent Back navigation.
    w.tap(NOW, HOST, "ed:pln-1:sec_sched").await;
    assert!(w.screen().contains("Manage › Schedule"), "{}", w.screen());
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["📅 Day 5".to_owned(), "🔁 Monthly".to_owned()],
            vec!["🔔 Reminders: 3, 7, 14d".to_owned()],
            vec!["⬅️ Back".to_owned()],
        ]
    );
    w.tap(NOW, HOST, "ed:pln-1:cad").await;
    assert_eq!(w.button("Back"), "ed:pln-1:sec_sched");
    w.tap(NOW, HOST, "ed:pln-1:cad_yearly").await;
    assert!(w.screen().contains("Manage › Schedule"), "{}", w.screen());

    // 4. Manage › Plan & Group and legacy `more` alias; Archive never shares a row with Back.
    for field in ["sec_plan", "more"] {
        w.tap(NOW, HOST, &format!("ed:pln-1:{field}")).await;
        assert!(
            w.screen().contains("Manage › Plan & Group"),
            "{}",
            w.screen()
        );
        assert_eq!(
            w.button_rows(),
            vec![
                vec!["💳 Change PayNow".to_owned()],
                vec!["👥 Change Group".to_owned(), "💬 DMs Only".to_owned()],
                vec!["⏸ Pause Plan".to_owned(), "🗄 Archive".to_owned()],
                vec!["⬅️ Back".to_owned()],
            ]
        );
    }
    w.tap(NOW, HOST, "ed:pln-1:arch").await;
    assert_eq!(w.button("Back"), "ed:pln-1:sec_plan");

    // 5. Group billing card is never overwritten when opening a Manage sub-hub from it.
    w.api.take();
    w.tap_under(
        NOW,
        HOST,
        GROUP,
        88,
        "💳 Music · Jan 2027",
        "ed:pln-1:sec_split",
    )
    .await
    .expect("tap on billing card");
    assert!(
        w.calls_to("editMessageText").is_empty(),
        "must not overwrite group billing card"
    );
}

#[tokio::test]
async fn single_member_groups_balance_and_settings_and_isolates_remove() {
    let w = billed_world().await;

    // 1. Single Member root: 1-tap Mark Paid + 2-column [Balance, Settings] + isolated Back.
    w.tap(NOW, HOST, &format!("mem:pln-1:v:{ALICE}")).await;
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["✅ Mark Paid (S$5.00)".to_owned()],
            vec!["💵 Balance".to_owned(), "👤 Settings".to_owned()],
            vec!["⬅️ Back".to_owned()],
        ]
    );

    // 2. Member › Balance: Log Payment + Charge; Undo Payment appears after marking paid.
    w.tap(NOW, HOST, &format!("mem:pln-1:bal:{ALICE}")).await;
    assert!(w.screen().contains("› Balance"), "{}", w.screen());
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["💵 Log Payment".to_owned(), "➕ Charge".to_owned()],
            vec!["⬅️ Back".to_owned()],
        ]
    );
    assert_eq!(w.button("Back"), format!("mem:pln-1:v:{ALICE}"));

    w.tap(NOW, HOST, &format!("mem:pln-1:mp:{ALICE}")).await;
    w.tap(NOW, HOST, &format!("mem:pln-1:bal:{ALICE}")).await;
    assert!(
        w.labels().iter().any(|l| l.contains("Undo Payment")),
        "{:?}",
        w.labels()
    );

    // 3. Member › Settings: Nickname + Pause, Remove isolated on its own row away from Back.
    w.tap(NOW, HOST, &format!("mem:pln-1:cfg:{ALICE}")).await;
    assert!(w.screen().contains("› Settings"), "{}", w.screen());
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["🏷 Nickname".to_owned(), "⏸ Pause".to_owned()],
            vec!["❌ Remove Member".to_owned()],
            vec!["⬅️ Back".to_owned()],
        ]
    );
    assert_eq!(w.button("Back"), format!("mem:pln-1:v:{ALICE}"));
    w.tap(NOW, HOST, &format!("mem:pln-1:rm:{ALICE}")).await;
    assert_eq!(w.button("Back"), format!("mem:pln-1:cfg:{ALICE}"));

    // 4. Legacy direct action callbacks still work without opening Balance/Settings first.
    w.tap(NOW, HOST, &format!("mem:pln-1:nn:{ALICE}")).await;
    assert!(w.screen().contains("nickname"), "{}", w.screen());

    // 5. Archived plan with arrears: Balance allows Log Payment (no Charge); Settings is refused.
    w.tap(NOW, HOST, "ed:pln-1:archok").await;
    w.tap(NOW, HOST, &format!("mem:pln-1:bal:{BOB}")).await;
    assert_eq!(
        w.button_rows(),
        vec![
            vec!["💵 Log Payment".to_owned()],
            vec!["⬅️ Back".to_owned()],
        ]
    );
    w.tap(NOW, HOST, &format!("mem:pln-1:cfg:{BOB}")).await;
    assert_eq!(w.api.last_toast(), "Plan is archived.");
}

#[tokio::test]
async fn final_review_hardening_guards_overwrites_undo_destructions_and_back() {
    // 1. Group overwrite guards: UNREACHABLE_LEGEND ("Open 👥 Members"), ed:skip/arch/dms, and mem:p
    //    must NEVER overwrite a public group message.
    let w = billed_world().await;
    w.api.take();
    w.tap_under(
        NOW,
        HOST,
        GROUP,
        88,
        "Music · Monthly\n⚠️ gets no bills or reminders. Open 👥 Members to fix it.",
        "mem:pln-1:list:0",
    )
    .await
    .expect("members tap on status fallback");
    assert!(
        w.calls_to("editMessageText").is_empty(),
        "must not overwrite group /status containing UNREACHABLE_LEGEND"
    );

    for data in [
        "ed:pln-1:skip",
        "ed:pln-1:arch",
        "ed:pln-1:dms",
        "mem:pln-1:p:20",
    ] {
        w.api.take();
        w.tap_under(NOW, HOST, GROUP, 88, "💳 Music · Jan 2027", data)
            .await
            .expect("tap on billing card");
        assert!(
            w.calls_to("editMessageText").is_empty(),
            "must not overwrite group billing card on {data}"
        );
    }

    // 2. Archived plan Undo Payment stays reachable after Mark Paid, and removed 0-bal member has no dead Balance hub.
    let w2 = billed_world().await;
    w2.tap(NOW, HOST, "ed:pln-1:archok").await;
    w2.tap(NOW, HOST, &format!("mem:pln-1:mp:{ALICE}")).await;
    w2.tap(NOW, HOST, &format!("mem:pln-1:v:{ALICE}")).await;
    assert!(
        w2.labels().iter().any(|l| l == "💵 Balance"),
        "archived member with recent payment must still expose Balance for Undo: {:?}",
        w2.labels()
    );
    w2.tap(NOW, HOST, &format!("mem:pln-1:bal:{ALICE}")).await;
    assert!(
        w2.labels().iter().any(|l| l.contains("Undo Payment")),
        "Undo Payment must be reachable in Balance after archived Mark Paid: {:?}",
        w2.labels()
    );
    assert!(
        !w2.labels().iter().any(|l| l == "💵 Log Payment"),
        "settled archived member should only see Undo + Back: {:?}",
        w2.labels()
    );

    let w3 = World::new(PlanSpec::default()).await;
    w3.tap(NOW, HOST, &format!("mem:pln-1:rmok:{ALICE}")).await;
    w3.tap(NOW, HOST, &format!("mem:pln-1:v:{ALICE}")).await;
    assert!(
        !w3.labels().iter().any(|l| l == "💵 Balance"),
        "removed 0-bal member must not expose dead Balance button: {:?}",
        w3.labels()
    );
    w3.tap(NOW, HOST, &format!("mem:pln-1:bal:{ALICE}")).await;
    assert_eq!(w3.api.last_toast(), "Member not found.");

    // 3. Irreversible 2-step confirms isolate Yes from Back on separate rows + exact parent Back targets.
    let w4 = billed_world().await;
    w4.tap(NOW, HOST, "ed:pln-1:arch").await;
    assert_eq!(
        w4.button_rows(),
        vec![
            vec!["🗄 Yes, Archive".to_owned()],
            vec!["⬅️ Back".to_owned()]
        ]
    );
    assert_eq!(w4.button("Back"), "ed:pln-1:sec_plan");

    w4.tap(NOW, HOST, &format!("mem:pln-1:rm:{ALICE}")).await;
    assert_eq!(
        w4.button_rows(),
        vec![
            vec!["❌ Yes, Remove".to_owned()],
            vec!["⬅️ Back".to_owned()]
        ]
    );
    assert_eq!(w4.button("Back"), format!("mem:pln-1:cfg:{ALICE}"));

    w4.tap(NOW, ALICE, "lv:pln-1").await;
    assert_eq!(
        w4.button_rows(),
        vec![vec!["🚪 Yes, Leave".to_owned()], vec!["⬅️ Back".to_owned()]]
    );
    assert_eq!(w4.button("Back"), "nav:more_pln-1");

    w4.tap(NOW, HOST, &format!("mem:pln-1:cs:{ALICE}")).await;
    assert_eq!(w4.button("Back"), format!("mem:pln-1:bal:{ALICE}"));

    w4.tap(NOW, HOST, "ed:pln-1:dms").await;
    assert_eq!(w4.button("Back"), "ed:pln-1:sec_plan");

    // 4. Archived plan member More hides Leave Plan and adjusts subtitle.
    w4.tap(NOW, HOST, "ed:pln-1:archok").await;
    w4.tap(NOW, ALICE, "nav:more_pln-1").await;
    assert!(!w4.labels().iter().any(|l| l.contains("Leave Plan")));
    assert!(
        !w4.screen().contains("or leave this plan"),
        "{}",
        w4.screen()
    );
}

#[tokio::test]
async fn closeout_hardening_covers_archived_claims_bystander_spoofed_names_and_start_count() {
    let w = billed_world().await;

    // 1. Returning-host /start reports pending claims via aggregate count.
    w.tap(NOW, ALICE, "paid:pln-1").await;
    w.say(NOW, HOST, "/start").await;
    assert!(
        w.screen().contains("Welcome back to Cenvy")
            && w.screen().contains("(1 payment to confirm)"),
        "expected pending count on /start: {}",
        w.screen()
    );

    // 2. Archived host plan with pending claim still exposes Confirm Payments (1).
    w.tap(NOW, HOST, "ed:pln-1:archok").await;
    w.say(NOW, HOST, "/status").await;
    assert!(
        w.labels().iter().any(|l| l == "⏳ Confirm Payments (1)"),
        "archived host plan must keep Confirm Payments when claims wait: {:?}",
        w.labels()
    );

    // 3. Group bystander (uninvolved, 0 balance) on archived plan does NOT get PayNow QR.
    let bystander_labels = group_status(&w, CAROL).await;
    assert!(
        !bystander_labels.iter().any(|l| l.contains("PayNow QR")),
        "uninvolved bystander on archived plan must not see PayNow QR: {bystander_labels:?}"
    );
    assert!(
        bystander_labels.iter().any(|l| l == "⋯ More"),
        "bystander still gets More: {bystander_labels:?}"
    );

    // 4. Empty nav:more_ is rejected cleanly without a bogus lookup.
    w.tap(NOW, ALICE, "nav:more_").await;
    assert_eq!(w.api.last_toast(), "Plan not found.");

    // 5. Spoofable emoji/prefix plan names on public group /status or billing cards must NEVER
    //    be overwritten in place when tapping Members or Manage.
    let w2 = billed_world().await;
    for (fake_card, data) in [
        (
            "👤 Family · Monthly\nS$20.00 · S$10.00 each · 2 people",
            "mem:pln-1:list:0",
        ),
        (
            "👤 Family · Jan 2027\nTotal: S$20.00 • PayNow: ••••5678",
            "mem:pln-1:list:0",
        ),
        (
            "Manage › Rent · Monthly\nS$20.00 · S$10.00 each · 2 people",
            "ed:pln-1:sec_split",
        ),
        (
            "Manage Plan — Rent · Monthly [Paused]\nS$20.00",
            "ed:pln-1:sec_sched",
        ),
    ] {
        w2.api.take();
        w2.tap_under(NOW, HOST, GROUP, 88, fake_card, data)
            .await
            .expect("tap spoofed public card");
        assert!(
            w2.calls_to("editMessageText").is_empty(),
            "must not overwrite public group card '{fake_card}' on {data}"
        );
    }
}
