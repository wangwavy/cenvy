use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ledger_core::{
    Cadence, CivilDate, ClaimStatus, LedgerEntry, LedgerEntryKind, MemberStatus, PaymentClaim,
    PlanStatus, RoundingMode, compute_member_balances,
};
use paynow_qr::PayNowProxy;
use storage::{
    CenvyRepository, CreatePlanInput, PlanPatch, ProxyCipher, SqliteExecutor, run_migrations,
};
use telegram_bot::{
    AnswerCallbackQueryRequest, BotContext, CallbackAction, CopyTextButton, EditMessageTextRequest,
    EphemeralMessageParameters, ForceReply, IdGenerator, LinkPreviewOptions, ReplyKeyboardRemove,
    ReplyMarkup, SendDocumentRequest, SendMessageRequest, SendPhotoFileIdRequest, SendPhotoRequest,
    SharedUser, TelegramApi, TelegramApiError, TelegramCallbackQuery, TelegramChat,
    TelegramMessage, TelegramMessageEntity, TelegramUpdate, TelegramUser, UsersShared,
    decode_callback, encode_callback, handle_callback_query, handle_command, handle_edit_callback,
    handle_setup_callback, handle_setup_text_reply, handle_telegram_update, parse_command,
    setup_session_key,
};

struct SeqIdGen {
    counter: AtomicU64,
}

impl SeqIdGen {
    fn new() -> Self {
        Self {
            counter: AtomicU64::new(1),
        }
    }
}

impl IdGenerator for SeqIdGen {
    fn next_id(&self, prefix: &str) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{n}")
    }
}

#[derive(Default)]
struct MockTelegramApi {
    sent_messages: Mutex<Vec<SendMessageRequest>>,
    sent_message_ids: Mutex<Vec<i64>>,
    sent_photos: Mutex<Vec<SendPhotoRequest>>,
    sent_documents: Mutex<Vec<SendDocumentRequest>>,
    edited_messages: Mutex<Vec<EditMessageTextRequest>>,
    answered_callbacks: Mutex<Vec<AnswerCallbackQueryRequest>>,
    deleted_messages: Mutex<Vec<(String, i64)>>,
    fail_delete_message: AtomicBool,
    fail_ephemeral_message: AtomicBool,
    fail_ephemeral_document: AtomicBool,
    fail_dm_403: AtomicBool,
    fail_edit_not_modified: AtomicBool,
    next_message_id: AtomicU64,
}

impl MockTelegramApi {
    fn new() -> Self {
        Self {
            next_message_id: AtomicU64::new(100),
            ..Self::default()
        }
    }

    fn set_fail_delete_message(&self, fail: bool) {
        self.fail_delete_message.store(fail, Ordering::Relaxed);
    }

    fn last_prompt_msg(&self, chat_id: i64) -> TelegramMessage {
        let message_id = *self
            .sent_message_ids
            .lock()
            .expect("lock")
            .last()
            .expect("at least one sent message");
        TelegramMessage {
            message_id,
            ephemeral_message_id: None,
            from: None,
            chat: TelegramChat {
                id: chat_id,
                chat_type: if chat_id < 0 {
                    "supergroup".to_string()
                } else {
                    "private".to_string()
                },
                title: None,
                username: None,
            },
            text: Some("bot prompt".to_string()),
            caption: None,
            photo: Vec::new(),
            reply_to_message: None,
            entities: Vec::new(),
            users_shared: None,
        }
    }

    fn all_outbound_text(&self) -> String {
        let mut out = String::new();
        for m in self.sent_messages.lock().expect("lock").iter() {
            out.push_str(&m.text);
            out.push('\n');
        }
        for p in self.sent_photos.lock().expect("lock").iter() {
            if let Some(cap) = &p.caption {
                out.push_str(cap);
                out.push('\n');
            }
        }
        for d in self.sent_documents.lock().expect("lock").iter() {
            if let Some(cap) = &d.caption {
                out.push_str(cap);
                out.push('\n');
            }
            if let Ok(csv) = std::str::from_utf8(&d.bytes) {
                out.push_str(csv);
                out.push('\n');
            }
        }
        for e in self.edited_messages.lock().expect("lock").iter() {
            out.push_str(&e.text);
            out.push('\n');
        }
        for a in self.answered_callbacks.lock().expect("lock").iter() {
            if let Some(t) = &a.text {
                out.push_str(t);
                out.push('\n');
            }
        }
        out
    }

    fn fake_msg(&self, chat_id: i64, text: Option<String>) -> TelegramMessage {
        let id = self.next_message_id.fetch_add(1, Ordering::Relaxed) as i64;
        TelegramMessage {
            message_id: id,
            ephemeral_message_id: None,
            from: None,
            chat: TelegramChat {
                id: chat_id,
                chat_type: if chat_id < 0 {
                    "supergroup".to_string()
                } else {
                    "private".to_string()
                },
                title: None,
                username: None,
            },
            text,
            caption: None,
            photo: Vec::new(),
            reply_to_message: None,
            entities: Vec::new(),
            users_shared: None,
        }
    }
}

impl TelegramApi for MockTelegramApi {
    async fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let is_ephemeral = req.ephemeral.is_some();
        let chat_id = req
            .chat_id
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let text = Some(req.text.clone());
        self.sent_messages.lock().expect("lock").push(req);
        if is_ephemeral && self.fail_ephemeral_message.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 400,
                description: "Bad Request: ephemeral_message_parameters unsupported".to_string(),
                retry_after_sec: None,
            });
        }
        if !is_ephemeral && chat_id > 0 && self.fail_dm_403.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 403,
                description: "Forbidden: bot was blocked by the user".to_string(),
                retry_after_sec: None,
            });
        }
        let msg = self.fake_msg(chat_id, text);
        self.sent_message_ids
            .lock()
            .expect("lock")
            .push(msg.message_id);
        Ok(msg)
    }

    async fn send_photo(&self, req: SendPhotoRequest) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req
            .chat_id
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let cap = req.caption.clone();
        self.sent_photos.lock().expect("lock").push(req);
        Ok(self.fake_msg(chat_id, cap))
    }

    async fn send_photo_file_id(
        &self,
        req: SendPhotoFileIdRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        Ok(self.fake_msg(chat_id, req.caption))
    }

    async fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let is_ephemeral = req.ephemeral.is_some();
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        let cap = req.caption.clone();
        self.sent_documents.lock().expect("lock").push(req);
        if is_ephemeral && self.fail_ephemeral_document.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 400,
                description: "Bad Request: ephemeral_message_parameters unsupported".to_string(),
                retry_after_sec: None,
            });
        }
        if !is_ephemeral && chat_id > 0 && self.fail_dm_403.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 403,
                description: "Forbidden: bot was blocked by the user".to_string(),
                retry_after_sec: None,
            });
        }
        Ok(self.fake_msg(chat_id, cap))
    }

    async fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        let text = Some(req.text.clone());
        self.edited_messages.lock().expect("lock").push(req);
        if self.fail_edit_not_modified.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 400,
                description: "Bad Request: message is not modified: specified new message content and reply markup are exactly the same".to_string(),
                retry_after_sec: None,
            });
        }
        Ok(self.fake_msg(chat_id, text))
    }

    async fn answer_callback_query(
        &self,
        req: AnswerCallbackQueryRequest,
    ) -> Result<(), TelegramApiError> {
        self.answered_callbacks.lock().expect("lock").push(req);
        Ok(())
    }

    async fn delete_message(&self, chat_id: &str, message_id: i64) -> Result<(), TelegramApiError> {
        self.deleted_messages
            .lock()
            .expect("lock")
            .push((chat_id.to_string(), message_id));
        if self.fail_delete_message.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 400,
                description: "Bad Request: message can't be deleted".to_string(),
                retry_after_sec: None,
            });
        }
        Ok(())
    }

    async fn raw_call(
        &self,
        _method: &str,
        _payload: &serde_json::Value,
    ) -> Result<serde_json::Value, TelegramApiError> {
        Ok(serde_json::json!({}))
    }
}

async fn setup_repo() -> CenvyRepository<SqliteExecutor> {
    let exec = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&exec).await.expect("migrations");
    let cipher = ProxyCipher::from_raw_key(&[0x42u8; 32]);
    CenvyRepository::new(exec, cipher)
}

fn user(id: i64, first_name: &str, username: Option<&str>) -> TelegramUser {
    TelegramUser {
        id,
        is_bot: false,
        first_name: first_name.to_string(),
        last_name: None,
        username: username.map(str::to_string),
    }
}

fn dm_msg(message_id: i64, from: TelegramUser, text: &str) -> TelegramMessage {
    TelegramMessage {
        message_id,
        ephemeral_message_id: None,
        chat: TelegramChat {
            id: from.id,
            chat_type: "private".to_string(),
            title: None,
            username: from.username.clone(),
        },
        from: Some(from),
        text: Some(text.to_string()),
        caption: None,
        photo: Vec::new(),
        reply_to_message: None,
        entities: Vec::new(),
        users_shared: None,
    }
}

fn group_msg(
    chat_id: i64,
    message_id: i64,
    from: TelegramUser,
    text: &str,
    reply_to: Option<TelegramMessage>,
) -> TelegramMessage {
    TelegramMessage {
        message_id,
        ephemeral_message_id: None,
        chat: TelegramChat {
            id: chat_id,
            chat_type: "supergroup".to_string(),
            title: Some("Flatmates".to_string()),
            username: None,
        },
        from: Some(from),
        text: Some(text.to_string()),
        caption: None,
        photo: Vec::new(),
        reply_to_message: reply_to.map(Box::new),
        entities: Vec::new(),
        users_shared: None,
    }
}

fn callback_query(
    id: &str,
    from: TelegramUser,
    chat_id: i64,
    message_id: i64,
    action: &CallbackAction,
) -> TelegramCallbackQuery {
    TelegramCallbackQuery {
        id: id.to_string(),
        from,
        message: Some(TelegramMessage {
            message_id,
            ephemeral_message_id: None,
            from: None,
            chat: TelegramChat {
                id: chat_id,
                chat_type: if chat_id < 0 {
                    "supergroup".to_string()
                } else {
                    "private".to_string()
                },
                title: None,
                username: None,
            },
            text: Some("prompt".to_string()),
            caption: None,
            photo: Vec::new(),
            reply_to_message: None,
            entities: Vec::new(),
            users_shared: None,
        }),
        data: Some(encode_callback(action).expect("encode callback")),
    }
}

const NOW_UNIX: i64 = 1_775_001_600; // 2026-04-01T00:00:00Z (SGT 2026-04-01 08:00:00)
const NOW_ISO: &str = "2026-04-01T00:00:00Z";

#[test]
fn parse_command_strips_matching_bot_username_and_ignores_other_bots() {
    assert_eq!(parse_command("/status", "CenvyBot"), Some(("/status", "")));
    assert_eq!(
        parse_command("/status@CenvyBot", "CenvyBot"),
        Some(("/status", ""))
    );
    assert_eq!(
        parse_command("/credit@cenvybot 21.00 Spotify", "CenvyBot"),
        Some(("/credit", "21.00 Spotify"))
    );
    assert_eq!(parse_command("/status@OtherBot", "CenvyBot"), None);
    assert_eq!(parse_command("hello world", "CenvyBot"), None);
}

#[tokio::test]
async fn start_in_dm_enables_dm_with_pdpa_notice_and_qr_deep_link_delivers_png() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let alice = user(101, "Alice", Some("alice"));
    let bob = user(202, "Bob", Some("bob"));

    // 1. Plain /start in DM enables DM + shows PDPA privacy notice.
    let handled = handle_command(&ctx, &dm_msg(1, alice.clone(), "/start"))
        .await
        .expect("start dm");
    assert!(handled);

    let saved_alice = repo
        .get_user("101")
        .await
        .expect("get user")
        .expect("alice stored");
    assert!(saved_alice.dm_enabled);
    assert_eq!(saved_alice.privacy_accepted_at.as_deref(), Some(NOW_ISO));

    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 1);
        assert!(
            msgs[0].text.contains("DM reminders: ON"),
            "expected concise DM /start response: {}",
            msgs[0].text
        );
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &msgs[0].reply_markup else {
            panic!("expected navigation keyboard on DM /start");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(btns.iter().any(|b| b.text.contains("New Plan")));
        assert!(btns.iter().any(|b| b.text.contains("My Plans")));
        assert!(btns.iter().any(|b| b.text.contains("Help")));
    }

    // 2. /start dm_-1001 confirms DM reminders enabled.
    handle_command(&ctx, &dm_msg(2, alice.clone(), "/start dm_-1001"))
        .await
        .expect("start dm_");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2);
        assert!(msgs[1].text.to_lowercase().contains("dm"));
    }

    // 3. Seed a plan with debit for Alice and settled balance for Bob.
    let raw_mobile = "91234567";
    let proxy = PayNowProxy::parse(raw_mobile).expect("valid proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-qr1".to_string(),
        chat_id: "-1001".to_string(),
        chat_title: None,
        name: "Spotify Family".to_string(),
        host_user_id: "999".to_string(),
        proxy,
        total_cents: 2100,
        cadence: Cadence::Monthly,
        anchor_day: 15,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 10],
        next_bill_date: CivilDate::new(2026, 4, 15).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");

    repo.append_ledger_entry(&LedgerEntry {
        id: "led-1".to_string(),
        plan_id: "pln-qr1".to_string(),
        cycle_id: None,
        member_user_id: "101".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 700,
        note: Some("2026-04".to_string()),
        actor_user_id: "999".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("append debit");

    repo.upsert_plan_member("pln-qr1", "202", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add bob as settled member");

    // Alice owes S$7.00 -> /start qr_pln-qr1 sends PNG photo in DM without raw phone digits.
    handle_command(&ctx, &dm_msg(3, alice, "/start qr_pln-qr1"))
        .await
        .expect("start qr alice");
    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].chat_id.as_deref(), Some("101"));
        assert!(
            photos[0].photo_png.starts_with(b"\x89PNG\r\n\x1a\n"),
            "expected PNG header bytes"
        );
        let cap = photos[0].caption.as_deref().unwrap_or("");
        assert!(cap.contains("S$7.00"), "caption missing amount: {cap}");
        assert!(cap.contains("+65 **** 4567"), "caption missing mask: {cap}");
        assert!(
            cap.contains("SpotifyFamily-Apr26-Alice"),
            "caption missing ref: {cap}"
        );
        assert!(!cap.contains(raw_mobile), "raw phone leaked in caption!");
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &photos[0].reply_markup else {
            panic!("expected inline keyboard on DM QR photo");
        };
        assert!(
            kb.inline_keyboard
                .iter()
                .flatten()
                .any(|b| b.text == "✅ I Paid S$7.00")
        );
    }

    // Bob owes S$0.00 -> /start qr_pln-qr1 sends locked 1-cycle share QR (S$10.50) with 2×/3× top-up buttons (no I Paid).
    handle_command(&ctx, &dm_msg(4, bob, "/start qr_pln-qr1"))
        .await
        .expect("start qr bob");
    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 2);
        assert_eq!(photos[1].chat_id.as_deref(), Some("202"));
        assert!(photos[1].photo_png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let cap = photos[1].caption.as_deref().unwrap_or("");
        assert!(
            cap.contains("Share: <b>S$10.50</b> (locked)"),
            "caption: {cap}"
        );
        assert!(cap.contains("+65 **** 4567"), "caption: {cap}");
        assert!(cap.contains("SpotifyFamily-Apr26-Bob"), "caption: {cap}");
        assert!(!cap.contains(raw_mobile), "raw phone leaked in caption!");
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &photos[1].reply_markup else {
            panic!("expected 2x/3x top-up keyboard on pre-bill QR");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(!btns.iter().any(|b| b.text.contains("I Paid")));
        assert!(btns.iter().any(|b| b.text == "2× (S$21.00)"));
        assert!(btns.iter().any(|b| b.text == "3× (S$31.50)"));
    }

    // Host (999) can also use /start qr_pln-qr1 to get a locked Host Preview QR even without being in plan_members.
    let host = user(999, "Host", Some("host"));
    handle_command(&ctx, &dm_msg(5, host, "/start qr_pln-qr1"))
        .await
        .expect("start qr host");
    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 3);
        let cap = photos[2].caption.as_deref().unwrap_or("");
        assert!(
            cap.contains("Host Preview (<b>S$10.50</b>/person)"),
            "caption: {cap}"
        );
        assert!(
            cap.contains("Ref: <code>SpotifyFamily-Apr26</code>"),
            "caption: {cap}"
        );
        assert_eq!(photos[2].reply_markup, None);
    }
}

#[tokio::test]
async fn newplan_full_guided_flow_deletes_proxy_never_leaks_digits_and_posts_join_card() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -100555;
    let host = user(500, "Host <Admin>", Some("hostuser"));
    let raw_phone = "98765432";
    let key = setup_session_key(chat_id, host.id);

    let assert_session_has_no_proxy = |state_json: &str| {
        assert!(
            !state_json.contains("proxy_value")
                && !state_json.contains("proxy_mask")
                && !state_json.contains(raw_phone)
                && !state_json.contains("+6598765432"),
            "setup_sessions.state_json must never contain proxy data: {state_json}"
        );
    };

    // Start /newplan
    assert!(
        handle_command(
            &ctx,
            &group_msg(chat_id, 10, host.clone(), "/newplan", None)
        )
        .await
        .expect("newplan start")
    );
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert!(matches!(
            msgs.last().and_then(|m| m.reply_markup.as_ref()),
            Some(ReplyMarkup::ForceReply(fr)) if fr.force_reply && fr.selective
        ));
    }
    let s0 = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("exists");
    assert_session_has_no_proxy(&s0.state_json);

    // Step 1: Name
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(
                chat_id,
                11,
                host.clone(),
                "Netflix & Chill",
                Some(api.last_prompt_msg(chat_id)),
            ),
        )
        .await
        .expect("step name")
    );
    let s1 = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("exists");
    assert_session_has_no_proxy(&s1.state_json);

    // Step 2: Total
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(
                chat_id,
                12,
                host.clone(),
                "S$25.98",
                Some(api.last_prompt_msg(chat_id)),
            ),
        )
        .await
        .expect("step total")
    );
    let s2 = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("exists");
    assert_session_has_no_proxy(&s2.state_json);

    // Step 3: Cadence (inline callback)
    let cad_query = callback_query(
        "cb-1",
        host.clone(),
        chat_id,
        102,
        &CallbackAction::Setup {
            key: "cad".to_string(),
            value: "monthly".to_string(),
        },
    );
    handle_setup_callback(&ctx, &cad_query, "cad", "monthly")
        .await
        .expect("step cadence");
    let s3 = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("exists");
    assert_session_has_no_proxy(&s3.state_json);

    // Step 4: AnchorDay
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(
                chat_id,
                13,
                host.clone(),
                "15",
                Some(api.last_prompt_msg(chat_id)),
            ),
        )
        .await
        .expect("step anchor day")
    );
    let s4 = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("exists");
    assert_session_has_no_proxy(&s4.state_json);

    // Step 5: HostSeat
    let seat_query = callback_query(
        "cb-2",
        host.clone(),
        chat_id,
        104,
        &CallbackAction::Setup {
            key: "seat".to_string(),
            value: "yes".to_string(),
        },
    );
    handle_setup_callback(&ctx, &seat_query, "seat", "yes")
        .await
        .expect("step host seat");
    let s5 = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("exists");
    assert_session_has_no_proxy(&s5.state_json);

    // Step 6: SplitSeats
    let seats_query = callback_query(
        "cb-2b",
        host.clone(),
        chat_id,
        1045,
        &CallbackAction::Setup {
            key: "seats".to_string(),
            value: "auto".to_string(),
        },
    );
    handle_setup_callback(&ctx, &seats_query, "seats", "auto")
        .await
        .expect("step split seats");
    let s5b = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("exists");
    assert_session_has_no_proxy(&s5b.state_json);

    // Step 7: Rounding
    let rnd_query = callback_query(
        "cb-3",
        host.clone(),
        chat_id,
        105,
        &CallbackAction::Setup {
            key: "rnd".to_string(),
            value: "ceil".to_string(),
        },
    );
    handle_setup_callback(&ctx, &rnd_query, "rnd", "ceil")
        .await
        .expect("step rounding");
    let s6 = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("exists");
    assert_session_has_no_proxy(&s6.state_json);
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let prompt = msgs.last().expect("proxy prompt");
        assert!(prompt.text.contains("<b>8/8</b>"));
        assert!(matches!(
            prompt.reply_markup,
            Some(ReplyMarkup::ForceReply(ref fr)) if fr.force_reply && fr.selective
        ));
    }

    // Step 7: Proxy (final step — must immediately delete_message on message_id=14,
    // encrypt directly into plans, enroll host, delete setup session, and post join card!)
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(
                chat_id,
                14,
                host.clone(),
                raw_phone,
                Some(api.last_prompt_msg(chat_id)),
            ),
        )
        .await
        .expect("step proxy")
    );
    {
        let deleted = api.deleted_messages.lock().expect("lock");
        assert_eq!(deleted.as_slice(), &[("-100555".to_string(), 14)]);
    }

    // Session must be deleted after completion.
    assert!(
        repo.get_setup_session(&key, NOW_ISO)
            .await
            .expect("check session")
            .is_none()
    );

    // Plan persisted with encrypted proxy, default reminder days [3, 7, 14], & host enrolled.
    let plans = repo
        .list_plans_by_chat("-100555", false)
        .await
        .expect("list plans");
    assert_eq!(plans.len(), 1);
    let created = &plans[0];
    assert_eq!(created.plan.name, "Netflix & Chill");
    assert_eq!(created.plan.total_cents, 2598);
    assert_eq!(created.plan.cadence, Cadence::Monthly);
    assert_eq!(created.plan.anchor_day, 15);
    assert!(created.plan.host_participates);
    assert_eq!(created.plan.rounding_mode, RoundingMode::HostSafeCeil);
    assert_eq!(created.plan.reminder_days, vec![3, 7, 14]);
    assert_eq!(created.paynow_proxy_mask, "+65 **** 5432");

    let decrypted = repo
        .get_decrypted_plan_proxy(&created.plan.id)
        .await
        .expect("decrypt")
        .expect("proxy present");
    assert_eq!(decrypted.value(), "+6598765432");

    let members = repo
        .list_plan_members(&created.plan.id)
        .await
        .expect("members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, "500");
    assert_eq!(members[0].status, MemberStatus::Active);

    // Final group card checks: GLOBAL (ephemeral: None), Join Plan, DM Reminders, native Copy Invite + Share Link, zero raw https://t.me/ text.
    let msgs = api.sent_messages.lock().expect("lock");
    let final_card = msgs.last().expect("setup card");
    assert_eq!(
        final_card.ephemeral, None,
        "final plan created card must be global in group"
    );
    assert!(final_card.text.contains("Netflix &amp; Chill"));
    assert!(final_card.text.contains("+65 **** 5432"));
    assert!(
        !final_card.text.contains("https://t.me/"),
        "final card must not dump raw https://t.me/ URL text: {}",
        final_card.text
    );
    let Some(ReplyMarkup::InlineKeyboard(kb)) = &final_card.reply_markup else {
        panic!("expected inline keyboard on setup card");
    };
    let buttons: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
    assert!(buttons.iter().any(|b| {
        b.text.contains("Join Plan")
            && b.callback_data.as_deref().and_then(decode_callback)
                == Some(CallbackAction::Join {
                    plan_id: created.plan.id.clone(),
                })
    }));
    assert!(!buttons.iter().any(|b| {
        matches!(
            b.callback_data.as_deref().and_then(decode_callback),
            Some(CallbackAction::Qr { .. })
        )
    }));
    assert!(buttons.iter().any(|b| {
        b.text.contains("DM Reminders")
            && b.url.as_deref() == Some("https://t.me/CenvyBot?start=dm_-100555")
    }));
    let expected_invite = format!("https://t.me/CenvyBot?start=join_{}", created.plan.id);
    assert!(buttons.iter().any(|b| {
        b.text.contains("Copy Invite Link")
            && b.copy_text
                == Some(CopyTextButton {
                    text: expected_invite.clone(),
                })
    }));
    assert!(buttons.iter().any(|b| {
        b.text.contains("Share Link")
            && b.url
                .as_deref()
                .is_some_and(|u| u.starts_with("https://t.me/share/url?url="))
    }));
    drop(msgs);

    // Critical privacy invariant: raw phone digits must NEVER appear anywhere in outbound messages!
    let all_out = api.all_outbound_text();
    assert!(
        !all_out.contains(raw_phone) && !all_out.contains("+6598765432"),
        "raw PayNow digits leaked in outbound text:\n{all_out}"
    );
}

#[tokio::test]
async fn newplan_delete_failure_in_group_warns_host_without_leaking_proxy() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    api.set_fail_delete_message(true);
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -100777;
    let host = user(501, "Host", None);
    let raw_phone = "81234567";

    handle_command(&ctx, &group_msg(chat_id, 1, host.clone(), "/newplan", None))
        .await
        .expect("start");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            2,
            host.clone(),
            "iCloud",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("name");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            3,
            host.clone(),
            "13.98",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("total");
    let cad_q = callback_query(
        "cb-c",
        host.clone(),
        chat_id,
        102,
        &CallbackAction::Setup {
            key: "cad".to_string(),
            value: "monthly".to_string(),
        },
    );
    handle_setup_callback(&ctx, &cad_q, "cad", "monthly")
        .await
        .expect("cad");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            4,
            host.clone(),
            "5",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("anchor");
    let seat_q = callback_query(
        "cb-s",
        host.clone(),
        chat_id,
        104,
        &CallbackAction::Setup {
            key: "seat".to_string(),
            value: "yes".to_string(),
        },
    );
    handle_setup_callback(&ctx, &seat_q, "seat", "yes")
        .await
        .expect("seat");
    let seats_q = callback_query(
        "cb-ss",
        host.clone(),
        chat_id,
        1045,
        &CallbackAction::Setup {
            key: "seats".to_string(),
            value: "auto".to_string(),
        },
    );
    handle_setup_callback(&ctx, &seats_q, "seats", "auto")
        .await
        .expect("seats");
    let rnd_q = callback_query(
        "cb-r",
        host.clone(),
        chat_id,
        105,
        &CallbackAction::Setup {
            key: "rnd".to_string(),
            value: "ceil".to_string(),
        },
    );
    handle_setup_callback(&ctx, &rnd_q, "rnd", "ceil")
        .await
        .expect("rnd");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            5,
            host.clone(),
            raw_phone,
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("proxy should succeed even if delete fails");

    let last = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("msg")
        .text
        .clone();
    assert!(
        last.to_lowercase().contains("delete"),
        "expected manual deletion reminder when delete_message fails: {last}"
    );
    assert!(!api.all_outbound_text().contains(raw_phone));
}

