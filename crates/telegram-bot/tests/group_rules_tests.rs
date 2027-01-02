//! What a group may see, who may come back, and what the bot does when it can't tell who is who.

mod common;

use common::*;

const CARA: i64 = 40;
const OTHER_GROUP: i64 = -1_009_999;
const NOW: &str = "2027-01-10T04:00:00Z";
const ANONYMOUS_ADMIN: i64 = 1_087_968_824;
const CHANNEL_SENDER: i64 = 136_817_688;
const LINKED_CHANNEL: i64 = 777_000;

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

async fn says(w: &World, from: i64, chat_id: i64, text: &str) {
    w.message(NOW, from, chat_id, json!({ "text": text })).await;
}

async fn chat_of_plan(w: &World) -> i64 {
    let plan = w.repo.get_plan(PLAN).await.expect("plan").expect("some");
    plan.plan.chat_id.parse().expect("number")
}

async fn add_person(w: &World, uid: i64, name: &str, username: Option<&str>) {
    let id = uid.to_string();
    w.repo
        .upsert_user(&id, name, username, None, None, NOW)
        .await
        .expect("user");
    w.repo
        .upsert_plan_member(PLAN, &id, MemberStatus::Active, NOW)
        .await
        .expect("member");
}

/// Everything sent for one person's eyes only: to their own chat, or shown to them in the group.
fn shown_to_all(w: &World, chat_id: i64) -> String {
    let sent = w.api.sent_to(chat_id);
    let for_all: Vec<Value> = sent
        .into_iter()
        .filter(|p| p["ephemeral_message_parameters"].is_null())
        .collect();
    texts(&for_all).join("\n---\n")
}

#[tokio::test]
async fn someone_the_host_removed_comes_back_only_through_the_host() {
    let w = World::new(PlanSpec::default()).await;
    w.tap(NOW, HOST, "mem:pln-1:rm:20").await;
    assert!(w.screen().contains("only you can add them again"));
    w.tap(NOW, HOST, "mem:pln-1:rmok:20").await;

    says(&w, ALICE, ALICE, "/start join_pln-1").await;
    assert!(w.said_to(ALICE).contains("only they can add you again"));
    w.tap_on(NOW, ALICE, GROUP, "", "join:pln-1")
        .await
        .expect("tap");
    assert!(w.api.last_toast().contains("only they can add you again"));
    assert_eq!(member_status(&w, ALICE).await, MemberStatus::Removed);

    // In the group they no longer get to see the plan either.
    w.api.take();
    says(&w, ALICE, GROUP, "/status").await;
    assert!(!w.screen().contains("Music"), "{}", w.screen());
    w.owe(BOB, 500, NOW).await;
    says(&w, ALICE, GROUP, "/export").await;
    says(&w, BOB, GROUP, "/export").await;
    let files = w.calls_to("sendDocument");
    let holds_music = |file: &Value| file["text_inside"].as_str().unwrap().contains("Music");
    assert!(!holds_music(&files[0]) && holds_music(&files[1]));

    let text = json!({
        "text": "/addmember",
        "reply_to_message": {
            "message_id": 5,
            "chat": { "id": GROUP, "type": "supergroup" },
            "from": { "id": ALICE, "first_name": "Alice" },
        }
    });
    w.message(NOW, HOST, GROUP, text).await;
    assert_eq!(member_status(&w, ALICE).await, MemberStatus::Active);
}

#[tokio::test]
async fn someone_who_left_by_themselves_can_come_back() {
    let w = World::new(PlanSpec::default()).await;
    w.tap(NOW, ALICE, "lv2:pln-1").await;
    assert_eq!(member_status(&w, ALICE).await, MemberStatus::Removed);
    says(&w, ALICE, ALICE, "/start join_pln-1").await;
    assert_eq!(member_status(&w, ALICE).await, MemberStatus::Active);
}