#[tokio::test]
async fn newplan_abandoned_or_invalid_proxy_never_persists_raw_proxy_in_session() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -100778;
    let host = user(502, "Host", None);
    let key = setup_session_key(chat_id, host.id);

    handle_command(&ctx, &group_msg(chat_id, 1, host.clone(), "/newplan", None))
        .await
        .expect("start");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            2,
            host.clone(),
            "iCloud+",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("name");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            3,
            host.clone(),
            "13.98",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("total");
    let cad_q = callback_query(
        "cb-c2",
        host.clone(),
        chat_id,
        102,
        &CallbackAction::Setup {
            key: "cad".to_string(),
            value: "monthly".to_string(),
        },
    );
    handle_setup_callback(&ctx, &cad_q, "cad", "monthly")
        .await
        .expect("cad");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            4,
            host.clone(),
            "8",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("anchor");
    let seat_q = callback_query(
        "cb-s2",
        host.clone(),
        chat_id,
        104,
        &CallbackAction::Setup {
            key: "seat".to_string(),
            value: "no".to_string(),
        },
    );
    handle_setup_callback(&ctx, &seat_q, "seat", "no")
        .await
        .expect("seat");
    let seats_q = callback_query(
        "cb-ss2",
        host.clone(),
        chat_id,
        1045,
        &CallbackAction::Setup {
            key: "seats".to_string(),
            value: "auto".to_string(),
        },
    );
    handle_setup_callback(&ctx, &seats_q, "seats", "auto")
        .await
        .expect("seats");
    let rnd_q = callback_query(
        "cb-r2",
        host.clone(),
        chat_id,
        105,
        &CallbackAction::Setup {
            key: "rnd".to_string(),
            value: "fair".to_string(),
        },
    );
    handle_setup_callback(&ctx, &rnd_q, "rnd", "fair")
        .await
        .expect("rnd");

    // Submit invalid proxy string in step 7 -> must delete message and not persist input.
    let bad_input = "12345678";
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            5,
            host.clone(),
            bad_input,
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("invalid proxy");
    assert_eq!(
        api.deleted_messages.lock().expect("lock").as_slice(),
        &[(chat_id.to_string(), 5)]
    );

    let session = repo
        .get_setup_session(&key, NOW_ISO)
        .await
        .expect("sess")
        .expect("still active");
    assert!(!session.state_json.contains(bad_input));
    assert!(!session.state_json.contains("proxy_value"));
    assert!(!session.state_json.contains("proxy_mask"));
    assert!(
        repo.list_plans_by_chat(&chat_id.to_string(), true)
            .await
            .expect("plans")
            .is_empty()
    );
}

#[tokio::test]
async fn credit_command_allows_host_and_rejects_non_host() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -100888;
    let host = user(600, "Host", Some("host"));
    let member = user(601, "Bob", Some("bob"));

    let proxy = PayNowProxy::parse("91112222").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-c1".to_string(),
        chat_id: chat_id.to_string(),
        chat_title: None,
        name: "Spotify".to_string(),
        host_user_id: "600".to_string(),
        proxy,
        total_cents: 2100,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 10],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");

    let bob_msg = group_msg(
        chat_id,
        20,
        member.clone(),
        "Paid ahead for 3 months!",
        None,
    );

    // Non-host attempt must be rejected cleanly with zero ledger entries written.
    let non_host_cmd = group_msg(
        chat_id,
        21,
        member.clone(),
        "/credit 21.00",
        Some(bob_msg.clone()),
    );
    handle_command(&ctx, &non_host_cmd)
        .await
        .expect("non-host credit");
    assert!(
        repo.list_ledger_entries("pln-c1")
            .await
            .expect("entries")
            .is_empty()
    );
    let reject_text = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("reject")
        .text
        .clone();
    assert!(
        reject_text.to_lowercase().contains("host"),
        "expected host-only rejection: {reject_text}"
    );

    // Host attempt succeeds and records CreditPrepay of 2100 cents.
    let host_cmd = group_msg(
        chat_id,
        22,
        host.clone(),
        "/credit@CenvyBot 21.00",
        Some(bob_msg),
    );
    handle_command(&ctx, &host_cmd).await.expect("host credit");

    let entries = repo.list_ledger_entries("pln-c1").await.expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].kind, LedgerEntryKind::CreditPrepay);
    assert_eq!(entries[0].amount_cents, 2100);
    assert_eq!(entries[0].member_user_id, "601");
    assert_eq!(entries[0].actor_user_id, "600");

    let balances = compute_member_balances(&entries).expect("balances");
    assert_eq!(balances.get("601").copied(), Some(-2100));

    let confirm_text = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("confirm")
        .text
        .clone();
    assert!(confirm_text.contains("S$21.00"));
}

#[tokio::test]
async fn status_editplan_snooze_export_forget_and_cancel_workflows() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -100999;
    let host = user(700, "Host", Some("host700"));
    let member = user(701, "Alice <SG>", Some("alice701"));
    let raw_mobile = "92345678";

    repo.upsert_user(
        "700",
        "Host",
        Some("host700"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("upsert host");
    repo.upsert_user(
        "701",
        "Alice <SG>",
        Some("alice701"),
        Some(false),
        None,
        NOW_ISO,
    )
    .await
    .expect("upsert member");

    let proxy = PayNowProxy::parse(raw_mobile).expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-w1".to_string(),
        chat_id: chat_id.to_string(),
        chat_title: None,
        name: "YouTube <Family>".to_string(),
        host_user_id: "700".to_string(),
        proxy,
        total_cents: 2398,
        cadence: Cadence::Monthly,
        anchor_day: 10,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 10],
        next_bill_date: CivilDate::new(2026, 4, 10).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");

    repo.upsert_plan_member("pln-w1", "700", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add host");
    repo.upsert_plan_member("pln-w1", "701", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add member");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-w1".to_string(),
        plan_id: "pln-w1".to_string(),
        cycle_id: None,
        member_user_id: "701".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 1199,
        note: Some("2026-04".to_string()),
        actor_user_id: "700".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("debit");
    repo.create_pending_claim(&PaymentClaim {
        id: "clm-w1".to_string(),
        plan_id: "pln-w1".to_string(),
        member_user_id: "701".to_string(),
        amount_cents: 1199,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: NOW_ISO.to_string(),
        reviewed_at: None,
    })
    .await
    .expect("claim");

    // 1. /status lists plan with escaped HTML, pending claim, masked proxy, and action buttons.
    handle_command(
        &ctx,
        &group_msg(chat_id, 30, member.clone(), "/status@CenvyBot", None),
    )
    .await
    .expect("status");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let status_msg = msgs.last().expect("status msg");
        assert!(status_msg.text.contains("YouTube &lt;Family&gt;"));
        assert!(status_msg.text.contains("Alice &lt;SG&gt;"));
        assert!(status_msg.text.contains("S$11.99"));
        assert!(status_msg.text.contains("⏳"));
        assert!(!status_msg.text.contains(raw_mobile));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &status_msg.reply_markup else {
            panic!("expected inline keyboard on /status");
        };
        let buttons: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(buttons.iter().any(|b| b.text.contains("Attach Proof")));
        assert!(buttons.iter().any(|b| b.text.contains("Cancel Claim")));
        assert!(buttons.iter().any(|b| b.text.contains("DM On")));
        assert!(buttons.iter().any(|b| b.text.contains("New Plan")));
    }

    // 2. /snooze sets snoozed_until to today_sgt + 2 days.
    handle_command(
        &ctx,
        &group_msg(chat_id, 31, member.clone(), "/snooze", None),
    )
    .await
    .expect("snooze");
    let expected_snooze = ctx.today_sgt().add_days(2).expect("add days");
    let members = repo.list_plan_members("pln-w1").await.expect("members");
    let alice_member = members
        .iter()
        .find(|m| m.user_id == "701")
        .expect("alice member");
    assert_eq!(alice_member.snoozed_until_sgt, Some(expected_snooze));

    // 3. /export sends cenvy-ledger.csv document with no raw phone digits.
    handle_command(&ctx, &group_msg(chat_id, 32, host.clone(), "/export", None))
        .await
        .expect("export");
    {
        let docs = api.sent_documents.lock().expect("lock");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].filename, "cenvy-ledger.csv");
        let csv = std::str::from_utf8(&docs[0].bytes).expect("utf8 csv");
        assert!(csv.contains("pln-w1"));
        assert!(csv.contains("+65 **** 5678"));
        assert!(!csv.contains(raw_mobile));
    }

    // 4. /forget while hosting active plan -> blocked & lists plan name.
    handle_command(&ctx, &group_msg(chat_id, 33, host.clone(), "/forget", None))
        .await
        .expect("forget blocked");
    {
        let last = api
            .sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .clone();
        assert!(last.contains("YouTube &lt;Family&gt;"));
    }

    // 5. /editplan -> price update -> pause -> resume -> archive.
    handle_command(
        &ctx,
        &group_msg(chat_id, 34, host.clone(), "/editplan", None),
    )
    .await
    .expect("editplan");
    let price_q = callback_query(
        "cb-pr",
        host.clone(),
        chat_id,
        110,
        &CallbackAction::Edit {
            plan_id: "pln-w1".to_string(),
            field: "price".to_string(),
        },
    );
    handle_edit_callback(&ctx, &price_q, "pln-w1", "price")
        .await
        .expect("price callback");
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(
                chat_id,
                340,
                host.clone(),
                "29.98",
                Some(api.last_prompt_msg(chat_id)),
            ),
        )
        .await
        .expect("price reply")
    );
    assert_eq!(
        repo.get_plan("pln-w1")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .total_cents,
        2998
    );

    let pause_q = callback_query(
        "cb-p",
        host.clone(),
        chat_id,
        110,
        &CallbackAction::Edit {
            plan_id: "pln-w1".to_string(),
            field: "pause".to_string(),
        },
    );
    handle_edit_callback(&ctx, &pause_q, "pln-w1", "pause")
        .await
        .expect("pause");
    assert_eq!(
        repo.get_plan("pln-w1")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .status,
        PlanStatus::Paused
    );

    let resume_q = callback_query(
        "cb-r",
        host.clone(),
        chat_id,
        110,
        &CallbackAction::Edit {
            plan_id: "pln-w1".to_string(),
            field: "resume".to_string(),
        },
    );
    handle_edit_callback(&ctx, &resume_q, "pln-w1", "resume")
        .await
        .expect("resume");
    assert_eq!(
        repo.get_plan("pln-w1")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .status,
        PlanStatus::Active
    );

    let archive_q = callback_query(
        "cb-a",
        host.clone(),
        chat_id,
        110,
        &CallbackAction::Edit {
            plan_id: "pln-w1".to_string(),
            field: "arch".to_string(),
        },
    );
    handle_edit_callback(&ctx, &archive_q, "pln-w1", "arch")
        .await
        .expect("archive prompt");
    assert_eq!(
        repo.get_plan("pln-w1")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .status,
        PlanStatus::Active,
        "2-step archive must not archive on step 1"
    );
    let archive_ok_q = callback_query(
        "cb-a-ok",
        host.clone(),
        chat_id,
        110,
        &CallbackAction::Edit {
            plan_id: "pln-w1".to_string(),
            field: "archok".to_string(),
        },
    );
    handle_edit_callback(&ctx, &archive_ok_q, "pln-w1", "archok")
        .await
        .expect("archive confirm");
    assert_eq!(
        repo.get_plan("pln-w1")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .status,
        PlanStatus::Archived
    );

    // 6. /forget now succeeds after archiving hosted plan!
    handle_command(&ctx, &group_msg(chat_id, 35, host.clone(), "/forget", None))
        .await
        .expect("forget ok");
    let forgotten_host = repo.get_user("700").await.expect("get").expect("user");
    assert_eq!(forgotten_host.display_name, "Former Member");
    assert!(!forgotten_host.dm_enabled);

    // 7. /cancel clears an active setup session.
    handle_command(
        &ctx,
        &group_msg(chat_id, 36, member.clone(), "/newplan", None),
    )
    .await
    .expect("start newplan");
    let sess_key = setup_session_key(chat_id, member.id);
    assert!(
        repo.get_setup_session(&sess_key, NOW_ISO)
            .await
            .expect("session")
            .is_some()
    );
    handle_command(
        &ctx,
        &group_msg(chat_id, 37, member.clone(), "/cancel", None),
    )
    .await
    .expect("cancel");
    assert!(
        repo.get_setup_session(&sess_key, NOW_ISO)
            .await
            .expect("session after cancel")
            .is_none()
    );
    assert!(
        !handle_setup_text_reply(&ctx, &group_msg(chat_id, 38, member, "ignored", None))
            .await
            .expect("no session")
    );

    // 8. /help, /start in group, and /newplan in DM return concise guidance.
    assert!(
        handle_command(&ctx, &group_msg(chat_id, 39, host.clone(), "/help", None))
            .await
            .expect("help")
    );
    assert!(
        handle_command(&ctx, &group_msg(chat_id, 40, host.clone(), "/start", None))
            .await
            .expect("group start")
    );
    assert!(
        handle_command(&ctx, &dm_msg(41, host, "/newplan"))
            .await
            .expect("dm newplan")
    );

    // Final check: raw mobile number NEVER leaked anywhere!
    assert!(!api.all_outbound_text().contains(raw_mobile));
}

#[tokio::test]
async fn archived_plan_rejects_stale_edit_callbacks_and_price_replies() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -101001;
    let host = user(800, "Host", Some("host800"));
    let proxy = PayNowProxy::parse("93456789").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-arch1".to_string(),
        chat_id: chat_id.to_string(),
        chat_title: None,
        name: "Disney+".to_string(),
        host_user_id: "800".to_string(),
        proxy,
        total_cents: 2000,
        cadence: Cadence::Monthly,
        anchor_day: 12,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 10],
        next_bill_date: CivilDate::new(2026, 4, 12).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");

    // 1. Host opens a price edit session before archiving the plan.
    let open_price_q = callback_query(
        "cb-open-price",
        host.clone(),
        chat_id,
        120,
        &CallbackAction::Edit {
            plan_id: "pln-arch1".to_string(),
            field: "price".to_string(),
        },
    );
    handle_edit_callback(&ctx, &open_price_q, "pln-arch1", "price")
        .await
        .expect("open price session");
    let sess_key = setup_session_key(chat_id, host.id);
    assert!(
        repo.get_setup_session(&sess_key, NOW_ISO)
            .await
            .expect("session")
            .is_some()
    );

    // 2. Host confirms archive of the plan (which proactively clears the matching plan's editplan session).
    let archive_q = callback_query(
        "cb-arch",
        host.clone(),
        chat_id,
        120,
        &CallbackAction::Edit {
            plan_id: "pln-arch1".to_string(),
            field: "archok".to_string(),
        },
    );
    handle_edit_callback(&ctx, &archive_q, "pln-arch1", "archok")
        .await
        .expect("archive plan");
    assert!(
        repo.get_setup_session(&sess_key, NOW_ISO)
            .await
            .expect("session cleared on archive")
            .is_none()
    );

    // 3. Stale reply to earlier price ForceReply is ignored once session is cleared, AND if a stale
    //    session somehow still exists (e.g. archived from another chat), it is rejected as archived.
    let prompt_msg = api.last_prompt_msg(chat_id);
    assert!(
        !handle_setup_text_reply(
            &ctx,
            &group_msg(chat_id, 50, host.clone(), "99.99", Some(prompt_msg.clone())),
        )
        .await
        .expect("no session after archive")
    );
    repo.save_setup_session(
        &sess_key,
        "editplan",
        &format!(
            r#"{{"plan_id":"pln-arch1","prompt_message_id":{}}}"#,
            prompt_msg.message_id
        ),
        "2099-01-01T00:00:00Z",
    )
    .await
    .expect("reseed stale session");
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(chat_id, 51, host.clone(), "99.99", Some(prompt_msg)),
        )
        .await
        .expect("stale price reply")
    );
    assert!(
        repo.get_setup_session(&sess_key, NOW_ISO)
            .await
            .expect("session cleared")
            .is_none()
    );
    let after_reply = repo
        .get_plan("pln-arch1")
        .await
        .expect("get")
        .expect("plan");
    assert_eq!(after_reply.plan.status, PlanStatus::Archived);
    assert_eq!(after_reply.plan.total_cents, 2000);
    let last_msg = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("msg")
        .text
        .clone();
    assert!(
        last_msg.to_lowercase().contains("archived"),
        "expected archived rejection message, got: {last_msg}"
    );

    // 4. Stale resume/pause/price/archive callbacks must all alert & leave plan Archived.
    for field in ["resume", "pause", "price", "archive"] {
        let stale_q = callback_query(
            &format!("cb-stale-{field}"),
            host.clone(),
            chat_id,
            120,
            &CallbackAction::Edit {
                plan_id: "pln-arch1".to_string(),
                field: field.to_string(),
            },
        );
        handle_edit_callback(&ctx, &stale_q, "pln-arch1", field)
            .await
            .expect("stale callback");

        let last_cb = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("answered callback")
            .clone();
        assert_eq!(last_cb.show_alert, Some(true));
        assert!(
            last_cb
                .text
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .contains("archived"),
            "expected archived alert for `{field}`, got: {:?}",
            last_cb.text
        );
    }

    let final_plan = repo
        .get_plan("pln-arch1")
        .await
        .expect("get")
        .expect("plan");
    assert_eq!(final_plan.plan.status, PlanStatus::Archived);
    assert_eq!(final_plan.plan.total_cents, 2000);
    assert!(
        repo.get_setup_session(&sess_key, NOW_ISO)
            .await
            .expect("no new session")
            .is_none()
    );
}

#[tokio::test]
async fn resume_paused_plan_advances_stale_next_bill_date() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX, // 2026-04-01 SGT
        now_iso: NOW_ISO,
    };

    let chat_id = -101002;
    let host = user(810, "Host", Some("host810"));
    let proxy = PayNowProxy::parse("94567890").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-stale".to_string(),
        chat_id: chat_id.to_string(),
        chat_title: None,
        name: "OneDrive".to_string(),
        host_user_id: "810".to_string(),
        proxy,
        total_cents: 1499,
        cadence: Cadence::Monthly,
        anchor_day: 15,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 1, 15).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.update_plan(
        "pln-stale",
        &PlanPatch {
            status: Some(PlanStatus::Paused),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("pause plan");

    let resume_q = callback_query(
        "cb-resume-stale",
        host,
        chat_id,
        130,
        &CallbackAction::Edit {
            plan_id: "pln-stale".to_string(),
            field: "resume".to_string(),
        },
    );
    handle_edit_callback(&ctx, &resume_q, "pln-stale", "resume")
        .await
        .expect("resume stale plan");

    let resumed = repo
        .get_plan("pln-stale")
        .await
        .expect("get")
        .expect("plan");
    assert_eq!(resumed.plan.status, PlanStatus::Active);
    assert_eq!(
        resumed.plan.next_bill_date,
        CivilDate::new(2026, 4, 15).expect("date")
    );
    assert!(resumed.plan.next_bill_date >= ctx.today_sgt());

    let edited = api
        .edited_messages
        .lock()
        .expect("lock")
        .last()
        .expect("edited msg")
        .text
        .clone();
    assert!(
        edited.contains("15 Apr 2026"),
        "expected upcoming bill date in resume message, got: {edited}"
    );
}

#[tokio::test]
async fn snooze_command_includes_paused_plans_and_skips_archived() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -101003;
    let member = user(820, "Alice", Some("alice820"));

    for (id, status) in [
        ("pln-snz-active", PlanStatus::Active),
        ("pln-snz-paused", PlanStatus::Paused),
        ("pln-snz-arch", PlanStatus::Archived),
    ] {
        let proxy = PayNowProxy::parse("95678901").expect("proxy");
        repo.create_plan(&CreatePlanInput {
            id: id.to_string(),
            chat_id: chat_id.to_string(),
            chat_title: None,
            name: id.to_string(),
            host_user_id: "821".to_string(),
            proxy,
            total_cents: 1200,
            cadence: Cadence::Monthly,
            anchor_day: 10,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: true,
            split_seats: None,
            reminder_days: vec![3, 7, 14],
            next_bill_date: CivilDate::new(2026, 4, 10).expect("date"),
            now_iso: NOW_ISO.to_string(),
        })
        .await
        .expect("create plan");
        repo.upsert_plan_member(id, "820", MemberStatus::Active, NOW_ISO)
            .await
            .expect("add member");
        if status != PlanStatus::Active {
            repo.update_plan(
                id,
                &PlanPatch {
                    status: Some(status),
                    ..PlanPatch::default()
                },
                NOW_ISO,
            )
            .await
            .expect("update status");
        }
    }

    handle_command(&ctx, &group_msg(chat_id, 60, member, "/snooze", None))
        .await
        .expect("snooze");

    let expected = Some(ctx.today_sgt().add_days(2).expect("add days"));
    for id in ["pln-snz-active", "pln-snz-paused"] {
        let m = repo.list_plan_members(id).await.expect("members");
        assert_eq!(m[0].snoozed_until_sgt, expected, "expected snooze on {id}");
    }
    let arch_members = repo
        .list_plan_members("pln-snz-arch")
        .await
        .expect("arch members");
    assert_eq!(arch_members[0].snoozed_until_sgt, None);

    let text = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("msg")
        .text
        .clone();
    assert!(
        text.contains("2 plan(s)"),
        "expected 2 snoozed plans, got: {text}"
    );
}

#[tokio::test]
async fn start_qr_deeplink_returns_friendly_message_when_proxy_redacted() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    repo.upsert_user("830", "Host", None, Some(false), None, NOW_ISO)
        .await
        .expect("upsert host");
    let proxy = PayNowProxy::parse("96789012").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-red-dm".to_string(),
        chat_id: "-101004".to_string(),
        chat_title: None,
        name: "Redacted Plan".to_string(),
        host_user_id: "830".to_string(),
        proxy,
        total_cents: 1000,
        cadence: Cadence::Monthly,
        anchor_day: 5,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 5).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-red-dm".to_string(),
        plan_id: "pln-red-dm".to_string(),
        cycle_id: None,
        member_user_id: "831".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 500,
        note: Some("2026-04".to_string()),
        actor_user_id: "830".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("debit");
    repo.update_plan(
        "pln-red-dm",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("archive");
    repo.forget_user("830", NOW_ISO).await.expect("forget host");

    let member = user(831, "Bob", Some("bob831"));
    handle_command(&ctx, &dm_msg(70, member, "/start qr_pln-red-dm"))
        .await
        .expect("redacted qr deeplink should return Ok");

    assert!(api.sent_photos.lock().expect("lock").is_empty());
    let text = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("msg")
        .text
        .clone();
    assert_eq!(text, "This plan's PayNow details have been redacted.");
}

#[tokio::test]
async fn unrelated_non_reply_group_message_during_proxy_step_is_ignored_and_never_deleted() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -101005;
    let host = user(840, "Host", Some("host840"));
    let key = setup_session_key(chat_id, host.id);

    handle_command(&ctx, &group_msg(chat_id, 1, host.clone(), "/newplan", None))
        .await
        .expect("start");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            2,
            host.clone(),
            "Spotify",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("name");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            3,
            host.clone(),
            "18.00",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("total");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-ig-1",
            host.clone(),
            chat_id,
            102,
            &CallbackAction::Setup {
                key: "cad".to_string(),
                value: "monthly".to_string(),
            },
        ),
        "cad",
        "monthly",
    )
    .await
    .expect("cad");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            4,
            host.clone(),
            "15",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("anchor");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-ig-2",
            host.clone(),
            chat_id,
            104,
            &CallbackAction::Setup {
                key: "seat".to_string(),
                value: "yes".to_string(),
            },
        ),
        "seat",
        "yes",
    )
    .await
    .expect("seat");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-ig-2b",
            host.clone(),
            chat_id,
            1045,
            &CallbackAction::Setup {
                key: "seats".to_string(),
                value: "auto".to_string(),
            },
        ),
        "seats",
        "auto",
    )
    .await
    .expect("seats");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-ig-3",
            host.clone(),
            chat_id,
            105,
            &CallbackAction::Setup {
                key: "rnd".to_string(),
                value: "ceil".to_string(),
            },
        ),
        "rnd",
        "ceil",
    )
    .await
    .expect("rnd");

    let proxy_prompt = api.last_prompt_msg(chat_id);
    let sent_before = api.sent_messages.lock().expect("lock").len();

    // Casual non-reply message from host during Step 7 (Proxy) MUST be ignored & NEVER deleted!
    let consumed_non_reply = handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            50,
            host.clone(),
            "hold on checking my number",
            None,
        ),
    )
    .await
    .expect("non-reply");
    assert!(!consumed_non_reply);

    // Reply to a different message ID MUST also be ignored & NEVER deleted!
    let unrelated_msg = group_msg(chat_id, 49, host.clone(), "lunch?", None);
    let consumed_wrong_reply = handle_setup_text_reply(
        &ctx,
        &group_msg(chat_id, 51, host.clone(), "sure", Some(unrelated_msg)),
    )
    .await
    .expect("wrong reply");
    assert!(!consumed_wrong_reply);

    assert!(api.deleted_messages.lock().expect("lock").is_empty());
    assert_eq!(api.sent_messages.lock().expect("lock").len(), sent_before);
    assert!(
        repo.get_setup_session(&key, NOW_ISO)
            .await
            .expect("session")
            .is_some()
    );

    // Direct reply to the Step 7 prompt succeeds and deletes ONLY message 52.
    let consumed_real_reply = handle_setup_text_reply(
        &ctx,
        &group_msg(chat_id, 52, host, "91234567", Some(proxy_prompt)),
    )
    .await
    .expect("real reply");
    assert!(consumed_real_reply);
    assert_eq!(
        api.deleted_messages.lock().expect("lock").as_slice(),
        &[(chat_id.to_string(), 52)]
    );
}

#[tokio::test]
async fn start_qr_deeplink_blocks_non_member_idor_without_leaking_plan_name() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-secret".to_string(),
        chat_id: "-101006".to_string(),
        chat_title: None,
        name: "Secret Family Vault".to_string(),
        host_user_id: "850".to_string(),
        proxy,
        total_cents: 2400,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");

    let outsider = user(909, "Eve", Some("eve"));
    handle_command(&ctx, &dm_msg(1, outsider, "/start qr_pln-secret"))
        .await
        .expect("idor check");

    assert!(api.sent_photos.lock().expect("lock").is_empty());
    let text = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("msg")
        .text
        .clone();
    assert_eq!(text, "Plan not found.");
    assert!(!api.all_outbound_text().contains("Secret Family Vault"));
}

#[tokio::test]
async fn export_in_private_chat_returns_guidance_instead_of_empty_csv() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let alice = user(860, "Alice", Some("alice"));
    handle_command(&ctx, &dm_msg(1, alice, "/export"))
        .await
        .expect("dm export");

    assert!(api.sent_documents.lock().expect("lock").is_empty());
    let text = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("msg")
        .text
        .clone();
    assert_eq!(
        text,
        "No DM plans found. Run /export in your group chat to download its CSV."
    );
}

#[tokio::test]
async fn dm_first_newplan_join_link_billnow_qr_and_dm_settlement_end_to_end() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX, // 2026-04-01 SGT
        now_iso: NOW_ISO,
    };

    let host = user(1000, "Host <SG>", Some("hostsg"));
    let friend = user(2000, "Alice & Co", Some("aliceco"));
    let raw_mobile = "98765432";

    // 1. Host runs /start and /newplan directly in private DM (no group chat needed!).
    handle_command(&ctx, &dm_msg(1, host.clone(), "/start"))
        .await
        .expect("host start");
    handle_command(&ctx, &dm_msg(2, host.clone(), "/newplan"))
        .await
        .expect("dm newplan start");
    handle_setup_text_reply(&ctx, &dm_msg(3, host.clone(), "Spotify <Duo>"))
        .await
        .expect("name");
    handle_setup_text_reply(&ctx, &dm_msg(4, host.clone(), "16.00"))
        .await
        .expect("total");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-dm-cad",
            host.clone(),
            host.id,
            102,
            &CallbackAction::Setup {
                key: "cad".to_string(),
                value: "monthly".to_string(),
            },
        ),
        "cad",
        "monthly",
    )
    .await
    .expect("cad");
    handle_setup_text_reply(&ctx, &dm_msg(5, host.clone(), "15"))
        .await
        .expect("anchor");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-dm-seat",
            host.clone(),
            host.id,
            104,
            &CallbackAction::Setup {
                key: "seat".to_string(),
                value: "yes".to_string(),
            },
        ),
        "seat",
        "yes",
    )
    .await
    .expect("seat");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-dm-seats",
            host.clone(),
            host.id,
            1045,
            &CallbackAction::Setup {
                key: "seats".to_string(),
                value: "auto".to_string(),
            },
        ),
        "seats",
        "auto",
    )
    .await
    .expect("seats");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-dm-rnd",
            host.clone(),
            host.id,
            105,
            &CallbackAction::Setup {
                key: "rnd".to_string(),
                value: "ceil".to_string(),
            },
        ),
        "rnd",
        "ceil",
    )
    .await
    .expect("rnd");
    handle_setup_text_reply(&ctx, &dm_msg(6, host.clone(), raw_mobile))
        .await
        .expect("proxy");

    let plans = repo.list_plans_for_user("1000").await.expect("host plans");
    assert_eq!(plans.len(), 1);
    let plan_id = plans[0].plan.id.clone();
    assert_eq!(plans[0].plan.chat_id, "1000");
    assert_eq!(
        plans[0].plan.next_bill_date,
        CivilDate::new(2026, 4, 15).expect("date")
    );

    // Verify DM created card shows native Copy Invite + Share Link, Preview QR, Bill Now, My Plans, Edit (zero raw https://t.me/ text).
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let card = msgs.last().expect("created card");
        let expected_link = format!("https://t.me/CenvyBot?start=join_{plan_id}");
        assert!(
            !card.text.contains("https://t.me/"),
            "DM card must not dump raw https://t.me/ URL text: {}",
            card.text
        );
        assert!(card.text.contains("Spotify &lt;Duo&gt;"));
        assert!(card.text.contains("Bill Now"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &card.reply_markup else {
            panic!("expected keyboard on DM created card");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(btns.iter().any(|b| {
            b.text.contains("Copy Invite Link")
                && b.copy_text
                    == Some(CopyTextButton {
                        text: expected_link.clone(),
                    })
        }));
        assert!(btns.iter().any(|b| {
            b.text.contains("Share Link")
                && b.url
                    .as_deref()
                    .is_some_and(|u| u.starts_with("https://t.me/share/url?url="))
        }));
        assert!(btns.iter().any(|b| {
            b.text == "💳 Preview QR"
                && b.callback_data.as_deref().and_then(decode_callback)
                    == Some(CallbackAction::Qr {
                        plan_id: plan_id.clone(),
                    })
        }));
        assert!(btns.iter().any(|b| {
            b.text == "🧾 Bill Now"
                && b.callback_data.as_deref().and_then(decode_callback)
                    == Some(CallbackAction::BillNow {
                        plan_id: plan_id.clone(),
                    })
        }));
        assert!(btns.iter().any(|b| {
            b.text == "📊 My Plans"
                && b.callback_data.as_deref().and_then(decode_callback)
                    == Some(CallbackAction::Nav {
                        target: "status".to_string(),
                    })
        }));
        assert!(btns.iter().any(|b| {
            b.text == "⚙️ Edit"
                && b.callback_data.as_deref().and_then(decode_callback)
                    == Some(CallbackAction::Nav {
                        target: "edit".to_string(),
                    })
        }));
    }

    // 2. Host running /billnow before anyone joins gives helpful invite button guard (no raw URL text).
    handle_command(&ctx, &dm_msg(7, host.clone(), "/billnow"))
        .await
        .expect("billnow empty");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("msg");
        assert!(last.text.contains("No members joined"));
        assert!(!last.text.contains("https://t.me/"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &last.reply_markup else {
            panic!("expected invite buttons on /billnow 0-members guard");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(btns.iter().any(|b| {
            b.copy_text
                == Some(CopyTextButton {
                    text: format!("https://t.me/CenvyBot?start=join_{plan_id}"),
                })
        }));
        assert!(btns.iter().any(|b| {
            b.url
                .as_deref()
                .is_some_and(|u| u.starts_with("https://t.me/share/url?url="))
        }));
    }

    // 3. Host opening their own join link gets native copy/share invite buttons.
    handle_command(
        &ctx,
        &dm_msg(8, host.clone(), &format!("/start join_{plan_id}")),
    )
    .await
    .expect("host join link");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("msg");
        assert!(last.text.contains("You host <b>Spotify &lt;Duo&gt;</b>"));
        assert!(!last.text.contains("https://t.me/"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &last.reply_markup else {
            panic!("expected invite buttons when host opens own join link");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(btns.iter().any(|b| {
            b.copy_text
                == Some(CopyTextButton {
                    text: format!("https://t.me/CenvyBot?start=join_{plan_id}"),
                })
        }));
    }

    // 4. Friend taps invite link `/start join_<plan_id>` -> joins plan, DM enabled, host notified!
    let msgs_before_join = api.sent_messages.lock().expect("lock").len();
    handle_command(
        &ctx,
        &dm_msg(9, friend.clone(), &format!("/start join_{plan_id}")),
    )
    .await
    .expect("friend join");

    let saved_friend = repo
        .get_user("2000")
        .await
        .expect("get friend")
        .expect("exists");
    assert!(saved_friend.dm_enabled);
    let members = repo.list_plan_members(&plan_id).await.expect("members");
    assert!(
        members
            .iter()
            .any(|m| m.user_id == "2000" && m.status == MemberStatus::Active)
    );

    {
        let msgs = api.sent_messages.lock().expect("lock");
        let new_msgs = &msgs[msgs_before_join..];
        assert_eq!(new_msgs.len(), 2);
        // Friend welcome card
        assert_eq!(new_msgs[0].chat_id.as_deref(), Some("2000"));
        assert!(
            new_msgs[0]
                .text
                .contains("✅ Joined <b>Spotify &lt;Duo&gt;</b>")
        );
        assert!(new_msgs[0].text.contains("DM reminders are ON"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &new_msgs[0].reply_markup else {
            panic!("expected buttons on join card");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(btns.iter().any(|b| b.text == "💳 My PayNow QR"));
        assert!(btns.iter().any(|b| b.text == "✅ I Paid"));
        // Host join notification
        assert_eq!(new_msgs[1].chat_id.as_deref(), Some("1000"));
        assert!(
            new_msgs[1]
                .text
                .contains("🙋 <b>Alice &amp; Co</b> joined <b>Spotify &lt;Duo&gt;</b>.")
        );
    }

    // 5. Host runs `/billnow` in DM -> bills 2026-04, advances next_bill_date to 2026-05-15,
    //    and sends saveable PayNow QR PNG directly to Alice's DM!
    handle_command(&ctx, &dm_msg(10, host.clone(), "/billnow"))
        .await
        .expect("billnow");

    let updated_plan = repo
        .get_plan(&plan_id)
        .await
        .expect("get plan")
        .expect("exists");
    assert_eq!(updated_plan.plan.cycle_count, 1);
    assert_eq!(
        updated_plan.plan.next_bill_date,
        CivilDate::new(2026, 5, 15).expect("advanced to May 15 so Apr 15 won't double-bill")
    );

    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].chat_id.as_deref(), Some("2000"));
        assert_eq!(photos[0].ephemeral, None);
        assert!(photos[0].photo_png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let cap = photos[0].caption.as_deref().unwrap_or("");
        assert!(cap.contains("Spotify &lt;Duo&gt;"));
        assert!(cap.contains("2026-04"));
        assert!(cap.contains("S$8.00"));
        assert!(cap.contains("+65 **** 5432"));
        assert!(cap.contains("Save to gallery"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &photos[0].reply_markup else {
            panic!("expected I Paid button on DM QR photo");
        };
        assert!(
            kb.inline_keyboard
                .iter()
                .flatten()
                .any(|b| b.text == "✅ I Paid S$8.00")
        );
    }

    // Duplicate `/billnow` for the same cycle is cleanly rejected.
    handle_command(&ctx, &dm_msg(11, host.clone(), "/billnow"))
        .await
        .expect("duplicate billnow");
    {
        let last = api
            .sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .clone();
        assert!(last.contains("already billed for <code>2026-04</code>"));
    }

    // 6. Friend taps `✅ I Paid` in DM -> host gets confirmation card in DM -> host taps `✓ Confirm` -> friend gets confirmation DM!
    let msgs_before_paid = api.sent_messages.lock().expect("lock").len();
    let paid_cq = callback_query(
        "cb-friend-paid",
        friend.clone(),
        friend.id,
        500,
        &CallbackAction::Paid {
            plan_id: plan_id.clone(),
        },
    );
    handle_callback_query(&paid_cq, &ctx)
        .await
        .expect("friend taps I Paid in DM");

    {
        let msgs = api.sent_messages.lock().expect("lock");
        let new_msgs = &msgs[msgs_before_paid..];
        assert_eq!(new_msgs.len(), 2);
        assert_eq!(new_msgs[0].chat_id.as_deref(), Some("1000"));
        assert!(new_msgs[0].text.contains("S$8.00"));
        assert_eq!(new_msgs[1].chat_id.as_deref(), Some("2000"));
        assert!(new_msgs[1].text.contains("Screenshot is optional"));
    }
    let pending = repo.list_pending_claims(&plan_id).await.expect("pending");
    assert_eq!(pending.len(), 1);
    let claim_id = pending[0].id.clone();

    let confirm_step1_cq = callback_query(
        "cb-host-confirm-1",
        host.clone(),
        host.id,
        501,
        &CallbackAction::ConfirmClaim {
            claim_id: claim_id.clone(),
        },
    );
    handle_callback_query(&confirm_step1_cq, &ctx)
        .await
        .expect("host confirm step 1 in DM");

    let msgs_before_confirm = api.sent_messages.lock().expect("lock").len();
    let confirm_cq = callback_query(
        "cb-host-confirm-2",
        host.clone(),
        host.id,
        501,
        &CallbackAction::ConfirmClaimStep2 { claim_id },
    );
    handle_callback_query(&confirm_cq, &ctx)
        .await
        .expect("host confirms step 2 in DM");

    let entries = repo.list_ledger_entries(&plan_id).await.expect("entries");
    let balances = compute_member_balances(&entries).expect("balances");
    assert_eq!(balances.get("2000").copied(), Some(0));

    {
        let msgs = api.sent_messages.lock().expect("lock");
        let new_msgs = &msgs[msgs_before_confirm..];
        assert_eq!(new_msgs.len(), 1);
        assert_eq!(new_msgs[0].chat_id.as_deref(), Some("2000"));
        assert_eq!(
            new_msgs[0].text,
            "✅ Confirmed: <b>S$8.00</b> for <b>Spotify &lt;Duo&gt;</b>."
        );
    }

    // Raw mobile digits never leaked anywhere across the entire DM flow!
    assert!(!api.all_outbound_text().contains(raw_mobile));
}

#[tokio::test]
async fn dm_status_snooze_and_billnow_multi_plan_guards() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let alice = user(3001, "Alice", Some("alice3001"));
    let bob = user(3002, "Bob", Some("bob3002"));

    repo.upsert_user(
        "3001",
        "Alice",
        Some("alice3001"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("alice");
    repo.upsert_user(
        "3002",
        "Bob",
        Some("bob3002"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("bob");

    // Alice hosts 2 DM plans and joined 1 group plan hosted by Bob.
    for (id, name, chat_id, host_id) in [
        ("pln-dm-a", "Netflix", "3001", "3001"),
        ("pln-dm-b", "Disney+", "3001", "3001"),
        ("pln-grp-c", "iCloud", "-100900", "3002"),
    ] {
        let proxy = PayNowProxy::parse("91234567").expect("proxy");
        repo.create_plan(&CreatePlanInput {
            id: id.to_string(),
            chat_id: chat_id.to_string(),
            chat_title: None,
            name: name.to_string(),
            host_user_id: host_id.to_string(),
            proxy,
            total_cents: 1200,
            cadence: Cadence::Monthly,
            anchor_day: 10,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: true,
            split_seats: None,
            reminder_days: vec![3, 7, 14],
            next_bill_date: CivilDate::new(2026, 4, 10).expect("date"),
            now_iso: NOW_ISO.to_string(),
        })
        .await
        .expect("create plan");
        repo.upsert_plan_member(id, "3001", MemberStatus::Active, NOW_ISO)
            .await
            .expect("add alice");
        if host_id == "3001" {
            repo.upsert_plan_member(id, "3002", MemberStatus::Active, NOW_ISO)
                .await
                .expect("add bob");
        }
    }

    // 1. `/status` in DM shows ALL 3 plans with decluttered host buttons (Bill Now, Members, Manage) and zero raw https://t.me/ text.
    handle_command(&ctx, &dm_msg(1, alice.clone(), "/status"))
        .await
        .expect("dm status");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let status = msgs.last().expect("status msg");
        assert!(status.text.contains("Netflix"));
        assert!(status.text.contains("Disney+"));
        assert!(status.text.contains("iCloud"));
        assert!(
            !status.text.contains("?start=join_"),
            "/status must not dump raw invite links in message text: {}",
            status.text
        );
        assert!(
            status
                .text
                .contains(r#"<a href="https://t.me/alice3001">Alice</a> — Host"#)
        );
        assert!(
            status
                .text
                .contains(r#"<a href="https://t.me/bob3002">Bob</a> — Unbilled"#)
        );
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &status.reply_markup else {
            panic!("expected keyboard on dm /status");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(btns.iter().any(|b| {
            b.callback_data.as_deref().and_then(decode_callback)
                == Some(CallbackAction::Edit {
                    plan_id: "pln-dm-a".to_string(),
                    field: "menu".to_string(),
                })
        }));
        assert!(btns.iter().any(|b| {
            b.callback_data.as_deref().and_then(decode_callback)
                == Some(CallbackAction::Edit {
                    plan_id: "pln-dm-b".to_string(),
                    field: "menu".to_string(),
                })
        }));
        assert!(!btns.iter().any(|b| {
            b.callback_data.as_deref().and_then(decode_callback)
                == Some(CallbackAction::Edit {
                    plan_id: "pln-grp-c".to_string(),
                    field: "menu".to_string(),
                })
        }));
        assert!(btns.iter().any(|b| {
            b.callback_data.as_deref().and_then(decode_callback)
                == Some(CallbackAction::BillNow {
                    plan_id: "pln-dm-a".to_string(),
                })
        }));
        assert!(
            !btns.iter().any(|b| b.text.contains("DM On")),
            "DM /status should omit group DM On button"
        );
    }

    // 2. `/snooze` in DM snoozes all 3 non-archived active memberships across DM and group plans.
    handle_command(&ctx, &dm_msg(2, alice.clone(), "/snooze"))
        .await
        .expect("dm snooze");
    let expected_snooze = Some(ctx.today_sgt().add_days(2).expect("add days"));
    for id in ["pln-dm-a", "pln-dm-b", "pln-grp-c"] {
        let members = repo.list_plan_members(id).await.expect("members");
        let alice_row = members.iter().find(|m| m.user_id == "3001").expect("alice");
        assert_eq!(alice_row.snoozed_until_sgt, expected_snooze);
    }
    assert!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .contains("3 plan(s)")
    );

    // 3. `/billnow` with multiple active hosted plans requires plan name; specifying `Disney+` bills only Disney+.
    handle_command(&ctx, &dm_msg(3, alice.clone(), "/billnow"))
        .await
        .expect("billnow ambiguous");
    {
        let last = api
            .sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .clone();
        assert!(last.contains("Specify a plan"));
        assert!(last.contains("Netflix"));
        assert!(last.contains("Disney+"));
    }

    handle_command(&ctx, &dm_msg(4, alice, "/billnow disney+"))
        .await
        .expect("billnow named");
    assert_eq!(
        repo.get_plan("pln-dm-b")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .cycle_count,
        1
    );
    assert_eq!(
        repo.get_plan("pln-dm-a")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .cycle_count,
        0
    );

    // 4. Carol has no active hosted plans anywhere -> `/billnow` in DM returns friendly guard.
    let carol = user(3003, "Carol", Some("carol"));
    handle_command(&ctx, &dm_msg(5, carol, "/billnow"))
        .await
        .expect("carol billnow");
    assert!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .contains("No active plans you host here")
    );

    // 5. `/start join_<missing>` and `/start join_<archived>` return clean errors.
    handle_command(&ctx, &dm_msg(6, bob.clone(), "/start join_nonexistent"))
        .await
        .expect("missing join");
    assert_eq!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text,
        "Plan not found."
    );

    repo.update_plan(
        "pln-dm-a",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("archive pln-dm-a");
    handle_command(&ctx, &dm_msg(7, bob, "/start join_pln-dm-a"))
        .await
        .expect("archived join");
    assert_eq!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text,
        "This plan is archived."
    );
}

#[tokio::test]
async fn prompts_use_generalized_examples_without_brand_names() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -102001;
    let host = user(4001, "Host", Some("host4001"));

    // 1. /newplan Step 1/7 & Step 2/7 & invalid SGD retry
    handle_command(&ctx, &group_msg(chat_id, 1, host.clone(), "/newplan", None))
        .await
        .expect("newplan");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let step1 = &msgs.last().expect("step1").text;
        assert!(step1.contains("Family Plan"));
        assert!(step1.contains("Cloud Storage"));
        assert!(!step1.contains("Spotify"));
    }

    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            2,
            host.clone(),
            "Shared Fibre",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("step 1 name");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let step2 = &msgs.last().expect("step2").text;
        assert!(step2.contains("15.00"));
        assert!(!step2.contains("20.98"));
    }

    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            3,
            host.clone(),
            "not-a-price",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("invalid total retry");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let retry = &msgs.last().expect("retry").text;
        assert!(retry.contains("15.00"));
        assert!(retry.contains("20"));
        assert!(!retry.contains("20.98"));
    }

    // 2. /credit usage errors use generic examples
    handle_command(&ctx, &dm_msg(4, host.clone(), "/credit 15.00"))
        .await
        .expect("dm credit");
    handle_command(
        &ctx,
        &group_msg(chat_id, 5, host.clone(), "/credit 15.00", None),
    )
    .await
    .expect("group credit no reply");
    let target_msg = group_msg(chat_id, 6, user(4002, "Bob", None), "paid", None);
    handle_command(
        &ctx,
        &group_msg(chat_id, 7, host.clone(), "/credit nope", Some(target_msg)),
    )
    .await
    .expect("credit invalid amt");

    let all = api.all_outbound_text();
    assert!(!all.contains("Spotify"));
    assert!(!all.contains("20.98"));
    assert!(!all.contains("21.00"));
    assert!(all.contains("/credit 15.00"));
    assert!(all.contains("/credit 15.00 Family Plan"));

    // 3. /editplan invalid SGD retry uses generic 20.00
    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-gen1".to_string(),
        chat_id: chat_id.to_string(),
        chat_title: None,
        name: "Family Plan".to_string(),
        host_user_id: "4001".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");

    let price_q = callback_query(
        "cb-gen-pr",
        host.clone(),
        chat_id,
        100,
        &CallbackAction::Edit {
            plan_id: "pln-gen1".to_string(),
            field: "price".to_string(),
        },
    );
    handle_edit_callback(&ctx, &price_q, "pln-gen1", "price")
        .await
        .expect("price cb");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            8,
            host,
            "bad-price",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("editplan bad price");
    let edit_retry = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("msg")
        .text
        .clone();
    assert!(edit_retry.contains("20.00"));
    assert!(!edit_retry.contains("25.98"));
}

#[tokio::test]
async fn group_commands_send_private_ephemeral_replies_with_fallback_while_shared_events_stay_global()
 {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -102002;
    let host = user(5001, "Host", Some("host5001"));
    let member = user(5002, "Alice", Some("alice5002"));

    repo.upsert_user(
        "5001",
        "Host",
        Some("host5001"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user(
        "5002",
        "Alice",
        Some("alice5002"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("member");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-priv1".to_string(),
        chat_id: chat_id.to_string(),
        chat_title: None,
        name: "Family Plan".to_string(),
        host_user_id: "5001".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-priv1", "5001", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-priv1", "5002", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice member");

    let expected_eph = |uid: i64| {
        Some(EphemeralMessageParameters {
            receiver_user_id: Some(uid),
            callback_query_id: None,
            replace_callback_query_message: None,
        })
    };

    // Private commands in group must set ephemeral receiver_user_id == Some(caller_id).
    for (idx, cmd) in [
        "/start",
        "/help",
        "/status",
        "/editplan",
        "/snooze",
        "/forget",
        "/cancel",
    ]
    .iter()
    .enumerate()
    {
        handle_command(
            &ctx,
            &group_msg(chat_id, 10 + idx as i64, host.clone(), cmd, None),
        )
        .await
        .expect("private command");
        let msgs = api.sent_messages.lock().expect("lock");
        let sent = msgs.last().expect("sent msg");
        assert_eq!(
            sent.ephemeral,
            expected_eph(host.id),
            "command {cmd} in group must be ephemeral private to caller"
        );
    }

    // /export in group tries ephemeral sendDocument with receiver_user_id == Some(caller_id).
    handle_command(&ctx, &group_msg(chat_id, 20, host.clone(), "/export", None))
        .await
        .expect("export ephemeral");
    {
        let docs = api.sent_documents.lock().expect("lock");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].chat_id, chat_id.to_string());
        assert_eq!(docs[0].ephemeral, expected_eph(host.id));
    }

    // Global shared events in group: /billnow summary and /credit confirmation MUST remain global (ephemeral: None)!
    handle_command(
        &ctx,
        &group_msg(chat_id, 21, host.clone(), "/billnow", None),
    )
    .await
    .expect("billnow global");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let bill_card = msgs.last().expect("bill card");
        assert_eq!(bill_card.chat_id.as_deref(), Some("-102002"));
        assert_eq!(
            bill_card.ephemeral, None,
            "/billnow summary card must be global in group"
        );
    }

    let member_msg = group_msg(chat_id, 22, member.clone(), "prepaid", None);
    handle_command(
        &ctx,
        &group_msg(chat_id, 23, host.clone(), "/credit 15.00", Some(member_msg)),
    )
    .await
    .expect("credit global");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let credit_card = msgs.last().expect("credit card");
        assert_eq!(credit_card.chat_id.as_deref(), Some("-102002"));
        assert_eq!(
            credit_card.ephemeral, None,
            "/credit confirmation must be global in group"
        );
    }

    // Fallback when ephemeral fails:
    // 1) For informational reply (/help) with dm_enabled == true -> falls back to DM!
    api.fail_ephemeral_message.store(true, Ordering::Relaxed);
    let before = api.sent_messages.lock().expect("lock").len();
    handle_command(&ctx, &group_msg(chat_id, 30, member.clone(), "/help", None))
        .await
        .expect("help dm fallback");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let added = &msgs[before..];
        assert_eq!(added.len(), 2);
        assert_eq!(added[0].ephemeral, expected_eph(member.id));
        assert_eq!(added[1].ephemeral, None);
        assert_eq!(added[1].chat_id.as_deref(), Some("5002"));
    }

    // 2) For /help when DM also returns 403 -> auto-disables dm_enabled & falls back to normal group message!
    api.fail_dm_403.store(true, Ordering::Relaxed);
    let before_403 = api.sent_messages.lock().expect("lock").len();
    handle_command(&ctx, &group_msg(chat_id, 31, member.clone(), "/help", None))
        .await
        .expect("help group fallback");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let added = &msgs[before_403..];
        assert_eq!(added.len(), 3);
        assert_eq!(added[0].ephemeral, expected_eph(member.id));
        assert_eq!(added[1].chat_id.as_deref(), Some("5002"));
        assert_eq!(added[2].chat_id.as_deref(), Some("-102002"));
        assert_eq!(added[2].ephemeral, None);
    }
    assert!(
        !repo
            .get_user("5002")
            .await
            .expect("get member")
            .expect("exists")
            .dm_enabled
    );

    // 3) For /newplan (ForceReply prompt) -> sends a normal non-ephemeral group ForceReply directly
    //    so Telegram returns a valid message_id for Privacy-Mode-ON replies!
    api.fail_dm_403.store(false, Ordering::Relaxed);
    let before_np = api.sent_messages.lock().expect("lock").len();
    handle_command(
        &ctx,
        &group_msg(chat_id, 32, host.clone(), "/newplan", None),
    )
    .await
    .expect("newplan group force reply");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let added = &msgs[before_np..];
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].chat_id.as_deref(), Some("-102002"));
        assert_eq!(added[0].ephemeral, None);
        assert_eq!(
            added[0].reply_markup,
            Some(ReplyMarkup::ForceReply(ForceReply {
                force_reply: true,
                selective: true,
            }))
        );
    }

    // 4) For /export when ephemeral document fails -> falls back to DM for dm_enabled host!
    api.fail_ephemeral_document.store(true, Ordering::Relaxed);
    let docs_before = api.sent_documents.lock().expect("lock").len();
    handle_command(&ctx, &group_msg(chat_id, 33, host.clone(), "/export", None))
        .await
        .expect("export dm fallback");
    {
        let docs = api.sent_documents.lock().expect("lock");
        let added = &docs[docs_before..];
        assert_eq!(added.len(), 2);
        assert_eq!(added[0].ephemeral, expected_eph(host.id));
        assert_eq!(added[1].chat_id, "5001");
        assert_eq!(added[1].ephemeral, None);
    }
}

#[tokio::test]
async fn nav_and_billnow_callbacks_work_end_to_end_including_non_host_rejection() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -102003;
    let host = user(6001, "Host", Some("host6001"));
    let member = user(6002, "Bob", Some("bob6002"));

    // 1. Nav::new starts /newplan in group with a non-ephemeral selective ForceReply + user mention!
    let nav_new = callback_query(
        "cb-nav-new",
        host.clone(),
        chat_id,
        10,
        &CallbackAction::Nav {
            target: "new".to_string(),
        },
    );
    handle_callback_query(&nav_new, &ctx)
        .await
        .expect("nav:new");
    let key = setup_session_key(chat_id, host.id);
    assert!(
        repo.get_setup_session(&key, NOW_ISO)
            .await
            .expect("sess")
            .is_some()
    );
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let sent = msgs.last().expect("step 1");
        assert!(sent.text.contains("<b>1/8</b>"));
        assert!(sent.text.contains("tg://user?id=6001"));
        assert_eq!(sent.ephemeral, None);
        assert_eq!(
            sent.reply_markup,
            Some(ReplyMarkup::ForceReply(ForceReply {
                force_reply: true,
                selective: true,
            }))
        );
    }

    // 2. Nav::cancel cancels setup session privately via callback_query_id ephemeral!
    let nav_cancel = callback_query(
        "cb-nav-cancel",
        host.clone(),
        chat_id,
        11,
        &CallbackAction::Nav {
            target: "cancel".to_string(),
        },
    );
    handle_callback_query(&nav_cancel, &ctx)
        .await
        .expect("nav:cancel");
    assert!(
        repo.get_setup_session(&key, NOW_ISO)
            .await
            .expect("sess cleared")
            .is_none()
    );
    assert_eq!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text,
        "Setup cancelled."
    );

    // 3. Nav::status when empty shows "No active plans yet." + [ ➕ New Plan ] button privately via callback_query_id!
    let nav_status_empty = callback_query(
        "cb-nav-status-empty",
        host.clone(),
        chat_id,
        12,
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    );
    handle_callback_query(&nav_status_empty, &ctx)
        .await
        .expect("nav:status empty");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let sent = msgs.last().expect("status");
        assert_eq!(sent.text, "No active plans yet.");
        assert_eq!(sent.chat_id, None);
        assert_eq!(
            sent.ephemeral,
            Some(EphemeralMessageParameters {
                receiver_user_id: None,
                callback_query_id: Some("cb-nav-status-empty".to_string()),
                replace_callback_query_message: None,
            })
        );
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &sent.reply_markup else {
            panic!("expected New Plan button on empty status");
        };
        assert!(
            kb.inline_keyboard
                .iter()
                .flatten()
                .any(|b| b.text.contains("New Plan"))
        );
    }

    // Seed an active plan with host & member.
    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-cb-bill".to_string(),
        chat_id: chat_id.to_string(),
        chat_title: None,
        name: "Cloud Storage".to_string(),
        host_user_id: "6001".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-cb-bill", "6001", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-cb-bill", "6002", MemberStatus::Active, NOW_ISO)
        .await
        .expect("bob member");

    // 4. Non-host tapping BillNow is rejected with alert "Only the host can bill." and zero cycles created!
    let non_host_bill = callback_query(
        "cb-bill-unauth",
        member.clone(),
        chat_id,
        13,
        &CallbackAction::BillNow {
            plan_id: "pln-cb-bill".to_string(),
        },
    );
    handle_callback_query(&non_host_bill, &ctx)
        .await
        .expect("non-host bill");
    {
        let answers = api.answered_callbacks.lock().expect("lock");
        let last = answers.last().expect("answer");
        assert_eq!(last.show_alert, Some(true));
        assert_eq!(last.text.as_deref(), Some("Only the host can bill."));
    }
    assert_eq!(
        repo.get_plan("pln-cb-bill")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .cycle_count,
        0
    );

    // 5. Host tapping BillNow bills the cycle and posts the global billing summary card!
    let host_bill = callback_query(
        "cb-bill-ok",
        host.clone(),
        chat_id,
        14,
        &CallbackAction::BillNow {
            plan_id: "pln-cb-bill".to_string(),
        },
    );
    handle_callback_query(&host_bill, &ctx)
        .await
        .expect("host bill");
    assert_eq!(
        repo.get_plan("pln-cb-bill")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .cycle_count,
        1
    );
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let card = msgs.last().expect("bill card");
        assert_eq!(card.chat_id.as_deref(), Some("-102003"));
        assert_eq!(card.ephemeral, None);
        assert!(card.text.contains("Cloud Storage"));
        assert!(card.text.contains("S$15.00"));
    }

    // 6. Nav::help and Nav::edit both reply privately in group!
    for (cq_id, target, expected_snippet) in [
        ("cb-nav-help", "help", "<b>Commands</b>"),
        ("cb-nav-edit", "edit", "<b>Manage Plan</b>"),
    ] {
        let q = callback_query(
            cq_id,
            host.clone(),
            chat_id,
            15,
            &CallbackAction::Nav {
                target: target.to_string(),
            },
        );
        handle_callback_query(&q, &ctx).await.expect("nav");
        let msgs = api.sent_messages.lock().expect("lock");
        let sent = msgs.last().expect("msg");
        assert!(sent.text.contains(expected_snippet));
        assert_eq!(sent.chat_id, None);
        assert_eq!(
            sent.ephemeral,
            Some(EphemeralMessageParameters {
                receiver_user_id: None,
                callback_query_id: Some(cq_id.to_string()),
                replace_callback_query_message: None,
            })
        );
    }
}