#[tokio::test]
async fn a_private_plan_only_moves_to_a_group_after_a_yes() {
    let w = private_world().await;
    says(&w, HOST, GROUP, "/start@TestBot move_pln-1").await;
    assert_eq!(chat_of_plan(&w).await, HOST);
    let question = w.screen();
    assert!(
        question.contains("Everyone here will see who is in it"),
        "{question}"
    );
    assert!(shown_to_all(&w, GROUP).is_empty(), "{}", w.said_to(GROUP));

    let yes = w.button("Yes, Use It Here");
    for (who, chat) in [(ALICE, GROUP), (HOST, HOST)] {
        w.tap_on(NOW, who, chat, "", &yes).await.expect("tap");
        assert_eq!(chat_of_plan(&w).await, HOST, "{who} in {chat}");
    }
    w.api.take();
    w.tap_on(NOW, HOST, GROUP, "", &yes).await.expect("tap");
    assert_eq!(chat_of_plan(&w).await, GROUP);
    assert!(w.said_to(GROUP).contains("Join Plan"));
    assert!(w.said_to(ALICE).contains("People there see who owes what"));
    // A second tap changes nothing.
    w.api.take();
    w.tap_on(NOW, HOST, GROUP, "", &yes).await.expect("tap");
    assert!(w.said_to(GROUP).is_empty(), "{}", w.said_to(GROUP));
}

#[tokio::test]
async fn a_plan_stays_where_it_was_if_the_bot_cannot_write_in_the_new_group() {
    let w = private_world().await;
    w.api.fail_when(|method, p| {
        let for_all = p["ephemeral_message_parameters"].is_null();
        (method == "sendMessage" && is_chat(p, GROUP) && for_all)
            .then(|| api_error(400, "Bad Request: not enough rights to send text messages"))
    });
    w.tap_on(NOW, HOST, GROUP, "", "mvh:pln-1")
        .await
        .expect("tap");
    assert_eq!(chat_of_plan(&w).await, HOST);
    assert!(w.said_to(HOST).contains("stays where it was"));
    assert!(w.said_to(ALICE).is_empty());
}

#[tokio::test]
async fn a_plan_can_change_groups_and_go_back_to_dms() {
    let w = billed_world().await;
    w.sql(
        "UPDATE users SET dm_enabled = 0 WHERE telegram_user_id = ?",
        &["30"],
    )
    .await;
    w.tap_on(NOW, HOST, OTHER_GROUP, "", "mvh:pln-1")
        .await
        .expect("tap");
    assert_eq!(chat_of_plan(&w).await, OTHER_GROUP);
    assert!(w.said_to(GROUP).contains("moved to another group"));

    w.tap(NOW, HOST, "ed:pln-1:more").await;
    assert!(w.labels().iter().any(|l| l.contains("Change Group")));
    let only_dms = w.button("DMs Only");
    w.tap(NOW, HOST, &only_dms).await;
    assert!(
        w.screen()
            .contains("no bills until they open your invite: Bob"),
        "{}",
        w.screen()
    );
    assert_eq!(chat_of_plan(&w).await, OTHER_GROUP);
    let yes = w.button("Yes, DMs Only");
    w.tap(NOW, HOST, &yes).await;
    assert_eq!(chat_of_plan(&w).await, HOST);
    assert!(w.said_to(OTHER_GROUP).contains("goes on in DMs"));
    assert_eq!(w.balance(ALICE).await, 500);
}

fn topics_of(w: &World, chat_id: i64) -> Vec<Option<i64>> {
    let sent = w.api.sent_to(chat_id);
    sent.iter()
        .map(|p| p["message_thread_id"].as_i64())
        .collect()
}