#[tokio::test]
async fn dm_edit_group_plan_end_to_end_and_cross_group_blocked() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_a = -109001;
    let group_b = -109002;
    let host = user(9001, "Host", Some("host9001"));
    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-grp-edit".to_string(),
        chat_id: group_a.to_string(),
        chat_title: None,
        name: "Family Plan".to_string(),
        host_user_id: "9001".to_string(),
        proxy,
        total_cents: 1800,
        cadence: Cadence::Monthly,
        anchor_day: 10,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 10).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create group plan");

    // 1. DM `/status` renders `⚙️ Manage` pointing directly to `Edit { plan_id, field: "menu" }`
    //    and omits dead `✅ I Paid` for the host!
    handle_command(&ctx, &dm_msg(1, host.clone(), "/status"))
        .await
        .expect("dm status");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("status msg");
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &last.reply_markup else {
            panic!("expected inline keyboard");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(btns.iter().any(|b| {
            b.text == "⚙️ Manage"
                && b.callback_data.as_deref().and_then(decode_callback)
                    == Some(CallbackAction::Edit {
                        plan_id: "pln-grp-edit".to_string(),
                        field: "menu".to_string(),
                    })
        }));
        assert!(btns.iter().any(|b| b.text == "💳 Preview QR"));
        assert!(!btns.iter().any(|b| b.text.contains("I Paid")));
    }

    // 2. Tapping `⚙️ Manage` (`field: "menu"`) in DM opens that group plan's manage hub!
    let edit_menu_q = callback_query(
        "cb-dm-edit-menu",
        host.clone(),
        host.id,
        10,
        &CallbackAction::Edit {
            plan_id: "pln-grp-edit".to_string(),
            field: "menu".to_string(),
        },
    );
    handle_callback_query(&edit_menu_q, &ctx)
        .await
        .expect("edit menu in dm");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let last = edits.last().expect("edit menu edited in place");
        assert!(last.text.contains("<b>Manage Plan</b>"));
        assert!(last.text.contains("Family Plan"));
        assert!(last.text.contains("S$18.00"));
    }

    // 3. DM `/editplan` also finds group-hosted plans!
    handle_command(&ctx, &dm_msg(2, host.clone(), "/editplan"))
        .await
        .expect("dm editplan");
    assert!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .contains("Family Plan")
    );

    // 4. DM price edit + reply updates the group-hosted plan's price!
    let price_q = callback_query(
        "cb-dm-price",
        host.clone(),
        host.id,
        11,
        &CallbackAction::Edit {
            plan_id: "pln-grp-edit".to_string(),
            field: "price".to_string(),
        },
    );
    handle_callback_query(&price_q, &ctx)
        .await
        .expect("dm price cb");
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(3, host.clone(), "24.50"))
            .await
            .expect("dm price reply")
    );
    assert_eq!(
        repo.get_plan("pln-grp-edit")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .total_cents,
        2450
    );

    // 5. Cross-group edit (group_b trying to edit group_a's plan) MUST still be blocked!
    let cross_grp_q = callback_query(
        "cb-cross-grp",
        host.clone(),
        group_b,
        12,
        &CallbackAction::Edit {
            plan_id: "pln-grp-edit".to_string(),
            field: "pause".to_string(),
        },
    );
    handle_callback_query(&cross_grp_q, &ctx)
        .await
        .expect("cross group blocked");
    assert_eq!(
        repo.get_plan("pln-grp-edit")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .status,
        PlanStatus::Active
    );

    // 6. Pause, Resume, and 2-step Archive from DM work end-to-end on the group-hosted plan!
    for (cq_id, field, expected_status) in [
        ("cb-dm-pause", "pause", PlanStatus::Paused),
        ("cb-dm-resume", "resume", PlanStatus::Active),
        ("cb-dm-arch-step1", "arch", PlanStatus::Active),
        ("cb-dm-arch-step2", "archok", PlanStatus::Archived),
    ] {
        let q = callback_query(
            cq_id,
            host.clone(),
            host.id,
            13,
            &CallbackAction::Edit {
                plan_id: "pln-grp-edit".to_string(),
                field: field.to_string(),
            },
        );
        handle_callback_query(&q, &ctx).await.expect(field);
        assert_eq!(
            repo.get_plan("pln-grp-edit")
                .await
                .expect("get")
                .expect("plan")
                .plan
                .status,
            expected_status
        );
    }
}

#[tokio::test]
async fn dm_billnow_bills_group_plan_without_cross_chat_reply_and_confirms_in_dm() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -109100;
    let host = user(9101, "Host", Some("host9101"));
    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-dm-bill-grp".to_string(),
        chat_id: group_id.to_string(),
        chat_title: None,
        name: "Music Plan".to_string(),
        host_user_id: "9101".to_string(),
        proxy,
        total_cents: 1600,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-dm-bill-grp", "9101", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host");
    repo.upsert_plan_member("pln-dm-bill-grp", "9102", MemberStatus::Active, NOW_ISO)
        .await
        .expect("member");

    handle_command(&ctx, &dm_msg(77, host, "/billnow"))
        .await
        .expect("dm billnow");

    let msgs = api.sent_messages.lock().expect("lock");
    assert_eq!(msgs.len(), 2);
    // 1st message: group summary card with reply_to_message_id: None (no cross-chat HTTP 400!).
    assert_eq!(msgs[0].chat_id.as_deref(), Some("-109100"));
    assert_eq!(msgs[0].reply_to_message_id, None);
    assert!(msgs[0].text.contains("Music Plan"));
    // 2nd message: confirmation in host's DM.
    assert_eq!(msgs[1].chat_id.as_deref(), Some("9101"));
    assert!(msgs[1].text.contains("✅ Billed <b>Music Plan</b>"));
    assert!(msgs[1].text.contains("posted to the group"));
}

#[tokio::test]
async fn billnow_preserves_next_month_date_when_today_after_anchor_day_and_caps_sync_dm_photos() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    // 2026-04-20T04:00:00Z = 2026-04-20 12:00 SGT (today_sgt > anchor_day=15)
    let apr20_unix = 1_776_657_600;
    let apr20_iso = "2026-04-20T04:00:00Z";
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: apr20_unix,
        now_iso: apr20_iso,
    };

    let group_id = -109200;
    let host = user(9200, "Host", Some("host9200"));
    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-apr20".to_string(),
        chat_id: group_id.to_string(),
        chat_title: None,
        name: "Big Squad".to_string(),
        host_user_id: "9200".to_string(),
        proxy,
        total_cents: 12000,
        cadence: Cadence::Monthly,
        anchor_day: 15,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: false,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 5, 15).expect("date"),
        now_iso: apr20_iso.to_string(),
    })
    .await
    .expect("create plan");

    // Seed 12 DM-enabled members (> MAX_SYNC_BILLNOW_DM_PHOTOS=10).
    for i in 1..=12 {
        let uid = (9200 + i).to_string();
        repo.upsert_user(
            &uid,
            &format!("Member {i}"),
            None,
            Some(true),
            Some(apr20_iso),
            apr20_iso,
        )
        .await
        .expect("seed user");
        repo.upsert_plan_member("pln-apr20", &uid, MemberStatus::Active, apr20_iso)
            .await
            .expect("seed member");
    }

    handle_command(&ctx, &group_msg(group_id, 1, host, "/billnow", None))
        .await
        .expect("billnow");

    // 1. next_bill_date MUST remain 2026-05-15 (not skipped to 2026-06-15!).
    let updated = repo
        .get_plan("pln-apr20")
        .await
        .expect("get")
        .expect("plan");
    assert_eq!(
        updated.plan.next_bill_date,
        CivilDate::new(2026, 5, 15).expect("may 15")
    );

    // 2. Sync DM photos capped at 10; remaining 2 enqueued into outbox_messages with bill_dm dedupe key!
    assert_eq!(api.sent_photos.lock().expect("lock").len(), 10);
    let leased = repo
        .claim_due_outbox_with_lease(apr20_iso, "2026-04-20T04:05:00Z", 20)
        .await
        .expect("claim outbox");
    assert_eq!(leased.len(), 2);
    for row in &leased {
        assert!(row.dedupe_key.starts_with("bill_dm:pln-apr20:2026-04:"));
    }
}

#[tokio::test]
async fn dm_first_status_hides_other_invitees_and_dm_export_sends_csv() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let host = user(9300, "Host", Some("host9300"));
    let alice = user(9301, "Alice Secret", Some("alice9301"));
    for (uid, name) in [
        ("9300", "Host"),
        ("9301", "Alice Secret"),
        ("9302", "Bob Secret"),
    ] {
        repo.upsert_user(uid, name, None, Some(true), Some(NOW_ISO), NOW_ISO)
            .await
            .expect("seed user");
    }

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-dm-priv".to_string(),
        chat_id: "9300".to_string(),
        chat_title: None,
        name: "Private Split".to_string(),
        host_user_id: "9300".to_string(),
        proxy,
        total_cents: 2000,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: false,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create dm plan");
    repo.upsert_plan_member("pln-dm-priv", "9301", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice");
    repo.upsert_plan_member("pln-dm-priv", "9302", MemberStatus::Active, NOW_ISO)
        .await
        .expect("bob");

    // 1. Alice (non-host invitee) runs `/status` in DM -> sees ONLY herself, NEVER Bob!
    handle_command(&ctx, &dm_msg(1, alice, "/status"))
        .await
        .expect("alice status");
    {
        let text = api
            .sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .clone();
        assert!(text.contains("Alice Secret"), "missing alice: {text}");
        assert!(
            !text.contains("Bob Secret") && !text.contains("9302"),
            "DM-first /status leaked another invitee: {text}"
        );
    }

    // 2. Host runs `/status` in DM -> sees both Alice and Bob!
    handle_command(&ctx, &dm_msg(2, host.clone(), "/status"))
        .await
        .expect("host status");
    {
        let text = api
            .sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .clone();
        assert!(text.contains("Alice Secret"));
        assert!(text.contains("Bob Secret"));
    }

    // 3. Host runs `/export` in DM -> downloads CSV document directly in DM!
    handle_command(&ctx, &dm_msg(3, host, "/export"))
        .await
        .expect("dm export");
    {
        let docs = api.sent_documents.lock().expect("lock");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].chat_id, "9300");
        assert_eq!(docs[0].filename, "cenvy-ledger.csv");
        assert_eq!(docs[0].ephemeral, None);
    }
}

#[tokio::test]
async fn multi_plan_editplan_preserves_other_plans_and_scopes_archive_session_cleanup() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -109400;
    let host = user(9400, "Host", Some("host9400"));
    for (id, name) in [("pln-mp-a", "Plan A"), ("pln-mp-b", "Plan B")] {
        let proxy = PayNowProxy::parse("91234567").expect("proxy");
        repo.create_plan(&CreatePlanInput {
            id: id.to_string(),
            chat_id: chat_id.to_string(),
            chat_title: None,
            name: name.to_string(),
            host_user_id: "9400".to_string(),
            proxy,
            total_cents: 1000,
            cadence: Cadence::Monthly,
            anchor_day: 5,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: true,
            split_seats: None,
            reminder_days: vec![3, 7, 14],
            next_bill_date: CivilDate::new(2026, 4, 5).expect("date"),
            now_iso: NOW_ISO.to_string(),
        })
        .await
        .expect("create plan");
    }

    // 1. Pause Plan A -> edited keyboard still retains buttons for Plan B!
    let pause_a = callback_query(
        "cb-mp-pause-a",
        host.clone(),
        chat_id,
        200,
        &CallbackAction::Edit {
            plan_id: "pln-mp-a".to_string(),
            field: "pause".to_string(),
        },
    );
    handle_callback_query(&pause_a, &ctx)
        .await
        .expect("pause a");
    {
        let edited = api.edited_messages.lock().expect("lock");
        let last_edit = edited.last().expect("edited");
        assert!(last_edit.text.contains("<b>Edit Plan</b>"));
        let kb = last_edit.reply_markup.as_ref().expect("keyboard");
        let cbs: Vec<_> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(cbs.contains(&CallbackAction::Edit {
            plan_id: "pln-mp-b".to_string(),
            field: "menu".to_string(),
        }));
    }

    // 1b. Tapping `⚙️ Edit: Plan B` from that post-pause picker edits in place!
    let edits_before_menu = api.edited_messages.lock().expect("lock").len();
    let mut open_b_from_paused = callback_query(
        "cb-mp-open-b",
        host.clone(),
        chat_id,
        200,
        &CallbackAction::Edit {
            plan_id: "pln-mp-b".to_string(),
            field: "menu".to_string(),
        },
    );
    open_b_from_paused.message.as_mut().expect("msg").text =
        Some("<b>Edit Plan</b>\n⏸ <b>Plan A</b> paused.".to_string());
    handle_callback_query(&open_b_from_paused, &ctx)
        .await
        .expect("open b in place");
    assert_eq!(
        api.edited_messages.lock().expect("lock").len(),
        edits_before_menu + 1,
        "tapping Edit on multi-plan post-pause picker must replace in place"
    );

    // 2. Open price edit session for Plan B, then archive Plan A -> Plan B's session MUST survive!
    let price_b = callback_query(
        "cb-mp-price-b",
        host.clone(),
        chat_id,
        200,
        &CallbackAction::Edit {
            plan_id: "pln-mp-b".to_string(),
            field: "price".to_string(),
        },
    );
    handle_callback_query(&price_b, &ctx)
        .await
        .expect("price b");
    let sess_key = setup_session_key(chat_id, host.id);
    assert!(
        repo.get_setup_session(&sess_key, NOW_ISO)
            .await
            .expect("sess")
            .is_some()
    );

    // Also test message_id == 0 (ephemeral origin) -> edit_or_send_private skips edit_message_text!
    let edits_before = api.edited_messages.lock().expect("lock").len();
    let archive_a_eph = callback_query(
        "cb-mp-arch-a",
        host.clone(),
        chat_id,
        0,
        &CallbackAction::Edit {
            plan_id: "pln-mp-a".to_string(),
            field: "archok".to_string(),
        },
    );
    handle_callback_query(&archive_a_eph, &ctx)
        .await
        .expect("archive a");
    assert_eq!(
        api.edited_messages.lock().expect("lock").len(),
        edits_before,
        "message_id <= 0 must skip edit_message_text"
    );

    // Plan B's EditPlanSession is still intact!
    let sess_after = repo
        .get_setup_session(&sess_key, NOW_ISO)
        .await
        .expect("sess")
        .expect("Plan B session must survive archiving Plan A");
    assert!(sess_after.state_json.contains("pln-mp-b"));

    // And the sent message clearly shows BOTH that Plan A was archived AND Plan B's edit header
    // above Plan B's 12 single-plan controls!
    let sent_last = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("sent")
        .clone();
    assert!(
        sent_last.text.contains("🗄 <b>Plan A</b> archived."),
        "expected Plan A archived notice: {}",
        sent_last.text
    );
    assert!(
        sent_last
            .text
            .contains("<b>Manage Plan</b> — <b>Plan B</b>"),
        "expected Plan B single-plan manage menu header above its controls: {}",
        sent_last.text
    );
    let sent_kb = match &sent_last.reply_markup {
        Some(ReplyMarkup::InlineKeyboard(kb)) => kb.clone(),
        other => panic!("expected inline keyboard, got {other:?}"),
    };
    assert!(sent_kb.inline_keyboard.iter().flatten().any(|b| {
        b.callback_data.as_deref().and_then(decode_callback)
            == Some(CallbackAction::Edit {
                plan_id: "pln-mp-b".to_string(),
                field: "arch".to_string(),
            })
    }));
}

#[tokio::test]
async fn join_deeplink_no_duplicate_spam_and_credit_guards_bot_self_and_multi_host_paused() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -109500;
    let host_a = user(9501, "HostA", Some("hosta"));
    let host_b = user(9502, "HostB", Some("hostb"));
    let member = user(9503, "Alice", Some("alice"));
    let bot_user = TelegramUser {
        id: 9599,
        is_bot: true,
        first_name: "HelperBot".to_string(),
        last_name: None,
        username: Some("helperbot".to_string()),
    };

    repo.upsert_user(
        "9501",
        "HostA",
        Some("hosta"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host a dm on");
    repo.upsert_user("9502", "HostB", Some("hostb"), Some(false), None, NOW_ISO)
        .await
        .expect("host b dm off");

    let proxy1 = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-j1".to_string(),
        chat_id: group_id.to_string(),
        chat_title: None,
        name: "Plan A".to_string(),
        host_user_id: "9501".to_string(),
        proxy: proxy1,
        total_cents: 1000,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan a");

    let proxy2 = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-j2".to_string(),
        chat_id: group_id.to_string(),
        chat_title: None,
        name: "Plan B".to_string(),
        host_user_id: "9502".to_string(),
        proxy: proxy2,
        total_cents: 1200,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan b");
    repo.update_plan(
        "pln-j2",
        &PlanPatch {
            status: Some(PlanStatus::Paused),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("pause plan b");

    // 1. First `/start join_pln-j1` notifies HostA (dm_enabled == true); second join does NOT spam!
    handle_command(&ctx, &dm_msg(1, member.clone(), "/start join_pln-j1"))
        .await
        .expect("first join");
    let host_notifs_1 = api
        .sent_messages
        .lock()
        .expect("lock")
        .iter()
        .filter(|m| m.chat_id.as_deref() == Some("9501"))
        .count();
    assert_eq!(host_notifs_1, 1);

    handle_command(&ctx, &dm_msg(2, member.clone(), "/start join_pln-j1"))
        .await
        .expect("duplicate join");
    let host_notifs_2 = api
        .sent_messages
        .lock()
        .expect("lock")
        .iter()
        .filter(|m| m.chat_id.as_deref() == Some("9501"))
        .count();
    assert_eq!(host_notifs_2, 1, "duplicate join must not spam host DM");

    // 2. Join on Plan B where HostB has dm_enabled == false sends ZERO host DM notifications!
    handle_command(&ctx, &dm_msg(3, member.clone(), "/start join_pln-j2"))
        .await
        .expect("join plan b");
    assert_eq!(
        api.sent_messages
            .lock()
            .expect("lock")
            .iter()
            .filter(|m| m.chat_id.as_deref() == Some("9502"))
            .count(),
        0,
        "must not DM host when host.dm_enabled == false"
    );

    // 3. `/credit` rejects crediting a bot and rejects crediting self!
    let bot_msg = group_msg(group_id, 10, bot_user, "beep", None);
    handle_command(
        &ctx,
        &group_msg(group_id, 11, host_a.clone(), "/credit 10.00", Some(bot_msg)),
    )
    .await
    .expect("credit bot");
    assert!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .contains("bot")
    );
    assert!(
        repo.list_ledger_entries("pln-j1")
            .await
            .expect("entries")
            .is_empty()
    );

    let self_msg = group_msg(group_id, 12, host_a.clone(), "my own msg", None);
    handle_command(
        &ctx,
        &group_msg(group_id, 13, host_a, "/credit 10.00", Some(self_msg)),
    )
    .await
    .expect("credit self");
    assert!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .contains("yourself")
    );
    assert!(
        repo.list_ledger_entries("pln-j1")
            .await
            .expect("entries")
            .is_empty()
    );

    // 4. Host B can credit their PAUSED plan even though Host A has an ACTIVE plan in the same group!
    let alice_msg = group_msg(group_id, 14, member, "prepaid", None);
    handle_command(
        &ctx,
        &group_msg(group_id, 15, host_b, "/credit 12.00", Some(alice_msg)),
    )
    .await
    .expect("host b credit paused plan");
    let entries_b = repo.list_ledger_entries("pln-j2").await.expect("entries b");
    assert_eq!(entries_b.len(), 1);
    assert_eq!(entries_b[0].amount_cents, 1200);
}

#[tokio::test]
async fn status_caps_rendered_plans_at_ten_and_appends_overflow_notice() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let host = user(9600, "Host", Some("host9600"));
    for i in 1..=12 {
        let proxy = PayNowProxy::parse("91234567").expect("proxy");
        repo.create_plan(&CreatePlanInput {
            id: format!("pln-cap-{i:02}"),
            chat_id: "9600".to_string(),
            chat_title: None,
            name: format!("Plan {i:02}"),
            host_user_id: "9600".to_string(),
            proxy,
            total_cents: 1000,
            cadence: Cadence::Monthly,
            anchor_day: 1,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: true,
            split_seats: None,
            reminder_days: vec![3, 7, 14],
            next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
            now_iso: NOW_ISO.to_string(),
        })
        .await
        .expect("create plan");
    }

    handle_command(&ctx, &dm_msg(1, host, "/status"))
        .await
        .expect("capped status");
    let msgs = api.sent_messages.lock().expect("lock");
    let last = msgs.last().expect("msg");
    assert!(
        last.text.contains("…and 4 more plan(s)."),
        "text: {}",
        last.text
    );
    assert!(last.text.chars().count() <= 4096);
    if let Some(ReplyMarkup::InlineKeyboard(kb)) = &last.reply_markup {
        let total_btns = kb.inline_keyboard.iter().flatten().count();
        assert!(total_btns <= 100, "too many inline buttons: {total_btns}");
    }
}

#[tokio::test]
async fn start_qr_deeplink_rejects_archived_zero_balance_but_allows_arrears() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let alice = user(9701, "Alice", Some("alice9701"));
    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-dl-arch".to_string(),
        chat_id: "-109700".to_string(),
        chat_title: None,
        name: "Old Plan".to_string(),
        host_user_id: "9700".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-dl-arch", "9701", MemberStatus::Active, NOW_ISO)
        .await
        .expect("member");
    repo.update_plan(
        "pln-dl-arch",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("archive");

    // 1. bal == 0 on archived plan -> "This plan is archived." (no photo generated).
    handle_command(&ctx, &dm_msg(1, alice.clone(), "/start qr_pln-dl-arch"))
        .await
        .expect("qr deeplink archived zero");
    assert!(api.sent_photos.lock().expect("lock").is_empty());
    assert_eq!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text,
        "This plan is archived."
    );

    // 2. bal > 0 (arrears) on archived plan -> locked-amount QR photo IS delivered!
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-dl-arr".to_string(),
        plan_id: "pln-dl-arch".to_string(),
        cycle_id: None,
        member_user_id: "9701".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 750,
        note: Some("arrears".to_string()),
        actor_user_id: "9700".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("append arrears");

    handle_command(&ctx, &dm_msg(2, alice, "/start qr_pln-dl-arch"))
        .await
        .expect("qr deeplink archived arrears");
    assert_eq!(api.sent_photos.lock().expect("lock").len(), 1);
    assert!(
        api.sent_photos.lock().expect("lock")[0]
            .caption
            .as_deref()
            .unwrap_or("")
            .contains("S$7.50")
    );
}

#[tokio::test]
async fn newplan_eight_step_saves_chat_title_and_split_seats_via_button_and_text() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    // 1. Group /newplan with inline split seats button (`st:seats:4`) saves chat_title + split_seats.
    let chat_id = -109801;
    let host = user(9801, "Host", Some("host9801"));

    handle_command(&ctx, &group_msg(chat_id, 1, host.clone(), "/newplan", None))
        .await
        .expect("start");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            2,
            host.clone(),
            "Family Plan",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("name");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            3,
            host.clone(),
            "20.00",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("total");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-s8-cad",
            host.clone(),
            chat_id,
            102,
            &CallbackAction::Setup {
                key: "cad".to_string(),
                value: "monthly".to_string(),
            },
        ),
        "cad",
        "monthly",
    )
    .await
    .expect("cad");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            4,
            host.clone(),
            "10",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("day");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-s8-seat",
            host.clone(),
            chat_id,
            104,
            &CallbackAction::Setup {
                key: "seat".to_string(),
                value: "yes".to_string(),
            },
        ),
        "seat",
        "yes",
    )
    .await
    .expect("seat");

    // Verify Step 6/8 prompt and buttons
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let step6 = msgs.last().expect("step 6 prompt");
        assert!(step6.text.contains("<b>6/8</b>"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &step6.reply_markup else {
            panic!("expected inline keyboard on step 6");
        };
        let cbs: Vec<_> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(cbs.contains(&CallbackAction::Setup {
            key: "seats".to_string(),
            value: "auto".to_string(),
        }));
        for n in ["2", "3", "4", "5", "6"] {
            assert!(cbs.contains(&CallbackAction::Setup {
                key: "seats".to_string(),
                value: n.to_string(),
            }));
        }
    }

    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-s8-seats",
            host.clone(),
            chat_id,
            105,
            &CallbackAction::Setup {
                key: "seats".to_string(),
                value: "4".to_string(),
            },
        ),
        "seats",
        "4",
    )
    .await
    .expect("seats 4");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-s8-rnd",
            host.clone(),
            chat_id,
            106,
            &CallbackAction::Setup {
                key: "rnd".to_string(),
                value: "ceil".to_string(),
            },
        ),
        "rnd",
        "ceil",
    )
    .await
    .expect("rnd");
    handle_setup_text_reply(
        &ctx,
        &group_msg(
            chat_id,
            5,
            host.clone(),
            "91234567",
            Some(api.last_prompt_msg(chat_id)),
        ),
    )
    .await
    .expect("proxy");

    let grp_plans = repo
        .list_plans_by_chat(&chat_id.to_string(), false)
        .await
        .expect("plans");
    assert_eq!(grp_plans.len(), 1);
    assert_eq!(grp_plans[0].chat_title.as_deref(), Some("Flatmates"));
    assert_eq!(grp_plans[0].plan.split_seats, Some(4));

    // 2. DM /newplan typing custom text number `"5"` on Step 6/8 saves split_seats: Some(5).
    handle_command(&ctx, &dm_msg(10, host.clone(), "/newplan"))
        .await
        .expect("dm start");
    handle_setup_text_reply(&ctx, &dm_msg(11, host.clone(), "Cloud Storage"))
        .await
        .expect("dm name");
    handle_setup_text_reply(&ctx, &dm_msg(12, host.clone(), "25.00"))
        .await
        .expect("dm total");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-dm8-cad",
            host.clone(),
            host.id,
            202,
            &CallbackAction::Setup {
                key: "cad".to_string(),
                value: "monthly".to_string(),
            },
        ),
        "cad",
        "monthly",
    )
    .await
    .expect("dm cad");
    handle_setup_text_reply(&ctx, &dm_msg(13, host.clone(), "15"))
        .await
        .expect("dm day");
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-dm8-seat",
            host.clone(),
            host.id,
            204,
            &CallbackAction::Setup {
                key: "seat".to_string(),
                value: "yes".to_string(),
            },
        ),
        "seat",
        "yes",
    )
    .await
    .expect("dm seat");
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(14, host.clone(), "5"))
            .await
            .expect("dm text seats")
    );
    handle_setup_callback(
        &ctx,
        &callback_query(
            "cb-dm8-rnd",
            host.clone(),
            host.id,
            206,
            &CallbackAction::Setup {
                key: "rnd".to_string(),
                value: "fair".to_string(),
            },
        ),
        "rnd",
        "fair",
    )
    .await
    .expect("dm rnd");
    handle_setup_text_reply(&ctx, &dm_msg(15, host.clone(), "91234567"))
        .await
        .expect("dm proxy");

    let dm_plans = repo
        .list_plans_by_chat(&host.id.to_string(), false)
        .await
        .expect("dm plans");
    assert_eq!(dm_plans.len(), 1);
    assert_eq!(dm_plans[0].chat_title, None);
    assert_eq!(dm_plans[0].plan.split_seats, Some(5));
}

#[tokio::test]
async fn rich_status_renders_location_share_seats_cycle_summary_dm_badges_and_action_buttons() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let chat_id = -109802;
    let host = user(9810, "Host", Some("host9810"));
    let alice = user(9811, "Alice", Some("alice9811"));
    let bob = user(9812, "Bob", Some("bob9812"));
    let cara = user(9813, "Cara", Some("cara9813"));

    repo.upsert_user("9810", "Host", None, Some(true), Some(NOW_ISO), NOW_ISO)
        .await
        .expect("host");
    repo.upsert_user("9811", "Alice", None, Some(true), Some(NOW_ISO), NOW_ISO)
        .await
        .expect("alice dm on");
    repo.upsert_user("9812", "Bob", None, Some(false), None, NOW_ISO)
        .await
        .expect("bob dm off");
    repo.upsert_user("9813", "Cara", None, Some(false), None, NOW_ISO)
        .await
        .expect("cara dm off");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-rich".to_string(),
        chat_id: chat_id.to_string(),
        chat_title: None, // Should be lazily refreshed to "Flatmates" on group /status!
        name: "Family Plan".to_string(),
        host_user_id: "9810".to_string(),
        proxy,
        total_cents: 2100,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(4),
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-rich", "9810", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-rich", "9811", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice member");
    repo.upsert_plan_member("pln-rich", "9812", MemberStatus::Active, NOW_ISO)
        .await
        .expect("bob member");
    repo.upsert_plan_member("pln-rich", "9813", MemberStatus::Paused, NOW_ISO)
        .await
        .expect("cara paused");

    // Record a cycle billing Alice & Bob (1 DM, 1 group) + pending claim for Alice.
    repo.record_cycle_with_debits(&storage::RecordCycleInput {
        cycle_id: "cyc-rich-1".to_string(),
        plan_id: "pln-rich".to_string(),
        cycle_key: "2026-04".to_string(),
        due_date: CivilDate::new(2026, 4, 1).expect("date"),
        total_cents: 2100,
        cycle_index: 0,
        next_bill_date: CivilDate::new(2026, 5, 1).expect("date"),
        debits: vec![
            LedgerEntry {
                id: "led-r1".to_string(),
                plan_id: "pln-rich".to_string(),
                cycle_id: Some("cyc-rich-1".to_string()),
                member_user_id: "9811".to_string(),
                kind: LedgerEntryKind::Debit,
                amount_cents: 525,
                note: Some("2026-04".to_string()),
                actor_user_id: "9810".to_string(),
                created_at: NOW_ISO.to_string(),
            },
            LedgerEntry {
                id: "led-r2".to_string(),
                plan_id: "pln-rich".to_string(),
                cycle_id: Some("cyc-rich-1".to_string()),
                member_user_id: "9812".to_string(),
                kind: LedgerEntryKind::Debit,
                amount_cents: 525,
                note: Some("2026-04".to_string()),
                actor_user_id: "9810".to_string(),
                created_at: NOW_ISO.to_string(),
            },
        ],
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("record cycle");
    repo.create_pending_claim(&PaymentClaim {
        id: "clm-r1".to_string(),
        plan_id: "pln-rich".to_string(),
        member_user_id: "9811".to_string(),
        amount_cents: 525,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: NOW_ISO.to_string(),
        reviewed_at: None,
    })
    .await
    .expect("pending claim");

    // 1. Host runs `/status` in group -> lazily updates chat_title & renders rich host summary + controls.
    handle_command(&ctx, &group_msg(chat_id, 1, host, "/status", None))
        .await
        .expect("host status");
    assert_eq!(
        repo.get_plan("pln-rich")
            .await
            .expect("get")
            .expect("plan")
            .chat_title
            .as_deref(),
        Some("Flatmates")
    );
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("msg");
        assert_eq!(
            last.link_preview_options,
            Some(LinkPreviewOptions { is_disabled: true }),
            "send_status_view must disable link previews"
        );
        assert!(last.text.contains("📍 Flatmates + DM"), "{}", last.text);
        assert!(
            last.text.contains("<b>S$21.00</b> (S$5.25 ea · 3/4 seats)"),
            "{}",
            last.text
        );
        assert!(
            last.text.contains("Last bill: 2026-04 (2 billed)"),
            "{}",
            last.text
        );
        assert!(last.text.contains(" ✅"), "{}", last.text);
        assert!(last.text.contains(" ⚠️"), "{}", last.text);
        assert!(last.text.contains("⏸"), "{}", last.text);
        assert!(
            last.text
                .contains("<i>✅ Bot DM on · ⚠️ Not registered</i>"),
            "{}",
            last.text
        );

        let Some(ReplyMarkup::InlineKeyboard(kb)) = &last.reply_markup else {
            panic!("expected inline keyboard");
        };
        let cbs: Vec<_> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(cbs.contains(&CallbackAction::PendingClaims {
            plan_id: "pln-rich".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::MemberAction {
            plan_id: "pln-rich".to_string(),
            action: "list".to_string(),
            user_id: "0".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::Edit {
            plan_id: "pln-rich".to_string(),
            field: "menu".to_string(),
        }));
        assert!(
            kb.inline_keyboard
                .iter()
                .flatten()
                .any(|b| b.text == "📋 Pending (1)")
        );
    }

    // 2. Non-host with pending claim (Alice) sees Attach Proof + Cancel Claim + Snooze + Leave.
    handle_command(&ctx, &group_msg(chat_id, 2, alice, "/status", None))
        .await
        .expect("alice status");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("msg");
        assert!(!last.text.contains(" ✅"));
        assert!(!last.text.contains(" ⚠️"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &last.reply_markup else {
            panic!("expected inline keyboard");
        };
        let cbs: Vec<_> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(cbs.contains(&CallbackAction::AttachProof {
            claim_id: "clm-r1".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::CancelClaim {
            claim_id: "clm-r1".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::Snooze {
            plan_id: "pln-rich".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::LeavePlan {
            plan_id: "pln-rich".to_string(),
        }));
    }

    // 3. Non-host without pending claim (Bob) sees PayNow QR + I Paid + Snooze + Activity + Leave.
    handle_command(&ctx, &group_msg(chat_id, 3, bob, "/status", None))
        .await
        .expect("bob status");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("msg");
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &last.reply_markup else {
            panic!("expected inline keyboard");
        };
        let cbs: Vec<_> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(cbs.contains(&CallbackAction::Qr {
            plan_id: "pln-rich".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::Paid {
            plan_id: "pln-rich".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::LeavePlan {
            plan_id: "pln-rich".to_string(),
        }));
    }
    let _ = cara;
}

#[tokio::test]
async fn full_twelve_control_edit_plan_hub_from_group_and_dm_blocks_cross_group() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX, // 2026-04-01 SGT
        now_iso: NOW_ISO,
    };

    let group_a = -109810;
    let group_b = -109811;
    let host = user(9820, "Host", Some("host9820"));
    let old_mobile = "91234567";
    let new_mobile = "88776655";

    let proxy = PayNowProxy::parse(old_mobile).expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-e12".to_string(),
        chat_id: group_a.to_string(),
        chat_title: Some("Flatmates".to_string()),
        name: "Family Plan".to_string(),
        host_user_id: "9820".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 5,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 5).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-e12", "9820", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");

    // 1. `/editplan` with 1 plan renders the progressive-disclosure Manage hub, and tapping
    //    `✏️ Edit Details` (`field: "fields"`) opens the 2-column grid of all 9 editable fields!
    handle_command(
        &ctx,
        &group_msg(group_a, 1, host.clone(), "/editplan", None),
    )
    .await
    .expect("editplan");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let hub = msgs.last().expect("hub");
        assert!(hub.text.contains("📍 Flatmates\n"), "{}", hub.text);
        assert!(hub.text.contains("PayNow: <code>"), "{}", hub.text);
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &hub.reply_markup else {
            panic!("expected manage hub keyboard");
        };
        let cbs: Vec<_> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        for field in ["skip", "fields", "pause", "arch"] {
            assert!(
                cbs.contains(&CallbackAction::Edit {
                    plan_id: "pln-e12".to_string(),
                    field: field.to_string(),
                }),
                "missing manage hub control ed:pln-e12:{field}"
            );
        }
        assert!(cbs.contains(&CallbackAction::RemindNow {
            plan_id: "pln-e12".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::History {
            plan_id: "pln-e12".to_string(),
        }));
        assert!(kb.inline_keyboard.iter().flatten().any(|b| {
            b.copy_text
                == Some(CopyTextButton {
                    text: "https://t.me/CenvyBot?start=join_pln-e12".to_string(),
                })
        }));
    }

    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-fields",
            host.clone(),
            group_a,
            99,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "fields".to_string(),
            },
        ),
        "pln-e12",
        "fields",
    )
    .await
    .expect("fields submenu");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let fields_msg = edits.last().expect("fields submenu");
        let kb = fields_msg
            .reply_markup
            .as_ref()
            .expect("fields submenu keyboard");
        let cbs: Vec<_> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        for field in [
            "name", "price", "day", "cad", "seats", "paynow", "seat", "rnd", "rem", "menu",
        ] {
            assert!(
                cbs.contains(&CallbackAction::Edit {
                    plan_id: "pln-e12".to_string(),
                    field: field.to_string(),
                }),
                "missing edit details control ed:pln-e12:{field}"
            );
        }
    }

    // 2. Edit Name (in group)
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-name",
            host.clone(),
            group_a,
            100,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "name".to_string(),
            },
        ),
        "pln-e12",
        "name",
    )
    .await
    .expect("name cb");
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(
                group_a,
                10,
                host.clone(),
                "Cloud Storage",
                Some(api.last_prompt_msg(group_a)),
            ),
        )
        .await
        .expect("name reply")
    );
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .name,
        "Cloud Storage"
    );

    // 3. Edit Price (in DM)
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-price",
            host.clone(),
            host.id,
            101,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "price".to_string(),
            },
        ),
        "pln-e12",
        "price",
    )
    .await
    .expect("price cb");
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(11, host.clone(), "24.00"))
            .await
            .expect("price reply")
    );
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .total_cents,
        2400
    );

    // 4. Edit Bill Day -> recomputes next_bill_date!
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-day",
            host.clone(),
            group_a,
            102,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "day".to_string(),
            },
        ),
        "pln-e12",
        "day",
    )
    .await
    .expect("day cb");
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(
                group_a,
                12,
                host.clone(),
                "20",
                Some(api.last_prompt_msg(group_a)),
            ),
        )
        .await
        .expect("day reply")
    );
    let after_day = repo.get_plan("pln-e12").await.expect("get").expect("plan");
    assert_eq!(after_day.plan.anchor_day, 20);
    assert_eq!(
        after_day.plan.next_bill_date,
        CivilDate::new(2026, 4, 20).expect("date")
    );

    // 5. Edit Cadence (`cad` -> `cad_quarterly`)
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-cad",
            host.clone(),
            host.id,
            103,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "cad".to_string(),
            },
        ),
        "pln-e12",
        "cad",
    )
    .await
    .expect("cad picker");
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-cadq",
            host.clone(),
            host.id,
            103,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "cad_quarterly".to_string(),
            },
        ),
        "pln-e12",
        "cad_quarterly",
    )
    .await
    .expect("cad quarterly");
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .cadence,
        Cadence::Quarterly
    );

    // 6. Edit Split Seats (`seats_4`, `seats_auto`, `seats_custom` -> "6")
    for (cq_id, field, expected) in [
        ("cb-e-s4", "seats_4", Some(4)),
        ("cb-e-sa", "seats_auto", None),
    ] {
        handle_edit_callback(
            &ctx,
            &callback_query(
                cq_id,
                host.clone(),
                group_a,
                104,
                &CallbackAction::Edit {
                    plan_id: "pln-e12".to_string(),
                    field: field.to_string(),
                },
            ),
            "pln-e12",
            field,
        )
        .await
        .expect(field);
        assert_eq!(
            repo.get_plan("pln-e12")
                .await
                .expect("get")
                .expect("plan")
                .plan
                .split_seats,
            expected
        );
    }
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-sc",
            host.clone(),
            host.id,
            104,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "seats_custom".to_string(),
            },
        ),
        "pln-e12",
        "seats_custom",
    )
    .await
    .expect("seats custom");
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(13, host.clone(), "6"))
            .await
            .expect("seats custom reply")
    );
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .split_seats,
        Some(6)
    );

    // 7. Edit Host Split (`seat`) toggles host_participates AND plan_members row!
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-seat1",
            host.clone(),
            group_a,
            105,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "seat".to_string(),
            },
        ),
        "pln-e12",
        "seat",
    )
    .await
    .expect("seat toggle off");
    assert!(
        !repo
            .get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .host_participates
    );
    assert_eq!(
        repo.list_plan_members("pln-e12").await.expect("members")[0].status,
        MemberStatus::Removed
    );
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-seat2",
            host.clone(),
            host.id,
            105,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "seat".to_string(),
            },
        ),
        "pln-e12",
        "seat",
    )
    .await
    .expect("seat toggle on");
    assert!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .host_participates
    );
    assert_eq!(
        repo.list_plan_members("pln-e12").await.expect("members")[0].status,
        MemberStatus::Active
    );

    // 8. Edit Odd Cents (`rnd`) toggles HostSafeCeil <-> FairRotation!
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-rnd",
            host.clone(),
            group_a,
            106,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "rnd".to_string(),
            },
        ),
        "pln-e12",
        "rnd",
    )
    .await
    .expect("rnd toggle");
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .rounding_mode,
        RoundingMode::FairRotation
    );

    // 9. Edit Reminders (`rem` -> "3, 7, 14" then "off")
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-rem1",
            host.clone(),
            host.id,
            107,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "rem".to_string(),
            },
        ),
        "pln-e12",
        "rem",
    )
    .await
    .expect("rem cb 1");
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(14, host.clone(), "2, 5, 10"))
            .await
            .expect("rem reply 1")
    );
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .reminder_days,
        vec![2, 5, 10]
    );

    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-rem2",
            host.clone(),
            host.id,
            107,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "rem".to_string(),
            },
        ),
        "pln-e12",
        "rem",
    )
    .await
    .expect("rem cb 2");
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(15, host.clone(), "off"))
            .await
            .expect("rem reply off")
    );
    assert!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .reminder_days
            .is_empty()
    );

    // 10. Edit PayNow (`paynow`) -> immediately deletes reply, re-encrypts, masks, NEVER leaks raw proxy!
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-pn",
            host.clone(),
            group_a,
            108,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "paynow".to_string(),
            },
        ),
        "pln-e12",
        "paynow",
    )
    .await
    .expect("paynow cb");
    let pn_prompt = api.last_prompt_msg(group_a);
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(group_a, 16, host.clone(), new_mobile, Some(pn_prompt)),
        )
        .await
        .expect("paynow reply")
    );
    assert!(
        api.deleted_messages
            .lock()
            .expect("lock")
            .contains(&(group_a.to_string(), 16)),
        "host PayNow reply must be immediately deleted"
    );
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .paynow_proxy_mask,
        "+65 **** 6655"
    );
    let decrypted = repo
        .get_decrypted_plan_proxy("pln-e12")
        .await
        .expect("decrypt")
        .expect("proxy");
    assert_eq!(decrypted.value(), "+6588776655");
    assert!(!api.all_outbound_text().contains(new_mobile));
    assert!(!api.all_outbound_text().contains(old_mobile));

    // 11. Cross-group edit MUST be blocked!
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-xgrp",
            host.clone(),
            group_b,
            109,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "rnd".to_string(),
            },
        ),
        "pln-e12",
        "rnd",
    )
    .await
    .expect("cross-group blocked");
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .rounding_mode,
        RoundingMode::FairRotation
    );

    // 12. 2-step Archive (`arch` -> confirmation -> `archok` -> Archived)
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-arch1",
            host.clone(),
            group_a,
            110,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "arch".to_string(),
            },
        ),
        "pln-e12",
        "arch",
    )
    .await
    .expect("arch step 1");
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .status,
        PlanStatus::Active
    );
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-e-arch2",
            host,
            group_a,
            110,
            &CallbackAction::Edit {
                plan_id: "pln-e12".to_string(),
                field: "archok".to_string(),
            },
        ),
        "pln-e12",
        "archok",
    )
    .await
    .expect("arch step 2");
    assert_eq!(
        repo.get_plan("pln-e12")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .status,
        PlanStatus::Archived
    );
}