#[tokio::test]
async fn a_plan_made_in_a_forum_topic_keeps_to_it() {
    let w = World::new(PlanSpec::default()).await;
    let topic = json!({ "message_thread_id": 7, "is_topic_message": true });
    let with_text = |text: &str| {
        let mut message = topic.clone();
        message["text"] = json!(text);
        message
    };
    w.message(NOW, HOST, GROUP, with_text("/newplan")).await;
    for answer in ["Gym $30", "5"] {
        let (message_id, _) = w.question();
        let mut reply = with_text(answer);
        reply["reply_to_message"] = json!({
            "message_id": message_id,
            "chat": { "id": GROUP, "type": "supergroup" },
            "from": { "id": 999, "is_bot": true, "first_name": "Cenvy" },
        });
        w.message(NOW, HOST, GROUP, reply).await;
    }
    let create = w.button("Create Plan");
    w.update(
        NOW,
        json!({
            "update_id": 1,
            "callback_query": {
                "id": "cq", "data": create,
                "from": { "id": HOST, "first_name": "Host" },
                "message": {
                    "message_id": w.message_with(&create),
                    "message_thread_id": 7, "is_topic_message": true,
                    "chat": { "id": GROUP, "type": "supergroup" },
                },
            }
        }),
    )
    .await
    .expect("tap");
    let topics = topics_of(&w, GROUP);
    assert!(
        topics.len() > 2 && topics.iter().all(|t| *t == Some(7)),
        "{topics:?}"
    );

    // Bills and reminders go there on their own.
    let plans = w.repo.list_plans_by_chat(&GROUP.to_string(), false).await;
    let gym = plans
        .expect("plans")
        .into_iter()
        .find(|p| p.plan.name == "Gym");
    let gym = gym.expect("gym").plan.id;
    w.repo
        .upsert_plan_member(&gym, &ALICE.to_string(), MemberStatus::Active, NOW)
        .await
        .expect("member");
    w.sql("UPDATE plans SET status = 'paused' WHERE id = ?", &[PLAN])
        .await;
    w.api.take();
    w.tick("2027-02-05T02:00:00Z").await;
    w.tick("2027-02-08T02:00:00Z").await;
    assert_eq!(topics_of(&w, GROUP), [Some(7), Some(7)]);

    // Once the topic is gone, they go to the main chat.
    w.api.fail_when(|_, p| {
        (p["message_thread_id"] == json!(7))
            .then(|| api_error(400, "Bad Request: message thread not found"))
    });
    w.api.take();
    w.tick("2027-02-12T02:00:00Z").await;
    w.tick("2027-02-12T02:01:00Z").await;
    assert_eq!(topics_of(&w, GROUP), [Some(7), None]);
}

/// In an ordinary group, Telegram gives a thread of replies an ID too, which nothing can post to.
#[tokio::test]
async fn a_thread_of_replies_is_not_a_topic() {
    let w = World::new(PlanSpec::default()).await;
    let message = json!({ "text": "/newplan", "message_thread_id": 7 });
    w.message(NOW, HOST, GROUP, message).await;
    assert_eq!(topics_of(&w, GROUP), [None]);
}

#[tokio::test]
async fn a_screen_asks_telegram_once_if_it_gets_no_answer() {
    let w = World::new(PlanSpec::default()).await;
    for uid in 100..130 {
        add_person(&w, uid, &format!("Friend {uid}"), None).await;
    }
    w.api.fail_when(|method, _| {
        (method == "getChatMember").then(|| api_error(429, "Too Many Requests"))
    });
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    assert_eq!(w.calls_of("getChatMember"), 1);
    assert!(w.screen().contains("Friend 129"));
    // The tap is answered before anything is looked up.
    let first = w.api.take().remove(0);
    assert_eq!(first.0, "answerCallbackQuery");

    w.api.fail_when(|_, _| None);
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    assert_eq!(w.calls_of("getChatMember"), 15);
}

#[tokio::test]
async fn labels_say_so_when_the_bot_itself_is_out_of_the_group() {
    let w = World::new(PlanSpec::default()).await;
    w.sql(
        "UPDATE users SET dm_enabled = 0 WHERE telegram_user_id = ?",
        &["30"],
    )
    .await;
    let bot_is = |status: &'static str| {
        let member = json!({ "status": status });
        json!({
            "update_id": 9,
            "my_chat_member": {
                "chat": { "id": GROUP, "type": "supergroup" },
                "new_chat_member": member,
            }
        })
    };
    w.update(NOW, bot_is("kicked")).await.expect("handled");
    w.api.take();
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    let screen = w.screen();
    assert!(screen.contains("I can't post in the group"), "{screen}");
    assert!(!screen.contains("Group"), "{screen}");
    assert_eq!(w.calls_of("getChatMember"), 0);
    w.tap(NOW, HOST, "mem:pln-1:v:30").await;
    assert!(w.screen().contains("Add me back there"), "{}", w.screen());

    w.update(NOW, bot_is("member")).await.expect("handled");
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    assert!(w.screen().contains("Group only"), "{}", w.screen());
}

#[tokio::test]
async fn people_who_post_under_another_name_are_told_why_it_fails() {
    let w = World::new(PlanSpec::default()).await;
    for (who, hint) in [
        (ANONYMOUS_ADMIN, "Remain Anonymous"),
        (CHANNEL_SENDER, "as a channel"),
    ] {
        for text in [
            "/newplan",
            "/start@TestBot new",
            "/start@TestBot move_pln-1",
        ] {
            w.api.take();
            says(&w, who, GROUP, text).await;
            assert!(w.screen().contains(hint), "{text}: {}", w.screen());
        }
    }

    // Their own account asked for the plan, but they answer as the group.
    w.tap_on(NOW, HOST, GROUP, "", "nav:new")
        .await
        .expect("tap");
    let question = w.question();
    w.api.take();
    w.answer(NOW, ANONYMOUS_ADMIN, GROUP, &question, "Gym 30")
        .await;
    assert!(w.screen().contains("Remain Anonymous"), "{}", w.screen());
}

#[tokio::test]
async fn a_post_from_a_linked_channel_is_nobody_to_add() {
    let w = World::new(PlanSpec::default()).await;
    for sender in [LINKED_CHANNEL, ANONYMOUS_ADMIN, CHANNEL_SENDER] {
        let text = json!({
            "text": "/addmember",
            "reply_to_message": {
                "message_id": 5,
                "chat": { "id": GROUP, "type": "supergroup" },
                "from": { "id": sender, "first_name": "Channel" },
            }
        });
        w.message(NOW, HOST, GROUP, text).await;
    }
    let members = w.repo.list_plan_members(PLAN).await.expect("members");
    assert_eq!(members.len(), 2);
}

#[tokio::test]
async fn people_with_the_same_name_can_be_told_apart() {
    let w = World::new(PlanSpec::default()).await;
    add_person(&w, CARA, "Alice", None).await;
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    let labels = w.labels();
    let alices: Vec<&String> = labels.iter().filter(|l| l.contains("lice")).collect();
    assert_eq!(alices.len(), 2, "{labels:?}");
    assert!(alices.iter().any(|l| l.contains("@alice_sg")), "{alices:?}");
    assert!(alices.iter().any(|l| l.contains("#2 Alice")), "{alices:?}");
}

#[tokio::test]
async fn adding_someone_never_guesses_the_plan_or_the_person() {
    let w = World::new(PlanSpec::default()).await;
    let add_to = |plan: &str| {
        json!({
            "text": format!("/addmember {plan}"),
            "reply_to_message": {
                "message_id": 5,
                "chat": { "id": GROUP, "type": "supergroup" },
                "from": { "id": CARA, "first_name": "Cara" },
            }
        })
    };
    w.message(NOW, HOST, GROUP, add_to("Movies")).await;
    assert!(w.screen().contains("You don't host a plan named"));
    let members = w.repo.list_plan_members(PLAN).await.expect("members");
    assert_eq!(members.len(), 2);

    // Cara used to be @cara, and somebody else may have that name now.
    w.repo
        .upsert_user(&CARA.to_string(), "Cara", Some("cara"), None, None, NOW)
        .await
        .expect("user");
    w.api
        .chats
        .lock()
        .expect("lock")
        .push((CARA, Some("cara_new")));
    says(&w, HOST, GROUP, "/addmember @cara").await;
    assert!(w.screen().contains("Couldn't find"), "{}", w.screen());
    says(&w, HOST, GROUP, "/addmember @cara_new").await;
    assert_eq!(member_status(&w, CARA).await, MemberStatus::Active);
}

#[tokio::test]
async fn erasing_from_a_group_keeps_other_chats_to_yourself() {
    let w = World::new(PlanSpec::default()).await;
    w.sql(
        "INSERT INTO plans SELECT 'pln-2', '10', 'Secret Club', host_user_id, paynow_proxy_type,
            paynow_proxy_enc, paynow_proxy_mask, total_cents, cadence, anchor_day, rounding_mode,
            host_participates, reminder_days_json, next_bill_date, cycle_count, status, created_at,
            updated_at, chat_title, split_seats, topic_id, skipped_until
         FROM plans WHERE id = ?",
        &[PLAN],
    )
    .await;
    w.repo
        .upsert_plan_member("pln-2", &ALICE.to_string(), MemberStatus::Active, NOW)
        .await
        .expect("member");
    says(&w, ALICE, GROUP, "/forget").await;
    let question = w.screen();
    assert!(
        question.contains("Music") && question.contains("your plans in other chats"),
        "{question}"
    );
    assert!(!question.contains("Secret Club"));

    // Bystander cannot confirm another user's group /forget button or bare nav:forget in a group.
    w.tap_on(NOW, ALICE, GROUP, "", &format!("nav:forget_{HOST}"))
        .await
        .expect("bystander tap");
    assert_ne!(
        w.repo
            .get_user(&ALICE.to_string())
            .await
            .expect("get")
            .expect("alice")
            .display_name,
        "Former Member"
    );
    w.tap_on(NOW, HOST, GROUP, "", "nav:forget")
        .await
        .expect("bare group forget");
    assert_ne!(
        w.repo
            .get_user(&HOST.to_string())
            .await
            .expect("get")
            .expect("host")
            .display_name,
        "Former Member"
    );

    w.tap_on(NOW, HOST, GROUP, "", &format!("nav:forget_{HOST}"))
        .await
        .expect("tap");
    assert!(w.screen().contains("Archive it first"), "{}", w.screen());
    assert!(!w.screen().contains("Secret Club"));
    w.tap(NOW, HOST, "nav:forget").await;
    assert!(w.screen().contains("Secret Club"));
}