#[tokio::test]
async fn billnow_unfilled_seats_warning_billnow_confirm_and_live_billing_card_refresh() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -109820;
    let host = user(9830, "Host", Some("host9830"));
    let alice = user(9831, "Alice", Some("alice9831"));

    repo.upsert_user("9830", "Host", None, Some(false), None, NOW_ISO)
        .await
        .expect("host");
    repo.upsert_user("9831", "Alice", None, Some(false), None, NOW_ISO)
        .await
        .expect("alice");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-unfill".to_string(),
        chat_id: group_id.to_string(),
        chat_title: Some("Flatmates".to_string()),
        name: "Family Plan".to_string(),
        host_user_id: "9830".to_string(),
        proxy,
        total_cents: 2000,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(4),
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-unfill", "9830", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host");
    repo.upsert_plan_member("pln-unfill", "9831", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice");

    // 1. `/billnow` with only 2/4 seats filled shows warning & does NOT bill yet.
    handle_command(
        &ctx,
        &group_msg(group_id, 1, host.clone(), "/billnow", None),
    )
    .await
    .expect("billnow warning");
    assert!(
        repo.get_latest_cycle("pln-unfill")
            .await
            .expect("cycle")
            .is_none(),
        "unfilled-seats warning must not create a cycle yet"
    );
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let warn = msgs.last().expect("warn msg");
        assert!(warn.text.contains("2/4"), "{}", warn.text);
        assert!(warn.text.contains("S$5.00"), "{}", warn.text);
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &warn.reply_markup else {
            panic!("expected warning keyboard");
        };
        let cbs: Vec<_> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(cbs.contains(&CallbackAction::BillNowConfirm {
            plan_id: "pln-unfill".to_string(),
        }));
        assert!(cbs.contains(&CallbackAction::MemberAction {
            plan_id: "pln-unfill".to_string(),
            action: "add".to_string(),
            user_id: "0".to_string(),
        }));
    }

    // 2. Tapping `BillNowConfirm` executes billing AND saves summary_message_id on billing_cycles!
    handle_callback_query(
        &callback_query(
            "cb-bill2",
            host.clone(),
            group_id,
            100,
            &CallbackAction::BillNowConfirm {
                plan_id: "pln-unfill".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("billnow confirm");

    let latest = repo
        .get_latest_cycle("pln-unfill")
        .await
        .expect("latest")
        .expect("cycle created");
    let saved_msg_id = latest
        .summary_message_id
        .expect("group billing card summary_message_id must be saved");
    assert!(saved_msg_id > 0);

    // 3. Alice claims Paid -> Host confirms -> live billing card is edited in place!
    handle_callback_query(
        &callback_query(
            "cb-paid-u",
            alice,
            group_id,
            saved_msg_id,
            &CallbackAction::Paid {
                plan_id: "pln-unfill".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice paid");
    let pending = repo
        .list_pending_claims("pln-unfill")
        .await
        .expect("pending");
    assert_eq!(pending.len(), 1);

    handle_callback_query(
        &callback_query(
            "cb-confirm-u1",
            host.clone(),
            group_id,
            saved_msg_id + 1,
            &CallbackAction::ConfirmClaim {
                claim_id: pending[0].id.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host confirm step 1");

    handle_callback_query(
        &callback_query(
            "cb-confirm-u2",
            host,
            group_id,
            saved_msg_id + 1,
            &CallbackAction::ConfirmClaimStep2 {
                claim_id: pending[0].id.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host confirm step 2");

    let edited = api.edited_messages.lock().expect("lock");
    let live_edit = edited
        .iter()
        .find(|e| e.message_id == saved_msg_id)
        .expect("expected live billing card edit on summary_message_id");
    assert!(
        live_edit.text.contains("Alice") && live_edit.text.contains("— Paid"),
        "live billing card should reflect paid balance: {}",
        live_edit.text
    );
}

#[tokio::test]
async fn host_assigns_members_via_users_shared_picker_and_addmember_reply_and_mention_skips_bots_and_host()
 {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -109901;
    let host = user(10, "Host", Some("host10"));
    let alice = user(20, "Alice", Some("alice20"));
    let bob = user(21, "Bob", Some("bob21"));
    let carol = user(22, "Carol", Some("carol22"));
    let dave = user(23, "Dave", None);
    let bot_user = TelegramUser {
        id: 900,
        is_bot: true,
        first_name: "HelperBot".to_string(),
        last_name: None,
        username: Some("helper_bot".to_string()),
    };

    repo.upsert_user(
        "10",
        "Host",
        Some("host10"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user("22", "Carol", Some("carol22"), Some(false), None, NOW_ISO)
        .await
        .expect("carol");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-addm".to_string(),
        chat_id: group_id.to_string(),
        chat_title: Some("Flatmates".to_string()),
        name: "Family Plan".to_string(),
        host_user_id: "10".to_string(),
        proxy,
        total_cents: 2400,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(4),
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");

    // 1. Host taps MemberAction::add -> receives ReplyKeyboard with request_users picker.
    handle_callback_query(
        &callback_query(
            "cb-addm",
            host.clone(),
            group_id,
            50,
            &CallbackAction::MemberAction {
                plan_id: "pln-addm".to_string(),
                action: "add".to_string(),
                user_id: "0".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("member add callback");

    let request_id = {
        let msgs = api.sent_messages.lock().expect("lock");
        let picker = msgs.last().expect("picker message");
        assert_eq!(picker.ephemeral, None);
        let Some(ReplyMarkup::ReplyKeyboard(rk)) = &picker.reply_markup else {
            panic!("expected ReplyKeyboardMarkup on add member picker");
        };
        let req_users = rk.keyboard[0][0]
            .request_users
            .as_ref()
            .expect("request_users");
        assert!(req_users.request_id > 0);
        assert_eq!(req_users.user_is_bot, Some(false));
        assert_eq!(req_users.max_quantity, Some(10));
        req_users.request_id
    };

    // 2. Host sends UsersShared containing Alice, Host (skipped), and Alice duplicate -> adds Alice & removes keyboard!
    let mut shared_msg = group_msg(group_id, 51, host.clone(), "", None);
    shared_msg.text = None;
    shared_msg.users_shared = Some(UsersShared {
        request_id,
        users: vec![
            SharedUser {
                user_id: 20,
                first_name: Some("Alice".to_string()),
                last_name: None,
                username: Some("alice20".to_string()),
            },
            SharedUser {
                user_id: 10,
                first_name: Some("Host".to_string()),
                last_name: None,
                username: Some("host10".to_string()),
            },
            SharedUser {
                user_id: 20,
                first_name: Some("Alice".to_string()),
                last_name: None,
                username: Some("alice20".to_string()),
            },
        ],
    });
    handle_telegram_update(
        &TelegramUpdate {
            update_id: 2001,
            message: Some(shared_msg),
            callback_query: None,
        },
        &ctx,
    )
    .await
    .expect("users_shared");

    {
        let msgs = api.sent_messages.lock().expect("lock");
        let confirm = msgs.last().expect("confirm message");
        assert_eq!(confirm.reply_to_message_id, Some(51));
        assert_eq!(
            confirm.reply_markup,
            Some(ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
                remove_keyboard: true,
                selective: Some(true),
            }))
        );
        assert!(confirm.text.contains("Alice"), "{}", confirm.text);
        assert!(confirm.text.contains("2/4"), "{}", confirm.text);
    }
    let members = repo.list_plan_members("pln-addm").await.expect("members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, "20");
    assert_eq!(members[0].status, MemberStatus::Active);

    // 3. `/addmember` replying to Bob adds Bob; replying to a bot skips the bot.
    let bob_msg = group_msg(group_id, 52, bob.clone(), "add me!", None);
    handle_command(
        &ctx,
        &group_msg(group_id, 53, host.clone(), "/addmember", Some(bob_msg)),
    )
    .await
    .expect("addmember reply bob");
    let bot_msg = group_msg(group_id, 54, bot_user, "beep boop", None);
    handle_command(
        &ctx,
        &group_msg(group_id, 55, host.clone(), "/addmember", Some(bot_msg)),
    )
    .await
    .expect("addmember reply bot");

    // 4. `/addmember @carol22` resolves known username; `text_mention` adds Dave.
    handle_command(
        &ctx,
        &group_msg(group_id, 56, host.clone(), "/addmember @carol22", None),
    )
    .await
    .expect("addmember @username");

    let mut mention_msg = group_msg(group_id, 57, host.clone(), "/addmember Dave", None);
    mention_msg.entities = vec![TelegramMessageEntity {
        entity_type: "text_mention".to_string(),
        offset: 11,
        length: 4,
        user: Some(dave.clone()),
    }];
    handle_command(&ctx, &mention_msg)
        .await
        .expect("addmember text_mention");

    let members_after = repo.list_plan_members("pln-addm").await.expect("members");
    let ids_set: Vec<&str> = members_after.iter().map(|m| m.user_id.as_str()).collect();
    assert!(ids_set.contains(&"20"));
    assert!(ids_set.contains(&"21"));
    assert!(ids_set.contains(&"22"));
    assert!(ids_set.contains(&"23"));
    assert!(!ids_set.contains(&"900"), "bot must be skipped");
    assert!(
        !ids_set.contains(&"10"),
        "host must not be added via addmember"
    );

    // 5. `/addmember` with no reply/args in group gives concise guidance.
    handle_command(&ctx, &group_msg(group_id, 58, host, "/addmember", None))
        .await
        .expect("addmember no args");
    let last_text = api
        .sent_messages
        .lock()
        .expect("lock")
        .last()
        .expect("msg")
        .text
        .clone();
    assert!(
        last_text.contains("Reply to a friend's message with /addmember"),
        "{last_text}"
    );
    let _ = (alice, carol);
}

#[tokio::test]
async fn host_manages_members_pause_resume_remove_mark_paid_and_dm_credit_and_member_leaves() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let host = user(10, "Host", Some("host10"));
    let alice = user(20, "Alice", Some("alice20"));
    let bob = user(21, "Bob", Some("bob21"));
    let carol = user(22, "Carol", Some("carol22"));
    let outsider = user(99, "Eve", None);

    for (uid, name) in [
        ("10", "Host"),
        ("20", "Alice"),
        ("21", "Bob"),
        ("22", "Carol"),
    ] {
        repo.upsert_user(uid, name, None, Some(true), Some(NOW_ISO), NOW_ISO)
            .await
            .expect("seed user");
    }

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-mgmt".to_string(),
        chat_id: "10".to_string(), // DM-first plan
        chat_title: None,
        name: "Music Family".to_string(),
        host_user_id: "10".to_string(),
        proxy,
        total_cents: 2400,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(3),
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create dm plan");

    for uid in ["10", "20", "21", "22"] {
        repo.upsert_plan_member("pln-mgmt", uid, MemberStatus::Active, NOW_ISO)
            .await
            .expect("enroll");
    }
    for (led_id, uid, amt) in [
        ("led-m-a", "20", 800),
        ("led-m-b", "21", 800),
        ("led-m-c", "22", 500),
    ] {
        repo.append_ledger_entry(&LedgerEntry {
            id: led_id.to_string(),
            plan_id: "pln-mgmt".to_string(),
            cycle_id: None,
            member_user_id: uid.to_string(),
            kind: LedgerEntryKind::Debit,
            amount_cents: amt,
            note: Some("2026-04".to_string()),
            actor_user_id: "10".to_string(),
            created_at: NOW_ISO.to_string(),
        })
        .await
        .expect("debit");
    }
    repo.create_pending_claim(&PaymentClaim {
        id: "clm-m-a".to_string(),
        plan_id: "pln-mgmt".to_string(),
        member_user_id: "20".to_string(),
        amount_cents: 800,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: NOW_ISO.to_string(),
        reviewed_at: None,
    })
    .await
    .expect("seed pending claim");

    // 1. Host lists members and views Alice.
    handle_callback_query(
        &callback_query(
            "cb-mlist",
            host.clone(),
            host.id,
            10,
            &CallbackAction::MemberAction {
                plan_id: "pln-mgmt".to_string(),
                action: "list".to_string(),
                user_id: "0".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("list members");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let last = edits.last().expect("list msg edited in place");
        assert!(last.text.contains("Alice"));
        assert!(last.text.contains("Bob"));
    }

    handle_callback_query(
        &callback_query(
            "cb-mview",
            host.clone(),
            host.id,
            10,
            &CallbackAction::MemberAction {
                plan_id: "pln-mgmt".to_string(),
                action: "v".to_string(),
                user_id: "20".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("view alice");

    // 2. Host marks Alice paid -> balance becomes 0, pending claim cancelled, Alice notified in DM!
    let msgs_before_mp = api.sent_messages.lock().expect("lock").len();
    handle_callback_query(
        &callback_query(
            "cb-mmp",
            host.clone(),
            host.id,
            10,
            &CallbackAction::MemberAction {
                plan_id: "pln-mgmt".to_string(),
                action: "mp".to_string(),
                user_id: "20".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("mark paid");
    assert_eq!(
        compute_member_balances(&repo.list_ledger_entries("pln-mgmt").await.expect("led"))
            .expect("bal")
            .get("20")
            .copied(),
        Some(0)
    );
    assert_eq!(
        repo.get_claim("clm-m-a")
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Cancelled,
        "mark paid must cancel stale pending claim"
    );
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert!(
            msgs[msgs_before_mp..]
                .iter()
                .any(|m| m.chat_id.as_deref() == Some("20") && m.text.contains("S$8.00")),
            "expected Alice DM notification after Mark Paid"
        );
    }

    // 3. Host adds credit to Bob in DM (works in DM!) -> ForceReply -> replies "12.00" -> net credit S$4.00 (-400).
    handle_callback_query(
        &callback_query(
            "cb-mcr",
            host.clone(),
            host.id,
            10,
            &CallbackAction::MemberAction {
                plan_id: "pln-mgmt".to_string(),
                action: "cr".to_string(),
                user_id: "21".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("add credit prompt");
    let credit_consumed = handle_setup_text_reply(&ctx, &dm_msg(80, host.clone(), "12.00"))
        .await
        .expect("credit reply");
    assert!(credit_consumed);
    assert_eq!(
        compute_member_balances(&repo.list_ledger_entries("pln-mgmt").await.expect("led"))
            .expect("bal")
            .get("21")
            .copied(),
        Some(-400)
    );

    // 4. Pause, Resume, Guard host remove, Remove Bob.
    handle_callback_query(
        &callback_query(
            "cb-mpause",
            host.clone(),
            host.id,
            10,
            &CallbackAction::MemberAction {
                plan_id: "pln-mgmt".to_string(),
                action: "p".to_string(),
                user_id: "21".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("pause bob");
    assert_eq!(
        repo.list_plan_members("pln-mgmt")
            .await
            .expect("members")
            .iter()
            .find(|m| m.user_id == "21")
            .expect("bob")
            .status,
        MemberStatus::Paused
    );

    handle_callback_query(
        &callback_query(
            "cb-mresume",
            host.clone(),
            host.id,
            10,
            &CallbackAction::MemberAction {
                plan_id: "pln-mgmt".to_string(),
                action: "r".to_string(),
                user_id: "21".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("resume bob");
    assert_eq!(
        repo.list_plan_members("pln-mgmt")
            .await
            .expect("members")
            .iter()
            .find(|m| m.user_id == "21")
            .expect("bob")
            .status,
        MemberStatus::Active
    );

    // Removing host is blocked with helpful guidance.
    handle_callback_query(
        &callback_query(
            "cb-mrm-host",
            host.clone(),
            host.id,
            10,
            &CallbackAction::MemberAction {
                plan_id: "pln-mgmt".to_string(),
                action: "rm".to_string(),
                user_id: "10".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("remove host guard");
    assert_eq!(
        api.answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .text
            .as_deref(),
        Some("Use Edit → Host Split to toggle your own seat.")
    );

    // Removing Bob marks Bob as Removed.
    handle_callback_query(
        &callback_query(
            "cb-mrm-bob",
            host.clone(),
            host.id,
            10,
            &CallbackAction::MemberAction {
                plan_id: "pln-mgmt".to_string(),
                action: "rm".to_string(),
                user_id: "21".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("remove bob");
    assert_eq!(
        repo.list_plan_members("pln-mgmt")
            .await
            .expect("members")
            .iter()
            .find(|m| m.user_id == "21")
            .expect("bob")
            .status,
        MemberStatus::Removed
    );

    // 5. LeavePlan: host blocked, non-member blocked, settled Alice leaves cleanly, Carol with arrears gets arrears note.
    handle_callback_query(
        &callback_query(
            "cb-lv-host",
            host,
            10,
            10,
            &CallbackAction::LeavePlan {
                plan_id: "pln-mgmt".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host leave guard");
    assert_eq!(
        api.answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .text
            .as_deref(),
        Some("You host this plan. Use Edit → Host Split or Archive.")
    );

    handle_callback_query(
        &callback_query(
            "cb-lv-out",
            outsider,
            99,
            10,
            &CallbackAction::LeavePlan {
                plan_id: "pln-mgmt".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("outsider leave guard");
    assert_eq!(
        api.answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .text
            .as_deref(),
        Some("You are not a member of this plan.")
    );

    handle_callback_query(
        &callback_query(
            "cb-lv-alice",
            alice,
            20,
            10,
            &CallbackAction::LeavePlan {
                plan_id: "pln-mgmt".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice leaves");
    assert_eq!(
        repo.list_plan_members("pln-mgmt")
            .await
            .expect("members")
            .iter()
            .find(|m| m.user_id == "20")
            .expect("alice")
            .status,
        MemberStatus::Removed
    );
    assert_eq!(
        api.answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .text
            .as_deref(),
        Some("Left Music Family.")
    );

    handle_callback_query(
        &callback_query(
            "cb-lv-carol",
            carol,
            22,
            10,
            &CallbackAction::LeavePlan {
                plan_id: "pln-mgmt".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("carol leaves with arrears");
    assert_eq!(
        repo.list_plan_members("pln-mgmt")
            .await
            .expect("members")
            .iter()
            .find(|m| m.user_id == "22")
            .expect("carol")
            .status,
        MemberStatus::Removed
    );
    let carol_ans = api
        .answered_callbacks
        .lock()
        .expect("lock")
        .last()
        .expect("ans")
        .text
        .clone()
        .unwrap_or_default();
    assert!(
        carol_ans.contains("Left Music Family") && carol_ans.contains("still owe S$5.00"),
        "expected arrears note: {carol_ans}"
    );
    let _ = bob;
}

#[tokio::test]
async fn member_picker_retry_cancel_multiword_mention_host_self_guards_and_phantom_member_guard() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -109902;
    let host = user(10, "Host", Some("host10"));
    let dave_tan = TelegramUser {
        id: 24,
        is_bot: false,
        first_name: "Dave".to_string(),
        last_name: Some("Tan".to_string()),
        username: None,
    };
    repo.upsert_user(
        "10",
        "Host",
        Some("host10"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    for (pid, pname) in [("pln-g1", "Alpha Plan"), ("pln-g2", "Beta Plan")] {
        repo.create_plan(&CreatePlanInput {
            id: pid.to_string(),
            chat_id: group_id.to_string(),
            chat_title: Some("Flatmates".to_string()),
            name: pname.to_string(),
            host_user_id: "10".to_string(),
            proxy: proxy.clone(),
            total_cents: 2400,
            cadence: Cadence::Monthly,
            anchor_day: 1,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: true,
            split_seats: Some(3),
            reminder_days: vec![3, 7, 14],
            next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
            now_iso: NOW_ISO.to_string(),
        })
        .await
        .expect("create plan");
    }
    repo.upsert_plan_member("pln-g1", "10", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member row");

    // 1. Multi-word text_mention ("Dave Tan") with plan filter ("Alpha Plan") does NOT leak "tan" into plan_filter.
    let mut mw_msg = group_msg(
        group_id,
        70,
        host.clone(),
        "/addmember Alpha Plan Dave Tan",
        None,
    );
    mw_msg.entities = vec![TelegramMessageEntity {
        entity_type: "text_mention".to_string(),
        offset: 22,
        length: 8,
        user: Some(dave_tan),
    }];
    handle_command(&ctx, &mw_msg)
        .await
        .expect("multi-word text_mention");
    let g1_members = repo.list_plan_members("pln-g1").await.expect("g1 members");
    assert!(
        g1_members.iter().any(|m| m.user_id == "24"),
        "expected Dave Tan added to Alpha Plan, got {g1_members:?}"
    );

    // 2. Unresolved @unknown during add_member re-sends ReplyKeyboardMarkup (preserving request_id), NOT ForceReply.
    handle_callback_query(
        &callback_query(
            "cb-add-retry",
            host.clone(),
            group_id,
            71,
            &CallbackAction::MemberAction {
                plan_id: "pln-g1".to_string(),
                action: "add".to_string(),
                user_id: "0".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("start picker");
    let orig_req_id = {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("picker msg");
        let Some(ReplyMarkup::ReplyKeyboard(rk)) = &last.reply_markup else {
            panic!("expected ReplyKeyboard");
        };
        rk.keyboard[0][0]
            .request_users
            .as_ref()
            .expect("request_users")
            .request_id
    };
    let picker_msg_id = {
        let sess = repo
            .get_setup_session(&setup_session_key(group_id, host.id), NOW_ISO)
            .await
            .expect("sess")
            .expect("exists");
        let v: serde_json::Value = serde_json::from_str(&sess.state_json).expect("json");
        v["prompt_message_id"].as_i64().expect("prompt id")
    };

    let prompt_stub = group_msg(group_id, picker_msg_id, host.clone(), "picker", None);
    let reply_unresolved = group_msg(
        group_id,
        72,
        host.clone(),
        "@nobody_here",
        Some(prompt_stub),
    );
    let consumed = handle_setup_text_reply(&ctx, &reply_unresolved)
        .await
        .expect("unresolved retry");
    assert!(consumed);
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let retry_msg = msgs.last().expect("retry msg");
        assert_eq!(retry_msg.reply_to_message_id, Some(72));
        let Some(ReplyMarkup::ReplyKeyboard(rk)) = &retry_msg.reply_markup else {
            panic!(
                "retry must preserve ReplyKeyboardMarkup instead of ForceReply: {:?}",
                retry_msg.reply_markup
            );
        };
        assert_eq!(
            rk.keyboard[0][0]
                .request_users
                .as_ref()
                .expect("request_users")
                .request_id,
            orig_req_id
        );
    }

    // 3. Cancelling add_member via group nav button (reply_to_message_id = None) sets selective: None on ReplyKeyboardRemove.
    handle_callback_query(
        &callback_query(
            "cb-nav-cancel",
            host.clone(),
            group_id,
            73,
            &CallbackAction::Nav {
                target: "cancel".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("nav cancel");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let cancel_msg = msgs.last().expect("cancel msg");
        assert_eq!(
            cancel_msg.reply_markup,
            Some(ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
                remove_keyboard: true,
                selective: None,
            }))
        );
    }

    // 4. Host self-action guards: host view hides cr/p/r/rm; direct p/r/cr callbacks on host are rejected.
    handle_callback_query(
        &callback_query(
            "cb-view-host",
            host.clone(),
            group_id,
            74,
            &CallbackAction::MemberAction {
                plan_id: "pln-g1".to_string(),
                action: "v".to_string(),
                user_id: "10".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("view host");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let last_edit = edits.last().expect("host view edit");
        let kb = last_edit.reply_markup.as_ref().expect("kb");
        let actions: Vec<CallbackAction> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(!actions.iter().any(|a| matches!(
            a,
            CallbackAction::MemberAction { action, .. } if matches!(action.as_str(), "cr" | "p" | "r" | "rm")
        )));
    }

    for (cid, act, expected_msg) in [
        (
            "cb-host-p",
            "p",
            "Use Edit → Host Split to toggle your own seat.",
        ),
        (
            "cb-host-r",
            "r",
            "Use Edit → Host Split to toggle your own seat.",
        ),
        ("cb-host-cr", "cr", "You can't credit yourself."),
    ] {
        handle_callback_query(
            &callback_query(
                cid,
                host.clone(),
                group_id,
                75,
                &CallbackAction::MemberAction {
                    plan_id: "pln-g1".to_string(),
                    action: act.to_string(),
                    user_id: "10".to_string(),
                },
            ),
            &ctx,
        )
        .await
        .expect("host guard");
        let last_ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(last_ans.show_alert, Some(true));
        assert_eq!(last_ans.text.as_deref(), Some(expected_msg));
    }

    // 5. Phantom member guard: p/r/rm on unknown user_id "0" returns "Member not found." and inserts no row.
    for (cid, act) in [("cb-ph-p", "p"), ("cb-ph-r", "r"), ("cb-ph-rm", "rm")] {
        handle_callback_query(
            &callback_query(
                cid,
                host.clone(),
                group_id,
                76,
                &CallbackAction::MemberAction {
                    plan_id: "pln-g1".to_string(),
                    action: act.to_string(),
                    user_id: "0".to_string(),
                },
            ),
            &ctx,
        )
        .await
        .expect("phantom guard");
        let last_ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(last_ans.show_alert, Some(true));
        assert_eq!(last_ans.text.as_deref(), Some("Member not found."));
    }
    assert!(
        !repo
            .list_plan_members("pln-g1")
            .await
            .expect("members")
            .iter()
            .any(|m| m.user_id == "0"),
        "phantom user_id '0' must not be inserted into plan_members"
    );
}

#[tokio::test]
async fn member_credit_blocks_stranger_idor_pii_disclosure_and_rechecks_on_text_step() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -102100_i64;
    let host = user(10, "Host", Some("host"));
    repo.upsert_user(
        "10",
        "Host",
        Some("host"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user(
        "20",
        "Alice",
        Some("alice"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("alice");
    repo.upsert_user("21", "RemovedZero", None, Some(false), None, NOW_ISO)
        .await
        .expect("removed zero");
    repo.upsert_user("22", "RemovedArrears", None, Some(false), None, NOW_ISO)
        .await
        .expect("removed arrears");
    // Unrelated stranger in another chat whose display_name MUST NEVER be leaked!
    repo.upsert_user(
        "9999",
        "Eve TopSecret PII",
        Some("eve"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("stranger");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-cr-idor".to_string(),
        chat_id: group_id.to_string(),
        chat_title: Some("Host Group".to_string()),
        name: "Spotify".to_string(),
        host_user_id: "10".to_string(),
        proxy,
        total_cents: 1800,
        cadence: Cadence::Monthly,
        anchor_day: 15,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 15).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");

    repo.upsert_plan_member("pln-cr-idor", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice active");
    repo.upsert_plan_member("pln-cr-idor", "21", MemberStatus::Removed, NOW_ISO)
        .await
        .expect("bob removed");
    repo.upsert_plan_member("pln-cr-idor", "22", MemberStatus::Removed, NOW_ISO)
        .await
        .expect("charlie removed");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-arr-22".to_string(),
        plan_id: "pln-cr-idor".to_string(),
        cycle_id: None,
        member_user_id: "22".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 400,
        note: Some("2026-03".to_string()),
        actor_user_id: "10".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("charlie arrears");

    // 1. Host tapping mem:<own_plan>:cr:<stranger_id> MUST be rejected with "Member not found."
    //    WITHOUT leaking Eve's display_name or creating a session.
    handle_callback_query(
        &callback_query(
            "cb-cr-stranger",
            host.clone(),
            group_id,
            80,
            &CallbackAction::MemberAction {
                plan_id: "pln-cr-idor".to_string(),
                action: "cr".to_string(),
                user_id: "9999".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("stranger cr");
    {
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(ans.show_alert, Some(true));
        assert_eq!(ans.text.as_deref(), Some("Member not found."));
    }
    assert!(api.sent_messages.lock().expect("lock").is_empty());
    assert!(
        !api.all_outbound_text().contains("Eve TopSecret PII"),
        "stranger display_name must never be disclosed"
    );
    assert!(
        repo.get_setup_session(&setup_session_key(group_id, host.id), NOW_ISO)
            .await
            .expect("sess")
            .is_none()
    );

    // 2. Removed member with 0 balance is also rejected on cr.
    handle_callback_query(
        &callback_query(
            "cb-cr-rem0",
            host.clone(),
            group_id,
            81,
            &CallbackAction::MemberAction {
                plan_id: "pln-cr-idor".to_string(),
                action: "cr".to_string(),
                user_id: "21".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("removed zero cr");
    assert_eq!(
        api.answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .text
            .as_deref(),
        Some("Member not found.")
    );
    assert!(api.sent_messages.lock().expect("lock").is_empty());

    // 3. Member removed AFTER opening the credit prompt: handle_member_credit_text_step re-verifies,
    //    deletes the session, replies "Member not found.", and inserts ZERO credit entries!
    handle_callback_query(
        &callback_query(
            "cb-cr-alice",
            host.clone(),
            group_id,
            82,
            &CallbackAction::MemberAction {
                plan_id: "pln-cr-idor".to_string(),
                action: "cr".to_string(),
                user_id: "20".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice cr prompt");
    let prompt_msg = api.last_prompt_msg(group_id);

    // Remove Alice before host sends credit text reply.
    repo.upsert_plan_member("pln-cr-idor", "20", MemberStatus::Removed, NOW_ISO)
        .await
        .expect("remove alice");

    let consumed = handle_setup_text_reply(
        &ctx,
        &group_msg(group_id, 83, host.clone(), "15.00", Some(prompt_msg)),
    )
    .await
    .expect("credit text reply after removal");
    assert!(consumed);
    assert!(
        repo.get_setup_session(&setup_session_key(group_id, host.id), NOW_ISO)
            .await
            .expect("sess deleted")
            .is_none()
    );
    assert_eq!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("reply")
            .text,
        "Member not found."
    );
    assert!(
        !repo
            .list_ledger_entries("pln-cr-idor")
            .await
            .expect("entries")
            .iter()
            .any(|e| e.kind == LedgerEntryKind::CreditPrepay),
        "no credit entry may be inserted for disassociated member"
    );

    // 4. Removed member with non-zero balance (arrears) CAN still be credited.
    handle_callback_query(
        &callback_query(
            "cb-cr-charlie",
            host.clone(),
            group_id,
            84,
            &CallbackAction::MemberAction {
                plan_id: "pln-cr-idor".to_string(),
                action: "cr".to_string(),
                user_id: "22".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("charlie cr prompt");
    let charlie_prompt = api.last_prompt_msg(group_id);
    assert!(
        handle_setup_text_reply(
            &ctx,
            &group_msg(group_id, 85, host, "4.00", Some(charlie_prompt)),
        )
        .await
        .expect("charlie credit reply")
    );
    let entries = repo
        .list_ledger_entries("pln-cr-idor")
        .await
        .expect("entries");
    assert!(entries.iter().any(|e| {
        e.member_user_id == "22" && e.kind == LedgerEntryKind::CreditPrepay && e.amount_cents == 400
    }));
}

#[tokio::test]
async fn edit_cadence_recomputes_next_bill_date_and_credit_refreshes_summary_card() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX, // 2026-04-01 SGT
        now_iso: NOW_ISO,
    };

    let group_id = -102101_i64;
    let host = user(10, "Host", Some("host"));
    let alice = user(20, "Alice", Some("alice"));
    repo.upsert_user(
        "10",
        "Host",
        Some("host"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user(
        "20",
        "Alice",
        Some("alice"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("alice");

    // 1. Yearly plan with next_bill_date 11+ months out (2027-03-15), anchor_day = 15.
    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-cad-recomp".to_string(),
        chat_id: group_id.to_string(),
        chat_title: Some("Cadence Group".to_string()),
        name: "Annual Cloud".to_string(),
        host_user_id: "10".to_string(),
        proxy,
        total_cents: 12000,
        cadence: Cadence::Yearly,
        anchor_day: 15,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2027, 3, 15).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create yearly plan");
    repo.upsert_plan_member("pln-cad-recomp", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("enroll alice");

    // Switch cadence Yearly -> Monthly: next_bill_date must recompute to 2026-04-15!
    handle_edit_callback(
        &ctx,
        &callback_query(
            "cb-cad-monthly",
            host.clone(),
            group_id,
            90,
            &CallbackAction::Edit {
                plan_id: "pln-cad-recomp".to_string(),
                field: "cad_monthly".to_string(),
            },
        ),
        "pln-cad-recomp",
        "cad_monthly",
    )
    .await
    .expect("switch to monthly");

    let updated = repo
        .get_plan("pln-cad-recomp")
        .await
        .expect("get")
        .expect("plan");
    assert_eq!(updated.plan.cadence, Cadence::Monthly);
    assert_eq!(
        updated.plan.next_bill_date,
        CivilDate::new(2026, 4, 15).expect("expected recomputed next_bill_date")
    );

    // 2. Seed a billing cycle with summary_message_id = 555, then run `/credit 10.00`
    //    replying to Alice and verify the live group billing card (message 555) is edited!
    repo.record_cycle_with_debits(&storage::RecordCycleInput {
        cycle_id: "cyc-cr-card".to_string(),
        plan_id: "pln-cad-recomp".to_string(),
        cycle_key: "2026-04".to_string(),
        due_date: CivilDate::new(2026, 4, 15).expect("date"),
        total_cents: 12000,
        cycle_index: 0,
        next_bill_date: CivilDate::new(2026, 5, 15).expect("date"),
        debits: vec![LedgerEntry {
            id: "led-cr-card-1".to_string(),
            plan_id: "pln-cad-recomp".to_string(),
            cycle_id: Some("cyc-cr-card".to_string()),
            member_user_id: "20".to_string(),
            kind: LedgerEntryKind::Debit,
            amount_cents: 6000,
            note: Some("2026-04".to_string()),
            actor_user_id: "10".to_string(),
            created_at: NOW_ISO.to_string(),
        }],
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("record cycle");
    repo.set_cycle_summary_message_id("cyc-cr-card", 555)
        .await
        .expect("set summary_message_id");

    api.edited_messages.lock().expect("lock").clear();
    let alice_msg = group_msg(group_id, 91, alice, "I transferred $10", None);
    handle_command(
        &ctx,
        &group_msg(group_id, 92, host, "/credit 10.00", Some(alice_msg)),
    )
    .await
    .expect("/credit command");

    let edits = api.edited_messages.lock().expect("lock");
    assert!(
        edits
            .iter()
            .any(|e| e.chat_id == group_id.to_string() && e.message_id == 555),
        "expected /credit to refresh live billing summary card (message 555), got edits: {edits:?}"
    );
}

#[tokio::test]
async fn status_and_members_render_host_not_billed_yet_settled_and_username_links() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let host = user(7101, "HostOne", Some("host_one"));
    let alice = user(7102, "Alice", Some("alice_u"));
    let bob = user(7103, "Bob NoHandle", None);

    repo.upsert_user(
        "7101",
        "HostOne",
        Some("host_one"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user(
        "7102",
        "Alice",
        Some("alice_u"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("alice");
    repo.upsert_user("7103", "Bob NoHandle", None, Some(false), None, NOW_ISO)
        .await
        .expect("bob");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-ux-lbl".to_string(),
        chat_id: "-107100".to_string(),
        chat_title: Some("SG Flat".to_string()),
        name: "Fiber Plan".to_string(),
        host_user_id: "7101".to_string(),
        proxy,
        total_cents: 3000,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(3),
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    for uid in ["7101", "7102", "7103"] {
        repo.upsert_plan_member("pln-ux-lbl", uid, MemberStatus::Active, NOW_ISO)
            .await
            .expect("member");
    }

    // 1. Before any billing cycle: host shows `host`, Alice & Bob show `unbilled`,
    //    Alice has https://t.me/alice_u and Bob falls back to tg://user?id=7103.
    handle_command(&ctx, &dm_msg(1, host.clone(), "/status"))
        .await
        .expect("pre-bill status");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let text = &msgs.last().expect("status").text;
        assert!(
            text.contains(r#"• <a href="https://t.me/host_one">HostOne</a> — Host"#),
            "expected host label: {text}"
        );
        assert!(
            !text.contains("HostOne</a> — Paid"),
            "host must not be labelled paid: {text}"
        );
        assert!(
            text.contains(r#"• <a href="https://t.me/alice_u">Alice</a> — Unbilled ✅"#),
            "expected Alice unbilled with t.me link: {text}"
        );
        assert!(
            text.contains(r#"• <a href="tg://user?id=7103">Bob NoHandle</a> — Unbilled ⚠️"#),
            "expected Bob unbilled with tg:// fallback: {text}"
        );
    }

    // 2. Members list & single member view also show `Host` / `Unbilled` and @username links.
    handle_callback_query(
        &callback_query(
            "cb-lbl-list",
            host.clone(),
            host.id,
            50,
            &CallbackAction::MemberAction {
                plan_id: "pln-ux-lbl".to_string(),
                action: "list".to_string(),
                user_id: "0".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("members list");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let list_text = &edits.last().expect("list edit").text;
        assert!(list_text.contains(r#"• <a href="https://t.me/host_one">HostOne</a> — Host"#));
        assert!(list_text.contains(r#"• <a href="https://t.me/alice_u">Alice</a> — Unbilled ✅"#));
        assert!(
            list_text.contains(r#"• <a href="tg://user?id=7103">Bob NoHandle</a> — Unbilled ⚠️"#)
        );
    }

    // 3. After billing Alice and confirming her payment, Alice shows `Paid` while Bob still shows `Unbilled`!
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-lbl-1".to_string(),
        plan_id: "pln-ux-lbl".to_string(),
        cycle_id: None,
        member_user_id: "7102".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 1000,
        note: Some("2026-04".to_string()),
        actor_user_id: "7101".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("debit alice");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-lbl-2".to_string(),
        plan_id: "pln-ux-lbl".to_string(),
        cycle_id: None,
        member_user_id: "7102".to_string(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 1000,
        note: Some("paid".to_string()),
        actor_user_id: "7101".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("confirm alice");

    handle_command(&ctx, &dm_msg(2, host.clone(), "/status"))
        .await
        .expect("post-pay status");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let text = &msgs.last().expect("status").text;
        assert!(
            text.contains(r#"• <a href="https://t.me/alice_u">Alice</a> — Paid ✅"#),
            "expected Alice paid after payment: {text}"
        );
        assert!(
            text.contains(r#"• <a href="tg://user?id=7103">Bob NoHandle</a> — Unbilled ⚠️"#),
            "expected Bob still unbilled: {text}"
        );
        assert!(text.contains(r#"• <a href="https://t.me/host_one">HostOne</a> — Host"#));
    }

    handle_callback_query(
        &callback_query(
            "cb-lbl-v-alice",
            host,
            7101,
            50,
            &CallbackAction::MemberAction {
                plan_id: "pln-ux-lbl".to_string(),
                action: "v".to_string(),
                user_id: "7102".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("single view alice");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let text = &edits.last().expect("view edit").text;
        assert!(text.contains(r#"<a href="https://t.me/alice_u">Alice</a>"#));
        assert!(text.contains("Balance: Paid"), "got: {text}");
        assert!(text.contains("Bot DM: ✅ Registered"), "got: {text}");
    }
    let _ = (alice, bob);
}

#[tokio::test]
async fn member_charge_share_and_custom_charge_unsettle_with_guards_and_card_refresh() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -107200;
    let other_group_id = -107299;
    let host = user(7201, "Host", Some("host7201"));
    let alice = user(7202, "Alice", Some("alice7202"));
    let stranger = user(7299, "Secret Stranger", Some("stranger7299"));

    repo.upsert_user(
        "7201",
        "Host",
        Some("host7201"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user(
        "7202",
        "Alice",
        Some("alice7202"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("alice");
    repo.upsert_user(
        "7299",
        "Secret Stranger",
        Some("stranger7299"),
        Some(false),
        None,
        NOW_ISO,
    )
    .await
    .expect("stranger");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-chg".to_string(),
        chat_id: group_id.to_string(),
        chat_title: Some("Charge Group".to_string()),
        name: "Music Plan".to_string(),
        host_user_id: "7201".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(3), // S$5.00/person
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-chg", "7201", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-chg", "7202", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice member");

    // Record a cycle with summary_message_id = 777 and settle Alice completely (balance = 0).
    repo.record_cycle_with_debits(&storage::RecordCycleInput {
        cycle_id: "cyc-chg-1".to_string(),
        plan_id: "pln-chg".to_string(),
        cycle_key: "2026-04".to_string(),
        due_date: CivilDate::new(2026, 4, 1).expect("date"),
        total_cents: 1500,
        cycle_index: 0,
        next_bill_date: CivilDate::new(2026, 5, 1).expect("date"),
        debits: vec![LedgerEntry {
            id: "led-chg-deb".to_string(),
            plan_id: "pln-chg".to_string(),
            cycle_id: Some("cyc-chg-1".to_string()),
            member_user_id: "7202".to_string(),
            kind: LedgerEntryKind::Debit,
            amount_cents: 500,
            note: Some("2026-04".to_string()),
            actor_user_id: "7201".to_string(),
            created_at: NOW_ISO.to_string(),
        }],
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("cycle");
    repo.set_cycle_summary_message_id("cyc-chg-1", 777)
        .await
        .expect("summary msg id");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-chg-pay".to_string(),
        plan_id: "pln-chg".to_string(),
        cycle_id: None,
        member_user_id: "7202".to_string(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 500,
        note: Some("paid".to_string()),
        actor_user_id: "7201".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("confirm payment");

    // 1. Single member view for settled Alice exposes Charge Share (S$5.00) and Custom Charge.
    handle_callback_query(
        &callback_query(
            "cb-chg-view",
            host.clone(),
            host.id,
            80,
            &CallbackAction::MemberAction {
                plan_id: "pln-chg".to_string(),
                action: "v".to_string(),
                user_id: "7202".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("view alice");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let last = edits.last().expect("edit");
        let kb = last.reply_markup.as_ref().expect("kb");
        let buttons: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        assert!(buttons.iter().any(|b| {
            b.text == "➕ Charge (S$5.00)"
                && b.callback_data.as_deref().and_then(decode_callback)
                    == Some(CallbackAction::MemberAction {
                        plan_id: "pln-chg".to_string(),
                        action: "cs".to_string(),
                        user_id: "7202".to_string(),
                    })
        }));
        assert!(buttons.iter().any(|b| {
            b.text == "➕ Custom Charge"
                && b.callback_data.as_deref().and_then(decode_callback)
                    == Some(CallbackAction::MemberAction {
                        plan_id: "pln-chg".to_string(),
                        action: "cc".to_string(),
                        user_id: "7202".to_string(),
                    })
        }));
    }

    // 2. Guards: non-host, cross-group, host-self, and IDOR stranger are all rejected!
    for (cq_id, caller, chat_id, act, target, expected_alert) in [
        (
            "cb-chg-nonhost-cs",
            alice.clone(),
            group_id,
            "cs",
            "7202",
            "Only the plan host can manage members.",
        ),
        (
            "cb-chg-nonhost-cc",
            alice.clone(),
            group_id,
            "cc",
            "7202",
            "Only the plan host can manage members.",
        ),
        (
            "cb-chg-xgrp-cs",
            host.clone(),
            other_group_id,
            "cs",
            "7202",
            "Only the plan host can manage members.",
        ),
        (
            "cb-chg-host-cs",
            host.clone(),
            host.id,
            "cs",
            "7201",
            "You can't charge yourself.",
        ),
        (
            "cb-chg-host-cc",
            host.clone(),
            host.id,
            "cc",
            "7201",
            "You can't charge yourself.",
        ),
        (
            "cb-chg-idor-cs",
            host.clone(),
            host.id,
            "cs",
            "7299",
            "Member not found.",
        ),
        (
            "cb-chg-idor-cc",
            host.clone(),
            host.id,
            "cc",
            "7299",
            "Member not found.",
        ),
    ] {
        handle_callback_query(
            &callback_query(
                cq_id,
                caller,
                chat_id,
                81,
                &CallbackAction::MemberAction {
                    plan_id: "pln-chg".to_string(),
                    action: act.to_string(),
                    user_id: target.to_string(),
                },
            ),
            &ctx,
        )
        .await
        .expect("guard");
        let answers = api.answered_callbacks.lock().expect("lock");
        let ans = answers.last().expect("answer");
        assert_eq!(ans.text.as_deref(), Some(expected_alert), "case {cq_id}");
        assert_eq!(ans.show_alert, Some(true), "case {cq_id}");
    }
    assert!(
        !api.all_outbound_text().contains("Secret Stranger"),
        "IDOR stranger name must never leak"
    );

    // 3. 1-tap Charge Share ("cs") un-settles Alice by S$5.00, refreshes live group billing card (777),
    //    and re-renders single member view in-place showing owes S$5.00!
    api.edited_messages.lock().expect("lock").clear();
    handle_callback_query(
        &callback_query(
            "cb-chg-cs-ok",
            host.clone(),
            host.id,
            80,
            &CallbackAction::MemberAction {
                plan_id: "pln-chg".to_string(),
                action: "cs".to_string(),
                user_id: "7202".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("charge share");
    {
        let bal = compute_member_balances(&repo.list_ledger_entries("pln-chg").await.expect("led"))
            .expect("bal")
            .get("7202")
            .copied();
        assert_eq!(bal, Some(500));
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(ans.text.as_deref(), Some("Charged S$5.00."));
        assert_eq!(ans.show_alert, Some(false));
        let edits = api.edited_messages.lock().expect("lock");
        assert!(
            edits.iter().any(|e| e.chat_id == group_id.to_string()
                && e.message_id == 777
                && e.text.contains("S$5.00")),
            "expected live billing card 777 refresh: {edits:?}"
        );
        assert!(
            edits.iter().any(|e| e.chat_id == host.id.to_string()
                && e.message_id == 80
                && e.text.contains("Owes <b>S$5.00</b>")),
            "expected in-place member view refresh: {edits:?}"
        );
    }

    // 4. Custom Charge ("cc") prompts with ForceReply and replies "3.50" -> charges S$3.50 (total S$8.50),
    //    refreshes live billing card (777), deletes session, and replies with updated balance!
    api.edited_messages.lock().expect("lock").clear();
    handle_callback_query(
        &callback_query(
            "cb-chg-cc-ok",
            host.clone(),
            host.id,
            80,
            &CallbackAction::MemberAction {
                plan_id: "pln-chg".to_string(),
                action: "cc".to_string(),
                user_id: "7202".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("custom charge prompt");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let prompt = msgs.last().expect("prompt");
        assert!(prompt.text.contains("charge <b>Alice</b>"));
        assert!(matches!(
            prompt.reply_markup,
            Some(ReplyMarkup::ForceReply(_))
        ));
    }

    let consumed = handle_setup_text_reply(&ctx, &dm_msg(90, host.clone(), "3.50"))
        .await
        .expect("custom charge reply");
    assert!(consumed);
    assert!(
        repo.get_setup_session(&setup_session_key(host.id, host.id), NOW_ISO)
            .await
            .expect("sess")
            .is_none()
    );
    let bal_after =
        compute_member_balances(&repo.list_ledger_entries("pln-chg").await.expect("led"))
            .expect("bal")
            .get("7202")
            .copied();
    assert_eq!(bal_after, Some(850));
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert!(
            edits.iter().any(|e| e.chat_id == group_id.to_string()
                && e.message_id == 777
                && e.text.contains("S$8.50")),
            "expected live billing card 777 refresh after custom charge: {edits:?}"
        );
        let msgs = api.sent_messages.lock().expect("lock");
        let reply = msgs.last().expect("reply");
        assert!(reply.text.contains("➕ Charged <b>S$3.50</b>"));
        assert!(
            reply
                .text
                .contains(r#"<a href="https://t.me/alice7202">Alice</a>"#)
        );
        assert!(reply.text.contains("S$8.50"));
    }
    let _ = stranger;
}

#[tokio::test]
async fn dm_dashboard_navigation_edits_in_place_and_ignores_not_modified() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let host = user(7301, "HostDM", Some("host_dm"));
    let alice = user(7302, "AliceDM", Some("alice_dm"));
    repo.upsert_user(
        "7301",
        "HostDM",
        Some("host_dm"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user(
        "7302",
        "AliceDM",
        Some("alice_dm"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("alice");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-dmnav".to_string(),
        chat_id: "7301".to_string(),
        chat_title: None,
        name: "Streaming Pack".to_string(),
        host_user_id: "7301".to_string(),
        proxy,
        total_cents: 1600,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(2),
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-dmnav", "7301", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-dmnav", "7302", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice member");

    // 1. All DM dashboard tabs edit message_id = 500 in-place with ZERO sendMessage spam!
    let actions = [
        (
            "cb-dmnav-status",
            CallbackAction::Nav {
                target: "status".to_string(),
            },
            "Streaming Pack",
        ),
        (
            "cb-dmnav-help",
            CallbackAction::Nav {
                target: "help".to_string(),
            },
            "<b>Commands</b>",
        ),
        (
            "cb-dmnav-edit",
            CallbackAction::Edit {
                plan_id: "pln-dmnav".to_string(),
                field: "menu".to_string(),
            },
            "<b>Manage Plan</b>",
        ),
        (
            "cb-dmnav-members",
            CallbackAction::MemberAction {
                plan_id: "pln-dmnav".to_string(),
                action: "list".to_string(),
                user_id: "0".to_string(),
            },
            "👥 Members",
        ),
        (
            "cb-dmnav-history",
            CallbackAction::History {
                plan_id: "pln-dmnav".to_string(),
            },
            "Recent Activity",
        ),
        (
            "cb-dmnav-pending",
            CallbackAction::PendingClaims {
                plan_id: "pln-dmnav".to_string(),
            },
            "No pending claims",
        ),
    ];

    for (cq_id, action, expected_text) in &actions {
        api.sent_messages.lock().expect("lock").clear();
        api.edited_messages.lock().expect("lock").clear();
        handle_callback_query(
            &callback_query(cq_id, host.clone(), host.id, 500, action),
            &ctx,
        )
        .await
        .expect("dm nav");
        assert!(
            api.sent_messages.lock().expect("lock").is_empty(),
            "{cq_id} should edit in place, not call sendMessage"
        );
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1, "{cq_id} expected 1 editMessageText");
        assert_eq!(edits[0].message_id, 500);
        assert!(
            edits[0].text.contains(expected_text),
            "{cq_id} missing {expected_text}: {}",
            edits[0].text
        );
    }

    // 2. When Telegram returns "400 Bad Request: message is not modified", edit_or_send returns Ok(())
    //    without sending a duplicate sendMessage!
    api.sent_messages.lock().expect("lock").clear();
    api.edited_messages.lock().expect("lock").clear();
    api.fail_edit_not_modified.store(true, Ordering::Relaxed);
    handle_callback_query(
        &callback_query(
            "cb-dmnav-notmod",
            host.clone(),
            host.id,
            500,
            &CallbackAction::Nav {
                target: "status".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("not modified must succeed cleanly");
    assert_eq!(api.edited_messages.lock().expect("lock").len(), 1);
    assert!(
        api.sent_messages.lock().expect("lock").is_empty(),
        "message is not modified must NOT fall back to duplicate sendMessage"
    );
    api.fail_edit_not_modified.store(false, Ordering::Relaxed);

    // 3. Tapping Nav:status on a photo message (msg.photo non-empty) does NOT attempt editMessageText.
    api.sent_messages.lock().expect("lock").clear();
    api.edited_messages.lock().expect("lock").clear();
    let mut photo_cq = callback_query(
        "cb-dmnav-photo",
        host.clone(),
        host.id,
        501,
        &CallbackAction::Nav {
            target: "status".to_string(),
        },
    );
    photo_cq
        .message
        .as_mut()
        .expect("msg")
        .photo
        .push(telegram_bot::TelegramPhotoSize {
            file_id: "photo-1".to_string(),
            file_unique_id: "uniq-1".to_string(),
            width: 300,
            height: 300,
            file_size: Some(1024),
        });
    handle_callback_query(&photo_cq, &ctx)
        .await
        .expect("photo nav");
    assert!(api.edited_messages.lock().expect("lock").is_empty());
    assert_eq!(api.sent_messages.lock().expect("lock").len(), 1);
    let _ = alice;
}

#[tokio::test]
async fn router_backfills_group_chat_title_on_recognized_commands_and_callbacks() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -107400;
    let host = user(7401, "HostTitle", Some("host_title"));
    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-bf-rtr".to_string(),
        chat_id: group_id.to_string(),
        chat_title: None,
        name: "Legacy Plan".to_string(),
        host_user_id: "7401".to_string(),
        proxy,
        total_cents: 1200,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create legacy plan");

    // 1. Unrecognized command does NOT backfill chat_title.
    let mut unknown_cmd = group_msg(group_id, 1, host.clone(), "/notacommand", None);
    unknown_cmd.chat.title = Some("Ignored Group".to_string());
    telegram_bot::handle_telegram_update(
        &telegram_bot::TelegramUpdate {
            update_id: 1,
            message: Some(unknown_cmd),
            callback_query: None,
        },
        &ctx,
    )
    .await
    .expect("unknown cmd");
    assert_eq!(
        repo.get_plan("pln-bf-rtr")
            .await
            .expect("get")
            .expect("exists")
            .chat_title,
        None
    );

    // 2. Recognized group command (/help) backfills NULL chat_title.
    let mut help_cmd = group_msg(group_id, 2, host.clone(), "/help", None);
    help_cmd.chat.title = Some("Flatmates HQ".to_string());
    telegram_bot::handle_telegram_update(
        &telegram_bot::TelegramUpdate {
            update_id: 2,
            message: Some(help_cmd),
            callback_query: None,
        },
        &ctx,
    )
    .await
    .expect("help cmd");
    assert_eq!(
        repo.get_plan("pln-bf-rtr")
            .await
            .expect("get")
            .expect("exists")
            .chat_title
            .as_deref(),
        Some("Flatmates HQ")
    );

    // 3. Group callback with renamed chat_title updates chat_title automatically.
    let mut renamed_cb = callback_query(
        "cb-bf-rename",
        host,
        group_id,
        3,
        &CallbackAction::Nav {
            target: "help".to_string(),
        },
    );
    renamed_cb.message.as_mut().expect("msg").chat.title = Some("Flatmates 2027".to_string());
    telegram_bot::handle_telegram_update(
        &telegram_bot::TelegramUpdate {
            update_id: 3,
            message: None,
            callback_query: Some(renamed_cb),
        },
        &ctx,
    )
    .await
    .expect("renamed callback");
    assert_eq!(
        repo.get_plan("pln-bf-rtr")
            .await
            .expect("get")
            .expect("exists")
            .chat_title
            .as_deref(),
        Some("Flatmates 2027")
    );
}

#[tokio::test]
async fn skip_next_bill_advances_date_without_billing_and_enforces_guards() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_a = -108100;
    let group_b = -108199;
    let host = user(8101, "Host", Some("host8101"));
    let member = user(8102, "Alice", Some("alice8102"));

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-skip".to_string(),
        chat_id: group_a.to_string(),
        chat_title: Some("Skip Squad".to_string()),
        name: "Cloud Storage".to_string(),
        host_user_id: "8101".to_string(),
        proxy,
        total_cents: 1200,
        cadence: Cadence::Monthly,
        anchor_day: 3,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(2),
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2026, 4, 3).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-skip", "8101", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-skip", "8102", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice member");

    // 1. Guards: non-host and cross-group are rejected for skip, skipok, and rewind without mutating DB.
    for (cq_id, caller, chat_id, field) in [
        ("cb-skip-nonhost", member.clone(), group_a, "skip"),
        ("cb-skip-xgrp", host.clone(), group_b, "skip"),
        ("cb-skipok-nonhost", member.clone(), group_a, "skipok"),
        ("cb-skipok-xgrp", host.clone(), group_b, "skipok"),
        ("cb-rewind-nonhost", member.clone(), group_a, "rewind"),
        ("cb-rewind-xgrp", host.clone(), group_b, "rewind"),
    ] {
        handle_callback_query(
            &callback_query(
                cq_id,
                caller,
                chat_id,
                50,
                &CallbackAction::Edit {
                    plan_id: "pln-skip".to_string(),
                    field: field.to_string(),
                },
            ),
            &ctx,
        )
        .await
        .expect("guard");
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(ans.show_alert, Some(true), "case {cq_id}");
        assert_eq!(
            repo.get_plan("pln-skip")
                .await
                .expect("get")
                .expect("plan")
                .plan
                .next_bill_date,
            CivilDate::new(2026, 4, 3).expect("unchanged")
        );
    }

    // 2. At earliest upcoming bill date (2026-04-03 for today 2026-04-01, anchor_day 3):
    //    Manage hub omits Rewind Bill, and direct `rewind` refuses to move into the past!
    handle_callback_query(
        &callback_query(
            "cb-menu-earliest",
            host.clone(),
            host.id,
            77,
            &CallbackAction::Edit {
                plan_id: "pln-skip".to_string(),
                field: "menu".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("menu at earliest");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let menu = edits.last().expect("menu edit");
        let kb = menu.reply_markup.as_ref().expect("kb");
        let labels: Vec<&str> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .map(|b| b.text.as_str())
            .collect();
        assert!(labels.contains(&"⏭ Skip Bill"), "labels: {labels:?}");
        assert!(!labels.contains(&"⏮ Rewind Bill"), "labels: {labels:?}");
    }

    handle_callback_query(
        &callback_query(
            "cb-rewind-earliest",
            host.clone(),
            host.id,
            77,
            &CallbackAction::Edit {
                plan_id: "pln-skip".to_string(),
                field: "rewind".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("rewind blocked at earliest");
    {
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(
            ans.text.as_deref(),
            Some("Already on the earliest upcoming bill date.")
        );
        assert_eq!(ans.show_alert, Some(true));
        assert_eq!(
            repo.get_plan("pln-skip")
                .await
                .expect("get")
                .expect("plan")
                .plan
                .next_bill_date,
            CivilDate::new(2026, 4, 3).expect("still earliest")
        );
    }

    // 3. Step 1: Host taps `skip` -> does NOT mutate DB, shows confirmation card with Yes, Skip & Cancel!
    handle_callback_query(
        &callback_query(
            "cb-skip-step1",
            host.clone(),
            host.id,
            77,
            &CallbackAction::Edit {
                plan_id: "pln-skip".to_string(),
                field: "skip".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host skip step 1");

    assert_eq!(
        repo.get_plan("pln-skip")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .next_bill_date,
        CivilDate::new(2026, 4, 3).expect("step 1 must not mutate DB")
    );
    {
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(ans.text.as_deref(), Some("Confirm skip"));
        assert_eq!(ans.show_alert, Some(false));
        let edits = api.edited_messages.lock().expect("lock");
        let confirm = edits.last().expect("confirm card");
        assert_eq!(confirm.message_id, 77);
        assert_eq!(
            confirm.link_preview_options,
            Some(LinkPreviewOptions { is_disabled: true })
        );
        assert!(confirm.text.contains("⏭ <b>Skip Next Bill?</b>"));
        assert!(
            confirm.text.contains(
                "<b>Cloud Storage</b>: <code>3 Apr 2026</code> → <code>3 May 2026</code>"
            ),
            "{}",
            confirm.text
        );
        assert!(
            confirm
                .text
                .contains("No one will be billed for 3 Apr 2026.")
        );
        let kb = confirm.reply_markup.as_ref().expect("confirm kb");
        assert_eq!(kb.inline_keyboard.len(), 1);
        assert_eq!(kb.inline_keyboard[0].len(), 2);
        assert_eq!(kb.inline_keyboard[0][0].text, "✅ Yes, Skip");
        assert_eq!(
            kb.inline_keyboard[0][0]
                .callback_data
                .as_deref()
                .and_then(decode_callback),
            Some(CallbackAction::Edit {
                plan_id: "pln-skip".to_string(),
                field: "skipok".to_string(),
            })
        );
        assert_eq!(kb.inline_keyboard[0][1].text, "↩️ Cancel");
        assert_eq!(
            kb.inline_keyboard[0][1]
                .callback_data
                .as_deref()
                .and_then(decode_callback),
            Some(CallbackAction::Edit {
                plan_id: "pln-skip".to_string(),
                field: "menu".to_string(),
            })
        );
    }

    // 4. Step 2: Host confirms `skipok` -> advances next_bill_date to 3 May 2026, NO cycle/debits,
    //    answers "Skipped → next bill 3 May 2026.", refreshes Manage hub in-place WITH `⏮ Rewind Bill`!
    handle_callback_query(
        &callback_query(
            "cb-skip-step2",
            host.clone(),
            host.id,
            77,
            &CallbackAction::Edit {
                plan_id: "pln-skip".to_string(),
                field: "skipok".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host skip step 2");

    let updated = repo.get_plan("pln-skip").await.expect("get").expect("plan");
    assert_eq!(
        updated.plan.next_bill_date,
        CivilDate::new(2026, 5, 3).expect("may 3")
    );
    assert_eq!(updated.plan.cycle_count, 0);
    assert!(
        repo.get_latest_cycle("pln-skip")
            .await
            .expect("cyc")
            .is_none()
    );
    assert!(
        repo.list_ledger_entries("pln-skip")
            .await
            .expect("led")
            .is_empty()
    );

    {
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(ans.text.as_deref(), Some("Skipped → next bill 3 May 2026."));
        assert_eq!(ans.show_alert, Some(false));
        let edits = api.edited_messages.lock().expect("lock");
        let last_edit = edits.last().expect("manage hub refreshed");
        assert_eq!(last_edit.message_id, 77);
        assert!(last_edit.text.contains("<b>Manage Plan</b>"));
        assert!(last_edit.text.contains("3 May 2026"));
        let kb = last_edit.reply_markup.as_ref().expect("kb");
        assert_eq!(kb.inline_keyboard[0][0].text, "✏️ Edit Details");
        assert_eq!(kb.inline_keyboard[0][1].text, "🔔 Remind");
        assert_eq!(kb.inline_keyboard[2][0].text, "⏭ Skip Bill");
        assert_eq!(kb.inline_keyboard[2][1].text, "⏮ Rewind Bill");
        assert_eq!(kb.inline_keyboard[3][0].text, "📜 Activity");
        assert_eq!(kb.inline_keyboard[3][1].text, "⏸ Pause");
    }

    // 5. Rewind steps next_bill_date back to 3 Apr 2026 (earliest) and hides `⏮ Rewind Bill` again!
    handle_callback_query(
        &callback_query(
            "cb-rewind-ok",
            host.clone(),
            host.id,
            77,
            &CallbackAction::Edit {
                plan_id: "pln-skip".to_string(),
                field: "rewind".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host rewind");

    assert_eq!(
        repo.get_plan("pln-skip")
            .await
            .expect("get")
            .expect("plan")
            .plan
            .next_bill_date,
        CivilDate::new(2026, 4, 3).expect("rewound to earliest")
    );
    {
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(ans.text.as_deref(), Some("Rewound → next bill 3 Apr 2026."));
        assert_eq!(ans.show_alert, Some(false));
        let edits = api.edited_messages.lock().expect("lock");
        let last_edit = edits.last().expect("manage hub refreshed after rewind");
        assert!(last_edit.text.contains("3 Apr 2026"));
        let kb = last_edit.reply_markup.as_ref().expect("kb");
        assert!(
            !kb.inline_keyboard
                .iter()
                .flatten()
                .any(|b| b.text == "⏮ Rewind Bill")
        );
    }

    // 6. Paused and archived plans reject skip, skipok, and rewind.
    for (status, field, expected_msg) in [
        (
            PlanStatus::Paused,
            "skip",
            "Only active plans can skip the next bill.",
        ),
        (
            PlanStatus::Paused,
            "skipok",
            "Only active plans can skip the next bill.",
        ),
        (
            PlanStatus::Paused,
            "rewind",
            "Only active plans can rewind the bill date.",
        ),
        (PlanStatus::Archived, "skip", "Plan is archived."),
        (PlanStatus::Archived, "skipok", "Plan is archived."),
        (PlanStatus::Archived, "rewind", "Plan is archived."),
    ] {
        repo.update_plan(
            "pln-skip",
            &PlanPatch {
                status: Some(status),
                ..PlanPatch::default()
            },
            NOW_ISO,
        )
        .await
        .expect("update status");
        handle_callback_query(
            &callback_query(
                "cb-skip-blocked",
                host.clone(),
                host.id,
                77,
                &CallbackAction::Edit {
                    plan_id: "pln-skip".to_string(),
                    field: field.to_string(),
                },
            ),
            &ctx,
        )
        .await
        .expect("blocked skip/rewind");
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(ans.text.as_deref(), Some(expected_msg));
        assert_eq!(ans.show_alert, Some(true));
        assert_eq!(
            repo.get_plan("pln-skip")
                .await
                .expect("get")
                .expect("plan")
                .plan
                .next_bill_date,
            CivilDate::new(2026, 4, 3).expect("unchanged")
        );
    }
}

#[tokio::test]
async fn member_nickname_set_clear_renders_in_status_members_pending_and_blocks_idor() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let group_id = -108200;
    let other_group = -108299;
    let host = user(8201, "Host", Some("host8201"));
    let emoji_member = user(8202, "1️⃣", None);
    let stranger = user(8299, "Secret Outsider", Some("outsider8299"));

    repo.upsert_user(
        "8201",
        "Host",
        Some("host8201"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user("8202", "1️⃣", None, Some(false), None, NOW_ISO)
        .await
        .expect("emoji user");
    repo.upsert_user(
        "8299",
        "Secret Outsider",
        Some("outsider8299"),
        Some(false),
        None,
        NOW_ISO,
    )
    .await
    .expect("stranger");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-nick".to_string(),
        chat_id: group_id.to_string(),
        chat_title: Some("Flatmates".to_string()),
        name: "Music Family".to_string(),
        host_user_id: "8201".to_string(),
        proxy,
        total_cents: 1200,
        cadence: Cadence::Monthly,
        anchor_day: 3,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(2),
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2027, 1, 3).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-nick", "8201", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-nick", "8202", MemberStatus::Active, NOW_ISO)
        .await
        .expect("emoji member");

    // 1. Guards: stranger IDOR (never leaks "Secret Outsider"), host-self, non-host, cross-group.
    for (cq_id, caller, chat_id, target, expected) in [
        (
            "cb-nn-idor",
            host.clone(),
            host.id,
            "8299",
            "Member not found.",
        ),
        (
            "cb-nn-self",
            host.clone(),
            host.id,
            "8201",
            "You can't set a nickname for yourself.",
        ),
        (
            "cb-nn-nonhost",
            emoji_member.clone(),
            group_id,
            "8202",
            "Only the plan host can manage members.",
        ),
        (
            "cb-nn-xgrp",
            host.clone(),
            other_group,
            "8202",
            "Only the plan host can manage members.",
        ),
    ] {
        handle_callback_query(
            &callback_query(
                cq_id,
                caller,
                chat_id,
                60,
                &CallbackAction::MemberAction {
                    plan_id: "pln-nick".to_string(),
                    action: "nn".to_string(),
                    user_id: target.to_string(),
                },
            ),
            &ctx,
        )
        .await
        .expect("guard");
        let ans = api
            .answered_callbacks
            .lock()
            .expect("lock")
            .last()
            .expect("ans")
            .clone();
        assert_eq!(ans.text.as_deref(), Some(expected), "case {cq_id}");
        assert_eq!(ans.show_alert, Some(true), "case {cq_id}");
    }
    assert!(
        !api.all_outbound_text().contains("Secret Outsider"),
        "IDOR stranger name must never leak"
    );

    // 2. Host taps 🏷 Nickname ("nn") on emoji user `1️⃣` -> ForceReply prompt -> >40 chars re-prompts -> "Marcus" saves!
    handle_callback_query(
        &callback_query(
            "cb-nn-ok",
            host.clone(),
            host.id,
            60,
            &CallbackAction::MemberAction {
                plan_id: "pln-nick".to_string(),
                action: "nn".to_string(),
                user_id: "8202".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("nn prompt");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let prompt = msgs.last().expect("prompt");
        assert!(prompt.text.contains("1️⃣"));
        assert!(prompt.text.contains("<code>clear</code>"));
        assert!(matches!(
            prompt.reply_markup,
            Some(ReplyMarkup::ForceReply(_))
        ));
    }

    // Too long (> 40 chars) re-prompts without closing session.
    let too_long = "A".repeat(41);
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(61, host.clone(), &too_long))
            .await
            .expect("too long")
    );
    assert!(
        repo.get_setup_session(&setup_session_key(host.id, host.id), NOW_ISO)
            .await
            .expect("sess")
            .is_some()
    );

    // Valid nickname "Marcus" updates plan_members.nickname and clears session.
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(62, host.clone(), "Marcus"))
            .await
            .expect("set marcus")
    );
    assert!(
        repo.get_setup_session(&setup_session_key(host.id, host.id), NOW_ISO)
            .await
            .expect("sess")
            .is_none()
    );
    assert_eq!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("reply")
            .text,
        "🏷 Nickname updated to <b>Marcus</b>."
    );

    // 3. `/status`, `👥 Members`, single member view, and `PendingClaims` all render "Marcus"!
    handle_command(&ctx, &dm_msg(63, host.clone(), "/status"))
        .await
        .expect("status with nickname");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let text = &msgs.last().expect("status").text;
        assert!(
            text.contains(r#"• <a href="tg://user?id=8202">Marcus</a> — Unbilled ⚠️"#),
            "expected Marcus in /status: {text}"
        );
        assert!(
            !text.contains("1️⃣"),
            "raw emoji should be replaced in /status: {text}"
        );
    }

    handle_callback_query(
        &callback_query(
            "cb-nn-list",
            host.clone(),
            host.id,
            64,
            &CallbackAction::MemberAction {
                plan_id: "pln-nick".to_string(),
                action: "list".to_string(),
                user_id: "0".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("members list with nickname");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let edit = edits.last().expect("list edit");
        assert!(
            edit.text
                .contains(r#"• <a href="tg://user?id=8202">Marcus</a> — Unbilled ⚠️"#)
        );
        let kb = edit.reply_markup.as_ref().expect("kb");
        assert!(
            kb.inline_keyboard
                .iter()
                .flatten()
                .any(|b| b.text.contains("Marcus"))
        );
    }

    handle_callback_query(
        &callback_query(
            "cb-nn-view",
            host.clone(),
            host.id,
            64,
            &CallbackAction::MemberAction {
                plan_id: "pln-nick".to_string(),
                action: "v".to_string(),
                user_id: "8202".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("single member view with nickname");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let edit = edits.last().expect("view edit");
        assert!(
            edit.text
                .contains(r#"<a href="tg://user?id=8202">Marcus</a>"#)
        );
        assert!(edit.text.contains("Telegram: 1️⃣"), "got: {}", edit.text);
        assert!(
            edit.text
                .contains("Bot DM: ⚠️ Not registered (share invite link)"),
            "got: {}",
            edit.text
        );
    }

    repo.create_pending_claim(&PaymentClaim {
        id: "clm-nn-1".to_string(),
        plan_id: "pln-nick".to_string(),
        member_user_id: "8202".to_string(),
        amount_cents: 600,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: NOW_ISO.to_string(),
        reviewed_at: None,
    })
    .await
    .expect("pending claim");
    handle_callback_query(
        &callback_query(
            "cb-nn-pnd",
            host.clone(),
            host.id,
            64,
            &CallbackAction::PendingClaims {
                plan_id: "pln-nick".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("pending claims with nickname");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let edit = edits.last().expect("pending edit");
        assert!(
            edit.text.contains("Marcus"),
            "expected Marcus in pending claims: {}",
            edit.text
        );
    }

    // 4. Clearing nickname via "clear" restores `1️⃣`.
    handle_callback_query(
        &callback_query(
            "cb-nn-clear-prompt",
            host.clone(),
            host.id,
            64,
            &CallbackAction::MemberAction {
                plan_id: "pln-nick".to_string(),
                action: "nn".to_string(),
                user_id: "8202".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("clear prompt");
    assert!(
        handle_setup_text_reply(&ctx, &dm_msg(65, host.clone(), "CLEAR"))
            .await
            .expect("clear reply")
    );
    assert_eq!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("clear msg")
            .text,
        "🏷 Nickname cleared."
    );
    handle_command(&ctx, &dm_msg(66, host, "/status"))
        .await
        .expect("status after clear");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let text = &msgs.last().expect("status").text;
        assert!(
            text.contains(r#"• <a href="tg://user?id=8202">1️⃣</a> — Unbilled ⏳ ⚠️"#),
            "expected restored emoji display name: {text}"
        );
        assert!(!text.contains("Marcus"), "nickname must be cleared: {text}");
    }
    let _ = stranger;
}

#[tokio::test]
async fn mobile_status_layout_badges_short_date_labels_and_four_button_cap() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let host = user(8301, "Host", Some("host8301"));
    repo.upsert_user(
        "8301",
        "Host",
        Some("host8301"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user(
        "8302",
        "PaidFriend",
        Some("paid8302"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("paid friend");
    repo.upsert_user("8303", "NewFriend", None, Some(false), None, NOW_ISO)
        .await
        .expect("new friend");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-mob".to_string(),
        chat_id: "8301".to_string(),
        chat_title: None,
        name: "Streaming".to_string(),
        host_user_id: "8301".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 3,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(3),
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2027, 1, 3).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    for uid in ["8301", "8302", "8303"] {
        repo.upsert_plan_member("pln-mob", uid, MemberStatus::Active, NOW_ISO)
            .await
            .expect("member");
    }
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-mob-1".to_string(),
        plan_id: "pln-mob".to_string(),
        cycle_id: None,
        member_user_id: "8302".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 500,
        note: None,
        actor_user_id: "8301".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("debit");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-mob-2".to_string(),
        plan_id: "pln-mob".to_string(),
        cycle_id: None,
        member_user_id: "8302".to_string(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 500,
        note: None,
        actor_user_id: "8301".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("pay");

    handle_command(&ctx, &dm_msg(1, host, "/status"))
        .await
        .expect("mobile status");
    let msgs = api.sent_messages.lock().expect("lock");
    let status = msgs.last().expect("status msg");

    // Clean mobile formatting assertions
    assert!(
        status.text.contains("<b>Streaming</b> · Monthly"),
        "{}",
        status.text
    );
    assert!(
        status
            .text
            .contains("<b>S$15.00</b> (S$5.00 ea · 3/3 seats)"),
        "{}",
        status.text
    );
    assert!(
        status.text.contains("Next: 3 Jan 2027 · 📍 DM only"),
        "{}",
        status.text
    );
    assert!(
        !status.text.contains("+65 **** 4567"),
        "PayNow mask omitted on /status: {}",
        status.text
    );
    assert_eq!(
        status.link_preview_options,
        Some(LinkPreviewOptions { is_disabled: true }),
        "send_status_view must disable link previews"
    );
    assert!(
        status
            .text
            .contains(r#"• <a href="https://t.me/host8301">Host</a> — Host"#),
        "{}",
        status.text
    );
    assert!(
        status
            .text
            .contains(r#"• <a href="https://t.me/paid8302">PaidFriend</a> — Paid ✅"#),
        "{}",
        status.text
    );
    assert!(
        status
            .text
            .contains(r#"• <a href="tg://user?id=8303">NewFriend</a> — Unbilled ⚠️"#),
        "{}",
        status.text
    );
    assert!(
        status
            .text
            .contains("\n\n<i>✅ Bot DM on · ⚠️ Not registered</i>"),
        "{}",
        status.text
    );

    // <= 4 plan buttons for a hosted plan (excluding the bottom footer `+ New Plan` row)
    let Some(ReplyMarkup::InlineKeyboard(kb)) = &status.reply_markup else {
        panic!("expected inline keyboard");
    };
    assert_eq!(
        kb.inline_keyboard.len(),
        3,
        "expected 2 plan rows + 1 footer row: {:?}",
        kb.inline_keyboard
    );
    let plan_buttons: Vec<_> = kb.inline_keyboard[..2].iter().flatten().collect();
    assert_eq!(
        plan_buttons.len(),
        4,
        "expected exactly 4 plan buttons: {plan_buttons:?}"
    );
    let labels: Vec<&str> = plan_buttons.iter().map(|b| b.text.as_str()).collect();
    assert_eq!(
        labels,
        vec!["💳 Preview QR", "🧾 Bill Now", "👥 Members", "⚙️ Manage"]
    );
    assert_eq!(kb.inline_keyboard[2].len(), 1);
    assert_eq!(kb.inline_keyboard[2][0].text, "➕ New Plan");
}

#[tokio::test]
async fn hybrid_location_label_distinguishes_dm_only_group_and_group_plus_dm() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let host = user(8401, "Host", Some("host8401"));
    let dm_member = user(8402, "DmFriend", Some("dm8402"));
    let grp_member = user(8403, "GrpFriend", None);
    repo.upsert_user(
        "8401",
        "Host",
        Some("host8401"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("host");
    repo.upsert_user(
        "8402",
        "DmFriend",
        Some("dm8402"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("dm member");
    repo.upsert_user("8403", "GrpFriend", None, Some(false), None, NOW_ISO)
        .await
        .expect("grp member");

    let proxy = PayNowProxy::parse("91234567").expect("proxy");
    // 1. Untitled group plan with no DM-enabled non-host member -> "Group"
    repo.create_plan(&CreatePlanInput {
        id: "pln-loc-grp".to_string(),
        chat_id: "-108401".to_string(),
        chat_title: None,
        name: "Untitled Group Plan".to_string(),
        host_user_id: "8401".to_string(),
        proxy: proxy.clone(),
        total_cents: 1000,
        cadence: Cadence::Monthly,
        anchor_day: 5,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(2),
        reminder_days: vec![3, 7],
        next_bill_date: CivilDate::new(2026, 4, 5).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create untitled group plan");
    repo.upsert_plan_member("pln-loc-grp", "8401", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-loc-grp", "8403", MemberStatus::Active, NOW_ISO)
        .await
        .expect("grp member");

    handle_command(&ctx, &dm_msg(1, host.clone(), "/status"))
        .await
        .expect("status untitled group");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("msg");
        assert!(last.text.contains("📍 Group\n"), "{}", last.text);
        assert_eq!(
            last.link_preview_options,
            Some(LinkPreviewOptions { is_disabled: true })
        );
    }

    handle_callback_query(
        &callback_query(
            "cb-loc-menu-1",
            host.clone(),
            host.id,
            50,
            &CallbackAction::Edit {
                plan_id: "pln-loc-grp".to_string(),
                field: "menu".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("manage untitled group");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let last = edits.last().expect("edit");
        assert!(last.text.contains("📍 Group\n"), "{}", last.text);
        assert_eq!(
            last.link_preview_options,
            Some(LinkPreviewOptions { is_disabled: true })
        );
    }

    // 2. Adding a DM-enabled non-host member switches untitled group to "Group + DM"
    repo.upsert_plan_member("pln-loc-grp", "8402", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add dm member");

    handle_command(&ctx, &dm_msg(2, host.clone(), "/status"))
        .await
        .expect("status untitled group + dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("msg");
        assert!(last.text.contains("📍 Group + DM\n"), "{}", last.text);
    }

    handle_callback_query(
        &callback_query(
            "cb-loc-menu-2",
            host.clone(),
            host.id,
            50,
            &CallbackAction::Edit {
                plan_id: "pln-loc-grp".to_string(),
                field: "menu".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("manage untitled group + dm");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let last = edits.last().expect("edit");
        assert!(last.text.contains("📍 Group + DM\n"), "{}", last.text);
    }

    // 3. Setting a group title shows "{title} + DM" when DM member active, and "{title}" when removed
    repo.update_plan(
        "pln-loc-grp",
        &PlanPatch {
            chat_title: Some("SG Housemates".to_string()),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("set title");

    handle_command(&ctx, &dm_msg(3, host.clone(), "/status"))
        .await
        .expect("status titled group + dm");
    assert!(
        api.sent_messages
            .lock()
            .expect("lock")
            .last()
            .expect("msg")
            .text
            .contains("📍 SG Housemates + DM\n")
    );

    repo.upsert_plan_member("pln-loc-grp", "8402", MemberStatus::Removed, NOW_ISO)
        .await
        .expect("remove dm member");

    handle_command(&ctx, &dm_msg(4, host.clone(), "/status"))
        .await
        .expect("status titled group only");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let last = msgs.last().expect("msg");
        assert!(last.text.contains("📍 SG Housemates\n"), "{}", last.text);
        assert!(!last.text.contains("SG Housemates + DM"), "{}", last.text);
    }

    let _ = (dm_member, grp_member);
}

#[tokio::test]
async fn manage_edit_details_and_member_menus_follow_frequency_first_grouping() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        repo: &repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX,
        now_iso: NOW_ISO,
    };

    let host = user(8501, "Host", Some("host8501"));
    let member = user(8502, "Jason", Some("jason8502"));
    repo.upsert_user(
        "8501",
        "Host",
        Some("host8501"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed host");
    repo.upsert_user(
        "8502",
        "Jason",
        Some("jason8502"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed jason");

    let proxy = PayNowProxy::parse("+6591234567").expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-menus".to_string(),
        chat_id: "8501".to_string(),
        chat_title: None,
        name: "Spotify Family".to_string(),
        host_user_id: "8501".to_string(),
        proxy,
        total_cents: 1800,
        cadence: Cadence::Monthly,
        anchor_day: 3,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(3),
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 3).expect("earliest"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-menus", "8501", MemberStatus::Active, NOW_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-menus", "8502", MemberStatus::Active, NOW_ISO)
        .await
        .expect("jason member");
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-menu-1".to_string(),
        plan_id: "pln-menus".to_string(),
        cycle_id: None,
        member_user_id: "8502".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 600,
        note: None,
        actor_user_id: "8501".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("debit jason");

    let row_labels = |kb: &telegram_bot::InlineKeyboardMarkup| -> Vec<Vec<String>> {
        kb.inline_keyboard
            .iter()
            .map(|r| r.iter().map(|b| b.text.clone()).collect())
            .collect()
    };

    // 1. ⚙️ Manage Hub (Active, earliest bill date): frequency-first 5 rows, Rewind omitted.
    handle_callback_query(
        &callback_query(
            "cb-m-1",
            host.clone(),
            host.id,
            70,
            &CallbackAction::Edit {
                plan_id: "pln-menus".to_string(),
                field: "menu".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("manage earliest");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let kb = edits
            .last()
            .expect("edit")
            .reply_markup
            .as_ref()
            .expect("kb");
        assert_eq!(
            row_labels(kb),
            vec![
                vec!["✏️ Edit Details", "🔔 Remind"],
                vec!["📋 Copy Invite", "📤 Share"],
                vec!["⏭ Skip Bill"],
                vec!["📜 Activity", "⏸ Pause"],
                vec!["🗄 Archive", "⬅️ Back"],
            ]
        );
    }

    // 2. ⚙️ Manage Hub (Active, skipped ahead): Row 3 gains `⏮ Rewind Bill`, Row 1 stays `✏️ Edit Details` + `🔔 Remind`!
    repo.update_plan(
        "pln-menus",
        &PlanPatch {
            next_bill_date: Some(CivilDate::new(2026, 5, 3).expect("may 3")),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("advance date");
    handle_callback_query(
        &callback_query(
            "cb-m-2",
            host.clone(),
            host.id,
            70,
            &CallbackAction::Edit {
                plan_id: "pln-menus".to_string(),
                field: "menu".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("manage rewoundable");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let kb = edits
            .last()
            .expect("edit")
            .reply_markup
            .as_ref()
            .expect("kb");
        assert_eq!(
            row_labels(kb),
            vec![
                vec!["✏️ Edit Details", "🔔 Remind"],
                vec!["📋 Copy Invite", "📤 Share"],
                vec!["⏭ Skip Bill", "⏮ Rewind Bill"],
                vec!["📜 Activity", "⏸ Pause"],
                vec!["🗄 Archive", "⬅️ Back"],
            ]
        );
    }

    // 3. ✏️ Edit Details sub-menu: logically grouped 5 rows.
    handle_callback_query(
        &callback_query(
            "cb-m-3",
            host.clone(),
            host.id,
            70,
            &CallbackAction::Edit {
                plan_id: "pln-menus".to_string(),
                field: "fields".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("edit details");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let kb = edits
            .last()
            .expect("edit")
            .reply_markup
            .as_ref()
            .expect("kb");
        assert_eq!(
            row_labels(kb),
            vec![
                vec!["✏️ Name", "💰 Price"],
                vec!["📅 Bill Day", "🔁 Cadence"],
                vec!["🎯 Split Seats", "👤 Host Split"],
                vec!["⚖️ Odd Cents", "🔔 Reminders"],
                vec!["💳 PayNow", "⬅️ Manage"],
            ]
        );
    }

    // 4. 👥 Members -> Single Member View: logically grouped 4 rows.
    handle_callback_query(
        &callback_query(
            "cb-m-4",
            host.clone(),
            host.id,
            70,
            &CallbackAction::MemberAction {
                plan_id: "pln-menus".to_string(),
                action: "v".to_string(),
                user_id: "8502".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("member view");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let kb = edits
            .last()
            .expect("edit")
            .reply_markup
            .as_ref()
            .expect("kb");
        assert_eq!(
            row_labels(kb),
            vec![
                vec!["✅ Mark Paid (S$6.00)", "➕ Charge (S$6.00)"],
                vec!["💳 Credit", "➕ Custom Charge"],
                vec!["🏷 Nickname", "⏸ Pause"],
                vec!["❌ Remove", "⬅️ Members"],
            ]
        );
    }

    let _ = member;
}