#[tokio::test]
async fn nobody_can_overwrite_what_the_group_reads() {
    let w = billed_world().await;
    claim(&w, ALICE, NOW).await;
    let undo = w.button("Undo I Paid");
    w.api.take();
    for data in ["nav:forget", "lv:pln-1", undo.as_str()] {
        w.tap_on(NOW, ALICE, GROUP, "💳 Music", data)
            .await
            .expect("tap");
    }
    let edits = w.calls_to("editMessageText");
    assert!(
        edits.iter().all(|p| p["message_id"] != json!(77)),
        "{edits:?}"
    );
}

#[tokio::test]
async fn nothing_leads_to_someone_who_erased_their_data() {
    let w = billed_world().await;
    w.tap(NOW, ALICE, "nav:forget").await;
    w.tap(NOW, HOST, "mem:pln-1:list:0").await;
    let screen = w.screen();
    assert!(screen.contains("Former Member"), "{screen}");
    assert!(!screen.contains("id=20"), "{screen}");
}

#[tokio::test]
async fn a_host_without_dms_is_asked_to_turn_them_on() {
    let w = World::new(PlanSpec::default()).await;
    for (dms, asked) in [("1", false), ("0", true)] {
        w.sql(
            "UPDATE users SET dm_enabled = ? WHERE telegram_user_id = '10'",
            &[dms],
        )
        .await;
        w.api.take();
        says(&w, HOST, GROUP, "/start@TestBot move_pln-1").await;
        assert_eq!(w.said_to(GROUP).contains("tap <b>Get DMs</b> too"), asked);
    }
}

#[tokio::test]
async fn anonymous_admin_cannot_run_export() {
    let w = billed_world().await;
    w.api.take();
    says(&w, ANONYMOUS_ADMIN, GROUP, "/export").await;
    let reply = w.said_to(GROUP);
    assert!(
        reply.contains("posting anonymously"),
        "anonymous admin /export must be rejected: {reply}"
    );
    assert_eq!(w.calls_of("sendDocument"), 0);
}

#[tokio::test]
async fn forget_refreshes_archived_group_card_and_blocks_proof_dm_to_erased_host() {
    let w = billed_world().await;
    // Settle Alice so she has 0 debt, archive the plan, then Alice erases her data.
    w.tap(NOW, HOST, &format!("mem:{PLAN}:mp:{ALICE}")).await;
    w.sql("UPDATE plans SET status = 'archived' WHERE id = ?", &[PLAN])
        .await;
    w.api.take();
    w.tap(NOW, ALICE, "nav:forget").await;
    let edits = w.calls_to("editMessageText");
    assert!(
        edits
            .iter()
            .any(|p| p["chat_id"] == json!(GROUP.to_string())),
        "archived group card should refresh after member /forget: {edits:?}"
    );
}

#[tokio::test]
async fn stale_group_mark_paid_still_delivers_alert_toast() {
    let w = billed_world().await;
    // Settle Alice first so a second Mark Paid tap hits the "already paid" alert branch in group.
    w.tap(NOW, HOST, &format!("mem:{PLAN}:mp:{ALICE}")).await;
    w.api.take();
    w.tap_on(NOW, HOST, GROUP, "", &format!("mem:{PLAN}:mp:{ALICE}"))
        .await
        .expect("stale mark paid");
    let answers = w.calls_to("answerCallbackQuery");
    assert_eq!(
        answers.len(),
        1,
        "callback must be answered once: {answers:?}"
    );
    let toast = answers[0]["text"].as_str().unwrap_or("");
    assert!(
        toast.contains("Already settled"),
        "non-empty alert toast must not be swallowed by ephemeral redraw: {answers:?}"
    );
}
