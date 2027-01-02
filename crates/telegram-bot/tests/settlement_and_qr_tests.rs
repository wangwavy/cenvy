use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ledger_core::{
    Cadence, CivilDate, ClaimStatus, LedgerEntry, LedgerEntryKind, MemberStatus, PaymentClaim,
    PlanStatus, RoundingMode, compute_member_balances, format_utc_rfc3339,
};
use paynow_qr::{PayNowPayloadOptions, PayNowProxy, PngOptions, generate_paynow_qr_png};
use storage::{
    CenvyRepository, CreatePlanInput, PlanPatch, ProxyCipher, SqlExecutor, SqlRow, SqlStatement,
    SqlValue, SqliteExecutor, StorageError, run_migrations,
};
use telegram_bot::{
    AnswerCallbackQueryRequest, BotContext, BotError, CallbackAction, EditMessageTextRequest,
    EphemeralMessageParameters, ForceReply, IdGenerator, ReplyMarkup, SendDocumentRequest,
    SendMessageRequest, SendPhotoFileIdRequest, SendPhotoRequest, TelegramApi, TelegramApiError,
    TelegramCallbackQuery, TelegramChat, TelegramMessage, TelegramPhotoSize, TelegramUpdate,
    TelegramUser, decode_callback, encode_callback, handle_callback_query, handle_telegram_update,
};

const RAW_MOBILE: &str = "+6591234567";
const RAW_MOBILE_DIGITS: &str = "91234567";
const MASKED_MOBILE: &str = "+65 **** 4567";
const GROUP_CHAT_ID: i64 = -1001234567890;
/// `2026-04-01T01:00:00Z` = `2026-04-01T09:00:00+08:00` (SGT date 2026-04-01).
const NOW_UNIX_SECS: i64 = 1_775_005_200;
const NOW_ISO: &str = "2026-04-01T01:00:00Z";
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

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
    sent_photos: Mutex<Vec<SendPhotoRequest>>,
    sent_photo_file_ids: Mutex<Vec<SendPhotoFileIdRequest>>,
    sent_documents: Mutex<Vec<SendDocumentRequest>>,
    edited_messages: Mutex<Vec<EditMessageTextRequest>>,
    answered_callbacks: Mutex<Vec<AnswerCallbackQueryRequest>>,
    deleted_messages: Mutex<Vec<(String, i64)>>,
    fail_ephemeral_photo: AtomicBool,
    fail_dm_photo: AtomicBool,
    fail_dm_photo_file_id_403: AtomicBool,
    fail_send_message: AtomicBool,
    fail_dm_send_message_403: AtomicBool,
    next_message_id: AtomicU64,
    sent_message_ids: Mutex<Vec<i64>>,
    /// Optional per-(chat_id, user_id) mock responses for `getChatMember` (`Ok(status)` or `Err(http_status)`).
    chat_member_statuses: Mutex<BTreeMap<(String, i64), Result<String, u16>>>,
}

impl MockTelegramApi {
    fn new() -> Self {
        Self {
            next_message_id: AtomicU64::new(200),
            ..Self::default()
        }
    }

    fn clear_records(&self) {
        self.sent_messages.lock().expect("lock").clear();
        self.sent_message_ids.lock().expect("lock").clear();
        self.sent_photos.lock().expect("lock").clear();
        self.sent_photo_file_ids.lock().expect("lock").clear();
        self.sent_documents.lock().expect("lock").clear();
        self.edited_messages.lock().expect("lock").clear();
        self.answered_callbacks.lock().expect("lock").clear();
        self.deleted_messages.lock().expect("lock").clear();
    }

    fn last_prompt_msg(&self, chat_id: i64) -> TelegramMessage {
        let message_id = *self
            .sent_message_ids
            .lock()
            .expect("lock")
            .last()
            .expect("at least one sent message");
        TelegramMessage {
            document: None,
            message_thread_id: None,
            is_topic_message: false,
            contact: None,
            new_chat_members: Vec::new(),
            left_chat_member: None,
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
            migrate_to_chat_id: None,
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
        for p in self.sent_photo_file_ids.lock().expect("lock").iter() {
            if let Some(cap) = &p.caption {
                out.push_str(cap);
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
            document: None,
            message_thread_id: None,
            is_topic_message: false,
            contact: None,
            new_chat_members: Vec::new(),
            left_chat_member: None,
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
            migrate_to_chat_id: None,
        }
    }
}

impl TelegramApi for MockTelegramApi {
    async fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req
            .chat_id
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let text = Some(req.text.clone());
        self.sent_messages.lock().expect("lock").push(req);
        if self.fail_send_message.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 500,
                description: "Internal Server Error: sendMessage failed".to_string(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        if chat_id > 0 && self.fail_dm_send_message_403.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 403,
                description: "Forbidden: bot was blocked by the user".to_string(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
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
        let is_ephemeral = req.ephemeral.is_some();
        let chat_id = req
            .chat_id
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let cap = req.caption.clone();
        self.sent_photos.lock().expect("lock").push(req);

        if is_ephemeral && self.fail_ephemeral_photo.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 400,
                description: "Bad Request: ephemeral_message_parameters unsupported".to_string(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        if !is_ephemeral && self.fail_dm_photo.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 403,
                description: "Forbidden: bot was blocked by the user".to_string(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }

        Ok(self.fake_msg(chat_id, cap))
    }

    async fn send_photo_file_id(
        &self,
        req: SendPhotoFileIdRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        let cap = req.caption.clone();
        self.sent_photo_file_ids.lock().expect("lock").push(req);
        if chat_id > 0 && self.fail_dm_photo_file_id_403.load(Ordering::Relaxed) {
            return Err(TelegramApiError {
                status_code: 403,
                description: "Forbidden: bot was blocked by the user".to_string(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        Ok(self.fake_msg(chat_id, cap))
    }

    async fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        let cap = req.caption.clone();
        self.sent_documents.lock().expect("lock").push(req);
        Ok(self.fake_msg(chat_id, cap))
    }

    async fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        let text = Some(req.text.clone());
        self.edited_messages.lock().expect("lock").push(req);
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
        Ok(())
    }

    async fn raw_call(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, TelegramApiError> {
        if method == "getChatMember"
            && let (Some(chat_id), Some(user_id)) = (
                payload.get("chat_id").and_then(serde_json::Value::as_str),
                payload.get("user_id").and_then(serde_json::Value::as_i64),
            )
            && let Some(entry) = self
                .chat_member_statuses
                .lock()
                .expect("lock")
                .get(&(chat_id.to_owned(), user_id))
                .cloned()
        {
            return match entry {
                Ok(status) => Ok(serde_json::json!({ "status": status })),
                Err(code) => Err(TelegramApiError {
                    status_code: code,
                    description: format!("mock getChatMember error {code}"),
                    retry_after_sec: None,
                    migrate_to_chat_id: None,
                }),
            };
        }
        Ok(serde_json::json!({}))
    }
}

async fn setup_repo() -> CenvyRepository<SqliteExecutor> {
    let exec = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&exec).await.expect("migrations");
    let cipher = ProxyCipher::from_raw_key(&[0x42u8; 32]);
    CenvyRepository::new(exec, cipher)
}

fn make_ctx<'a>(
    repo: &'a CenvyRepository<SqliteExecutor>,
    api: &'a MockTelegramApi,
    ids: &'a SeqIdGen,
) -> BotContext<'a, SqliteExecutor, MockTelegramApi, SeqIdGen> {
    BotContext {
        topic: None,
        repo,
        api,
        ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX_SECS,
        now_iso: NOW_ISO,
    }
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

fn group_msg(chat_id: i64, message_id: i64, from: TelegramUser, text: &str) -> TelegramMessage {
    TelegramMessage {
        document: None,
        message_thread_id: None,
        is_topic_message: false,
        contact: None,
        new_chat_members: Vec::new(),
        left_chat_member: None,
        message_id,
        ephemeral_message_id: None,
        from: Some(from),
        chat: TelegramChat {
            id: chat_id,
            chat_type: "supergroup".to_string(),
            title: Some("Flatmates".to_string()),
            username: None,
        },
        text: Some(text.to_string()),
        caption: None,
        photo: Vec::new(),
        reply_to_message: None,
        entities: Vec::new(),
        users_shared: None,
        migrate_to_chat_id: None,
    }
}

fn callback_update(
    update_id: i64,
    cq_id: &str,
    from: TelegramUser,
    chat_id: i64,
    message_id: i64,
    action: &CallbackAction,
) -> TelegramUpdate {
    let data = encode_callback(action).expect("encode callback");
    TelegramUpdate {
        update_id,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: cq_id.to_string(),
            from: from.clone(),
            message: Some(group_msg(chat_id, message_id, from, "card")),
            data: Some(data),
        }),
    }
}

async fn seed_plan(repo: &CenvyRepository<SqliteExecutor>, plan_id: &str, host_id: i64) {
    let host_id_str = host_id.to_string();
    repo.upsert_user(
        &host_id_str,
        "Host",
        Some("host"),
        Some(false),
        None,
        NOW_ISO,
    )
    .await
    .expect("upsert host");
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("valid proxy");
    repo.create_plan(&CreatePlanInput {
        id: plan_id.to_string(),
        chat_id: GROUP_CHAT_ID.to_string(),
        chat_title: None,
        name: "Spotify Family".to_string(),
        host_user_id: host_id_str,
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
}

async fn add_debit(
    repo: &CenvyRepository<SqliteExecutor>,
    entry_id: &str,
    plan_id: &str,
    member_id: i64,
    amount_cents: i64,
) {
    repo.append_ledger_entry(&LedgerEntry {
        id: entry_id.to_string(),
        plan_id: plan_id.to_string(),
        cycle_id: None,
        member_user_id: member_id.to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents,
        note: Some("2026-04".to_string()),
        actor_user_id: "10".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("append debit");
}

/// The button that confirms every payment waiting right now.
async fn confirm_all(repo: &CenvyRepository<SqliteExecutor>, plan_id: &str) -> CallbackAction {
    let pending = repo.list_pending_claims(plan_id).await.expect("pending");
    let mut claims: Vec<String> = pending
        .iter()
        .map(|c| format!("{}={}", c.id, c.amount_cents))
        .collect();
    claims.sort_unstable();
    let hash = claims
        .join(",")
        .bytes()
        .fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
    CallbackAction::BulkConfirmStep2 {
        plan_id: plan_id.to_owned(),
        claims: format!("{hash:08x}"),
    }
}

#[tokio::test]
async fn qr_callback_sends_ephemeral_paynow_png_with_masked_proxy_and_exact_amount() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;

    let alice = user(20, "Alice", Some("alice"));
    let update = callback_update(
        1,
        "cq-qr-1",
        alice,
        GROUP_CHAT_ID,
        50,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );

    handle_telegram_update(&update, &ctx)
        .await
        .expect("handle qr update");

    let photos = api.sent_photos.lock().expect("lock");
    assert_eq!(photos.len(), 1);
    let photo = &photos[0];
    assert_eq!(photo.chat_id, None);
    assert_eq!(
        photo.ephemeral,
        Some(EphemeralMessageParameters {
            callback_query_id: Some("cq-qr-1".to_string()),
            receiver_user_id: None,
            replace_callback_query_message: None,
        })
    );
    assert!(photo.photo_png.starts_with(PNG_MAGIC));
    let caption = photo.caption.as_deref().expect("caption");
    assert!(caption.contains("Spotify Family"));
    assert!(caption.contains("S$3.50"));
    assert!(caption.contains(MASKED_MOBILE));
    assert!(caption.contains("SpotifyFamily-Apr26-Alice"));

    // Verify `[ ✅ I Paid S$3.50 ]` button, which names the amount the QR is for.
    let Some(ReplyMarkup::InlineKeyboard(kb)) = &photo.reply_markup else {
        panic!("expected inline keyboard on QR photo");
    };
    let paid_btn = kb
        .inline_keyboard
        .iter()
        .flatten()
        .find(|b| b.text.contains("I Paid S$3.50"))
        .expect("paid button");
    assert_eq!(
        paid_btn.callback_data.as_deref().and_then(decode_callback),
        Some(CallbackAction::PaidUpTo {
            plan_id: "pln-1".to_string(),
            cents: 350,
            owed: 350,
        })
    );
    drop(photos);

    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].callback_query_id, "cq-qr-1");
    drop(answers);

    let all_text = api.all_outbound_text();
    assert!(!all_text.contains(RAW_MOBILE));
    assert!(!all_text.contains(RAW_MOBILE_DIGITS));
}

#[tokio::test]
async fn qr_callback_in_group_prefers_ephemeral_in_group_even_when_dm_opted_in_and_falls_back_to_dm()
 {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    repo.upsert_user(
        "20",
        "Alice",
        Some("alice"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("upsert alice");
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;

    let alice = user(20, "Alice", Some("alice"));
    let update = callback_update(
        2,
        "cq-qr-group-eph",
        alice.clone(),
        GROUP_CHAT_ID,
        51,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );

    handle_telegram_update(&update, &ctx)
        .await
        .expect("handle qr ephemeral-first in group");

    // Even when dm_enabled == true, group QR tap stays privately in the group via ephemeral sendPhoto FIRST!
    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].chat_id, None);
        assert_eq!(
            photos[0].ephemeral,
            Some(EphemeralMessageParameters {
                callback_query_id: Some("cq-qr-group-eph".to_string()),
                receiver_user_id: None,
                replace_callback_query_message: None,
            })
        );
        assert!(photos[0].photo_png.starts_with(PNG_MAGIC));
        let caption = photos[0].caption.as_deref().expect("caption");
        assert!(caption.contains("S$3.50"));
        assert!(caption.contains(MASKED_MOBILE));
    }

    // No public group message sent.
    assert!(api.sent_messages.lock().expect("lock").is_empty());

    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].text.as_deref(), Some("PayNow QR sent!"));
    }

    // If ephemeral photo fails, fall back to saveable DM photo when dm_enabled == true.
    api.clear_records();
    api.fail_ephemeral_photo.store(true, Ordering::Relaxed);
    let fallback_upd = callback_update(
        21,
        "cq-qr-eph-fallback-dm",
        alice,
        GROUP_CHAT_ID,
        52,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&fallback_upd, &ctx)
        .await
        .expect("ephemeral fail -> dm fallback");

    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 2);
        assert!(photos[0].ephemeral.is_some());
        assert_eq!(photos[1].ephemeral, None);
        assert_eq!(photos[1].chat_id.as_deref(), Some("20"));
    }
    assert!(
        repo.get_user("20")
            .await
            .expect("get alice")
            .expect("exists")
            .dm_enabled
    );
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Sent PayNow QR to your DM (tap Save to Gallery)!")
    );

    let all_text = api.all_outbound_text();
    assert!(!all_text.contains(RAW_MOBILE_DIGITS));
}

#[tokio::test]
async fn qr_callback_ephemeral_failure_falls_back_to_deeplink_without_leaking_balance() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    api.fail_ephemeral_photo.store(true, Ordering::Relaxed);
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    repo.upsert_user("21", "Bob", Some("bob"), Some(false), None, NOW_ISO)
        .await
        .expect("upsert bob");
    add_debit(&repo, "led-d1", "pln-1", 21, 350).await;

    let bob = user(21, "Bob", Some("bob"));
    let update = callback_update(
        3,
        "cq-qr-dl",
        bob,
        GROUP_CHAT_ID,
        52,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );

    handle_telegram_update(&update, &ctx)
        .await
        .expect("handle qr deeplink fallback");

    // Only the failed ephemeral attempt occurred; no DM attempt since dm_enabled == false.
    assert_eq!(api.sent_photos.lock().expect("lock").len(), 1);

    let msgs = api.sent_messages.lock().expect("lock");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].chat_id.as_deref(), Some("-1001234567890"));
    assert!(!msgs[0].text.contains("3.50"));
    assert!(!msgs[0].text.contains("350"));
    assert!(!msgs[0].text.contains(RAW_MOBILE_DIGITS));

    let Some(ReplyMarkup::InlineKeyboard(kb)) = &msgs[0].reply_markup else {
        panic!("expected deep-link inline keyboard");
    };
    let dl_btn = kb
        .inline_keyboard
        .iter()
        .flatten()
        .find(|b| b.url.as_deref() == Some("https://t.me/CenvyBot?start=qr_pln-1"))
        .expect("deep-link url button");
    assert!(dl_btn.callback_data.is_none());
    drop(msgs);

    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].callback_query_id, "cq-qr-dl");
}

#[tokio::test]
async fn qr_callback_settled_credited_and_host_preview_send_editable_paynow_qr() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    repo.upsert_user("20", "Alice", None, None, None, NOW_ISO)
        .await
        .expect("alice");
    repo.upsert_plan_member("pln-1", "20", MemberStatus::Paused, NOW_ISO)
        .await
        .expect("alice in the plan");
    // Member 20 has 0 balance (no entries). Member 21 has -500 credit. Host is 10.
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-c1".to_string(),
        plan_id: "pln-1".to_string(),
        cycle_id: None,
        member_user_id: "21".to_string(),
        kind: LedgerEntryKind::CreditPrepay,
        amount_cents: 500,
        note: Some("prepay".to_string()),
        actor_user_id: "10".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("append credit");

    let settled = callback_update(
        4,
        "cq-settled",
        user(20, "Alice", None),
        GROUP_CHAT_ID,
        53,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&settled, &ctx)
        .await
        .expect("settled qr");

    let credited = callback_update(
        5,
        "cq-credit",
        user(21, "Bob", None),
        GROUP_CHAT_ID,
        54,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&credited, &ctx)
        .await
        .expect("credited qr");

    let host_preview = callback_update(
        6,
        "cq-host-preview",
        user(10, "Host", None),
        GROUP_CHAT_ID,
        55,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&host_preview, &ctx)
        .await
        .expect("host preview qr");

    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 3);
        for p in photos.iter() {
            assert!(p.photo_png.starts_with(PNG_MAGIC));
            assert_eq!(
                p.reply_markup, None,
                "editable QR must not attach an I Paid button"
            );
        }

        let cap_settled = photos[0].caption.as_deref().expect("settled caption");
        assert!(cap_settled.contains("Balance: <b>S$0.00</b>"));
        assert!(cap_settled.contains("(editable amount)"));
        assert!(cap_settled.contains(MASKED_MOBILE));

        let cap_credit = photos[1].caption.as_deref().expect("credit caption");
        assert!(cap_credit.contains("Credit: <b>S$5.00</b>"));
        assert!(cap_credit.contains("(editable amount)"));

        let cap_host = photos[2].caption.as_deref().expect("host caption");
        assert!(cap_host.contains("Your PayNow QR"));
        assert!(cap_host.contains("(editable amount)"));
    }

    // Once active members join (2 billable members + host = 3 slots -> S$7.00/person),
    // settled, credited, and host preview switch to LOCKED per-person QRs.
    api.clear_records();
    repo.upsert_plan_member("pln-1", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add alice");
    repo.upsert_plan_member("pln-1", "21", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add bob");

    handle_telegram_update(
        &callback_update(
            7,
            "cq-settled-locked",
            user(20, "Alice", None),
            GROUP_CHAT_ID,
            56,
            &CallbackAction::Qr {
                plan_id: "pln-1".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("settled locked qr");
    handle_telegram_update(
        &callback_update(
            8,
            "cq-credit-locked",
            user(21, "Bob", None),
            GROUP_CHAT_ID,
            57,
            &CallbackAction::Qr {
                plan_id: "pln-1".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("credited locked qr");
    handle_telegram_update(
        &callback_update(
            9,
            "cq-host-locked",
            user(10, "Host", None),
            GROUP_CHAT_ID,
            58,
            &CallbackAction::Qr {
                plan_id: "pln-1".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host locked qr");

    let locked_photos = api.sent_photos.lock().expect("lock");
    assert_eq!(locked_photos.len(), 3);
    let cap_settled_l = locked_photos[0].caption.as_deref().expect("settled locked");
    assert!(cap_settled_l.contains("Share: <b>S$7.00</b>"));
    assert!(cap_settled_l.contains("SpotifyFamily-Apr26-Alice"));
    assert!(locked_photos[0].reply_markup.is_some());

    let cap_credit_l = locked_photos[1].caption.as_deref().expect("credit locked");
    assert!(cap_credit_l.contains("Credit: <b>S$5.00</b>"));
    assert!(cap_credit_l.contains("One bill: <b>S$7.00</b>"));
    assert!(cap_credit_l.contains("SpotifyFamily-Apr26-Bob"));
    assert!(locked_photos[1].reply_markup.is_some());

    let cap_host_l = locked_photos[2].caption.as_deref().expect("host locked");
    assert!(cap_host_l.contains("— <b>S$7.00</b> each"));
    assert!(cap_host_l.contains("Ref: <code>SpotifyFamily-Apr26</code>"));
    assert!(cap_host_l.contains("one person's share"));
    assert_eq!(locked_photos[2].reply_markup, None);
    drop(locked_photos);

    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 3);
    for ans in answers.iter() {
        assert_eq!(ans.show_alert, Some(false));
        assert_eq!(ans.text.as_deref(), Some("PayNow QR sent!"));
    }
    drop(answers);

    let all_text = api.all_outbound_text();
    assert!(!all_text.contains(RAW_MOBILE_DIGITS));
}

#[tokio::test]
async fn two_step_settlement_paid_guards_non_host_confirms_and_is_race_safe() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;

    let host = user(10, "Host", Some("host"));
    let alice = user(20, "Alice", Some("alice"));
    let outsider = user(99, "Eve", Some("eve"));

    // 1. Alice taps Paid -> pending claim created + host confirmation card posted.
    let paid_upd = callback_update(
        10,
        "cq-paid-1",
        alice.clone(),
        GROUP_CHAT_ID,
        60,
        &CallbackAction::Paid {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&paid_upd, &ctx)
        .await
        .expect("paid tap");

    let pending = repo.list_pending_claims("pln-1").await.expect("pending");
    assert_eq!(pending.len(), 1);
    let claim_id = pending[0].id.clone();
    assert_eq!(pending[0].amount_cents, 350);
    assert_eq!(pending[0].member_user_id, "20");

    // Verify confirmation card buttons + private optional-proof follow-up to member.
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2);
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &msgs[0].reply_markup else {
            panic!("expected confirmation card inline keyboard");
        };
        let actions: Vec<CallbackAction> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(actions.contains(&CallbackAction::ConfirmClaim {
            claim_id: claim_id.clone()
        }));
        assert!(actions.contains(&CallbackAction::RejectClaim {
            claim_id: claim_id.clone()
        }));
        // With one payment waiting, Confirm All would be the same button twice.
        assert!(!actions.contains(&CallbackAction::BulkConfirm {
            plan_id: "pln-1".to_string()
        }));
        assert!(msgs[1].text.contains("Told the host you paid"));
    }

    // Duplicate Paid tap by Alice is rejected with alert and does not create another claim.
    api.clear_records();
    let dup_paid = callback_update(
        11,
        "cq-paid-dup",
        alice.clone(),
        GROUP_CHAT_ID,
        60,
        &CallbackAction::Paid {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&dup_paid, &ctx)
        .await
        .expect("dup paid");
    assert_eq!(
        repo.list_pending_claims("pln-1")
            .await
            .expect("pending")
            .len(),
        1
    );
    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].show_alert, Some(true));
        assert!(api.sent_messages.lock().expect("lock").is_empty());
    }

    // 2. Non-host taps ConfirmClaim, RejectClaim, BulkConfirm -> all rejected with alert, zero ledger mutation.
    api.clear_records();
    for (idx, action) in [
        CallbackAction::ConfirmClaim {
            claim_id: claim_id.clone(),
        },
        CallbackAction::RejectClaim {
            claim_id: claim_id.clone(),
        },
        CallbackAction::BulkConfirm {
            plan_id: "pln-1".to_string(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        let unauth = callback_update(
            20 + idx as i64,
            &format!("cq-unauth-{idx}"),
            outsider.clone(),
            GROUP_CHAT_ID,
            61,
            &action,
        );
        handle_telegram_update(&unauth, &ctx)
            .await
            .expect("unauth tap");
    }

    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 3);
        for ans in answers.iter() {
            assert_eq!(ans.show_alert, Some(true));
            assert!(
                ans.text
                    .as_deref()
                    .unwrap_or("")
                    .contains("Only the plan host")
            );
        }
        assert!(api.edited_messages.lock().expect("lock").is_empty());
    }
    assert_eq!(
        repo.get_claim(&claim_id)
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Pending
    );
    assert_eq!(
        repo.list_ledger_entries("pln-1")
            .await
            .expect("entries")
            .len(),
        1
    );

    // 3. Host taps ConfirmClaim (Step 1) -> asks to verify in bank app without crediting ledger.
    api.clear_records();
    let confirm_step1 = callback_update(
        30,
        "cq-confirm-1",
        host.clone(),
        GROUP_CHAT_ID,
        61,
        &CallbackAction::ConfirmClaim {
            claim_id: claim_id.clone(),
        },
    );
    handle_telegram_update(&confirm_step1, &ctx)
        .await
        .expect("host confirm step 1");

    assert_eq!(
        repo.get_claim(&claim_id)
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Pending
    );
    assert_eq!(
        repo.list_ledger_entries("pln-1")
            .await
            .expect("entries")
            .len(),
        1
    );
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.contains("Verify in your bank app"));
    }

    // 3b. Host taps ConfirmClaimStep2 (Step 2) -> credits ledger, brings balance to 0, edits card.
    api.clear_records();
    let confirm_step2 = callback_update(
        300,
        "cq-confirm-2",
        host.clone(),
        GROUP_CHAT_ID,
        61,
        &CallbackAction::ConfirmClaimStep2 {
            claim_id: claim_id.clone(),
        },
    );
    handle_telegram_update(&confirm_step2, &ctx)
        .await
        .expect("host confirm step 2");

    let claim_after = repo
        .get_claim(&claim_id)
        .await
        .expect("claim")
        .expect("exists");
    assert_eq!(claim_after.status, ClaimStatus::Confirmed);

    let entries = repo.list_ledger_entries("pln-1").await.expect("entries");
    assert_eq!(entries.len(), 2);
    let balances = compute_member_balances(&entries).expect("balances");
    assert_eq!(balances.get("20").copied(), Some(0));

    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.contains("Confirmed"));
        assert_eq!(edits[0].reply_markup, None);
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
    }

    // 4. Second racing ConfirmClaimStep2 tap -> returns cleanly without double-crediting or re-editing!
    api.clear_records();
    let race_confirm = callback_update(
        31,
        "cq-confirm-race",
        host,
        GROUP_CHAT_ID,
        61,
        &CallbackAction::ConfirmClaimStep2 {
            claim_id: claim_id.clone(),
        },
    );
    handle_telegram_update(&race_confirm, &ctx)
        .await
        .expect("racing confirm");

    let entries_after = repo.list_ledger_entries("pln-1").await.expect("entries");
    assert_eq!(entries_after.len(), 2);
    let balances_after = compute_member_balances(&entries_after).expect("balances");
    assert_eq!(balances_after.get("20").copied(), Some(0));
    // The card the host tapped is out of date, so it now shows what happened.
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.contains("already confirmed"));
        assert_eq!(edits[0].reply_markup, None);
    }
    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].text.as_deref(), Some("Already processed."));
}

#[tokio::test]
async fn host_reject_claim_leaves_balance_owed_and_handles_racing_tap() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;

    let host = user(10, "Host", None);
    let alice = user(20, "Alice", None);

    let paid_upd = callback_update(
        40,
        "cq-paid",
        alice,
        GROUP_CHAT_ID,
        70,
        &CallbackAction::Paid {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&paid_upd, &ctx).await.expect("paid");
    let claim_id = repo.list_pending_claims("pln-1").await.expect("pending")[0]
        .id
        .clone();

    api.clear_records();
    let reject_upd = callback_update(
        41,
        "cq-reject-1",
        host.clone(),
        GROUP_CHAT_ID,
        71,
        &CallbackAction::RejectClaim {
            claim_id: claim_id.clone(),
        },
    );
    handle_telegram_update(&reject_upd, &ctx)
        .await
        .expect("reject");

    assert_eq!(
        repo.get_claim(&claim_id)
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Rejected
    );
    let entries = repo.list_ledger_entries("pln-1").await.expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        compute_member_balances(&entries)
            .expect("bal")
            .get("20")
            .copied(),
        Some(350)
    );
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.contains("Marked not received"));
    }

    // A racing reject changes nothing, and the old card says so.
    api.clear_records();
    let race_reject = callback_update(
        42,
        "cq-reject-race",
        host,
        GROUP_CHAT_ID,
        71,
        &CallbackAction::RejectClaim { claim_id },
    );
    handle_telegram_update(&race_reject, &ctx)
        .await
        .expect("race reject");
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.contains("marked not received"));
    }
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Already processed.")
    );
}

#[tokio::test]
async fn bulk_confirm_confirms_multiple_pending_claims() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;
    add_debit(&repo, "led-d2", "pln-1", 21, 700).await;

    let host = user(10, "Host", None);
    let alice = user(20, "Alice", None);
    let bob = user(21, "Bob", None);

    handle_telegram_update(
        &callback_update(
            50,
            "cq-p1",
            alice,
            GROUP_CHAT_ID,
            80,
            &CallbackAction::Paid {
                plan_id: "pln-1".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice paid");

    handle_telegram_update(
        &callback_update(
            51,
            "cq-p2",
            bob,
            GROUP_CHAT_ID,
            81,
            &CallbackAction::Paid {
                plan_id: "pln-1".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("bob paid");

    assert_eq!(
        repo.list_pending_claims("pln-1")
            .await
            .expect("pending")
            .len(),
        2
    );

    api.clear_records();
    let bulk_upd = callback_update(
        52,
        "cq-bulk",
        host.clone(),
        GROUP_CHAT_ID,
        82,
        &CallbackAction::BulkConfirm {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&bulk_upd, &ctx)
        .await
        .expect("bulk confirm step 1");
    assert_eq!(
        repo.list_pending_claims("pln-1")
            .await
            .expect("pending")
            .len(),
        2,
        "BulkConfirm step 1 must not credit ledger yet"
    );
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.contains("Verify in your bank app"));
    }

    api.clear_records();
    let bulk_step2 = callback_update(
        53,
        "cq-bulk2",
        host,
        GROUP_CHAT_ID,
        82,
        &confirm_all(&repo, "pln-1").await,
    );
    handle_telegram_update(&bulk_step2, &ctx)
        .await
        .expect("bulk confirm step 2");

    assert!(
        repo.list_pending_claims("pln-1")
            .await
            .expect("pending")
            .is_empty()
    );
    let entries = repo.list_ledger_entries("pln-1").await.expect("entries");
    let balances = compute_member_balances(&entries).expect("balances");
    assert_eq!(balances.get("20").copied(), Some(0));
    assert_eq!(balances.get("21").copied(), Some(0));

    let edits = api.edited_messages.lock().expect("lock");
    assert_eq!(edits.len(), 1);
    assert!(edits[0].text.contains("Confirmed 2 pending payments"));
    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
}

#[tokio::test]
async fn join_and_snooze_callbacks_update_membership_and_snooze_date() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    let alice = user(20, "Alice", Some("alice"));

    // Join adds member.
    let join_upd = callback_update(
        60,
        "cq-join",
        alice.clone(),
        GROUP_CHAT_ID,
        90,
        &CallbackAction::Join {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&join_upd, &ctx).await.expect("join");

    let members = repo.list_plan_members("pln-1").await.expect("members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, "20");
    assert_eq!(members[0].status, MemberStatus::Active);
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Joined Spotify Family! Tap Get DMs to get your bills privately too.")
    );

    // Snooze sets snoozed_until_sgt = today (2026-04-01) + 2 days = 2026-04-03.
    api.clear_records();
    let snooze_upd = callback_update(
        61,
        "cq-snooze",
        alice,
        GROUP_CHAT_ID,
        91,
        &CallbackAction::Snooze {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&snooze_upd, &ctx)
        .await
        .expect("snooze");

    let members = repo.list_plan_members("pln-1").await.expect("members");
    assert_eq!(
        members[0].snoozed_until_sgt,
        Some(CivilDate::new(2026, 4, 3).expect("date"))
    );
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("No reminders until 3 Apr 2026.")
    );
}

#[tokio::test]
async fn router_preserves_dm_opt_in_and_ignores_unrelated_group_text() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    let alice = user(20, "Alice", Some("alice"));
    repo.upsert_user(
        "20",
        "Alice",
        Some("alice"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed dm opt-in");

    // Non-command group message with no active setup session -> quietly ignored, dm_enabled preserved.
    let chatter = TelegramUpdate {
        update_id: 70,
        my_chat_member: None,
        message: Some(group_msg(
            GROUP_CHAT_ID,
            100,
            alice.clone(),
            "hello everyone",
        )),
        callback_query: None,
    };
    handle_telegram_update(&chatter, &ctx)
        .await
        .expect("chatter");

    assert!(api.sent_messages.lock().expect("lock").is_empty());
    let stored = repo.get_user("20").await.expect("user").expect("exists");
    assert!(stored.dm_enabled);

    // Command message -> dispatched to handle_command.
    let help = TelegramUpdate {
        update_id: 71,
        my_chat_member: None,
        message: Some(group_msg(GROUP_CHAT_ID, 101, alice.clone(), "/help")),
        callback_query: None,
    };
    handle_telegram_update(&help, &ctx).await.expect("help");
    assert_eq!(api.sent_messages.lock().expect("lock").len(), 1);
    assert!(
        api.sent_messages.lock().expect("lock")[0]
            .text
            .contains("<b>Help</b>")
    );

    // Unknown callback payload still answers callback query.
    api.clear_records();
    let bad_cq = TelegramCallbackQuery {
        id: "cq-bad".to_string(),
        from: alice,
        message: None,
        data: Some("bogus:payload".to_string()),
    };
    handle_callback_query(&bad_cq, &ctx)
        .await
        .expect("bad callback");
    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].callback_query_id, "cq-bad");
}

#[tokio::test]
async fn qr_callback_ephemeral_and_dm_failure_falls_back_to_deeplink() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    api.fail_ephemeral_photo.store(true, Ordering::Relaxed);
    api.fail_dm_photo.store(true, Ordering::Relaxed);
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    repo.upsert_user(
        "20",
        "Alice",
        Some("alice"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("upsert alice");
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;

    let alice = user(20, "Alice", Some("alice"));
    let update = callback_update(
        80,
        "cq-qr-both-fail",
        alice,
        GROUP_CHAT_ID,
        110,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );

    handle_telegram_update(&update, &ctx)
        .await
        .expect("handle both fail");

    // Both ephemeral and DM photo attempts occurred before falling back to deep-link.
    assert_eq!(api.sent_photos.lock().expect("lock").len(), 2);

    let msgs = api.sent_messages.lock().expect("lock");
    assert_eq!(msgs.len(), 1);
    assert!(!msgs[0].text.contains("3.50"));
    assert!(!msgs[0].text.contains(RAW_MOBILE_DIGITS));
    let Some(ReplyMarkup::InlineKeyboard(kb)) = &msgs[0].reply_markup else {
        panic!("expected deep-link inline keyboard");
    };
    assert!(
        kb.inline_keyboard
            .iter()
            .flatten()
            .any(|b| b.url.as_deref() == Some("https://t.me/CenvyBot?start=qr_pln-1"))
    );
    drop(msgs);

    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].callback_query_id, "cq-qr-both-fail");
}

#[tokio::test]
async fn paid_sends_host_dm_copy_when_enabled_and_router_handles_setup_replies() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    repo.set_user_dm_enabled("10", true, NOW_ISO)
        .await
        .expect("enable host dm");
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;

    let host = user(10, "Host", Some("host"));
    let alice = user(20, "Alice", Some("alice"));

    // Paid sends the card to the host's DM, not to the group, and an ephemeral follow-up to the member.
    let paid_upd = callback_update(
        90,
        "cq-paid-dm",
        alice,
        GROUP_CHAT_ID,
        120,
        &CallbackAction::Paid {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&paid_upd, &ctx)
        .await
        .expect("paid with host dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].chat_id.as_deref(), Some("10"));
        assert!(msgs[1].text.contains("Told the host you paid"));
    }

    // Router dispatches /newplan followed by a non-slash setup reply.
    api.clear_records();
    let start_setup = TelegramUpdate {
        update_id: 91,
        my_chat_member: None,
        message: Some(group_msg(GROUP_CHAT_ID, 121, host.clone(), "/newplan")),
        callback_query: None,
    };
    handle_telegram_update(&start_setup, &ctx)
        .await
        .expect("newplan");

    let mut name_msg = group_msg(GROUP_CHAT_ID, 122, host, "Netflix Ultra");
    name_msg.reply_to_message = Some(Box::new(api.last_prompt_msg(GROUP_CHAT_ID)));
    let name_reply = TelegramUpdate {
        update_id: 92,
        my_chat_member: None,
        message: Some(name_msg),
        callback_query: None,
    };
    handle_telegram_update(&name_reply, &ctx)
        .await
        .expect("name reply");

    let msgs = api.sent_messages.lock().expect("lock");
    assert_eq!(msgs.len(), 2);
    assert!(msgs[0].text.contains("<b>1/3</b>"));
    assert!(msgs[1].text.contains("How much is the whole"));
}

struct FailingSqlExecutor;

impl SqlExecutor for FailingSqlExecutor {
    async fn query_all(
        &self,
        _sql: &str,
        _params: &[SqlValue],
    ) -> Result<Vec<SqlRow>, StorageError> {
        Err(StorageError::Database("db unavailable".to_string()))
    }

    async fn query_one(
        &self,
        _sql: &str,
        _params: &[SqlValue],
    ) -> Result<Option<SqlRow>, StorageError> {
        Err(StorageError::Database("db unavailable".to_string()))
    }

    async fn execute(&self, _sql: &str, _params: &[SqlValue]) -> Result<u64, StorageError> {
        Err(StorageError::Database("db unavailable".to_string()))
    }

    async fn batch(&self, _statements: &[SqlStatement]) -> Result<Vec<u64>, StorageError> {
        Err(StorageError::Database("db unavailable".to_string()))
    }
}

#[tokio::test]
async fn callback_query_is_answered_once_even_when_send_message_or_storage_fails() {
    // 1. Failing send_message inside a screen still answers the callback query once.
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    api.fail_send_message.store(true, Ordering::Relaxed);
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;

    let alice = user(20, "Alice", Some("alice"));
    let status_cq = TelegramCallbackQuery {
        id: "cq-send-err".to_string(),
        from: alice.clone(),
        message: Some(group_msg(GROUP_CHAT_ID, 130, alice.clone(), "card")),
        data: Some(
            encode_callback(&CallbackAction::Nav {
                target: "status".to_string(),
            })
            .expect("encode"),
        ),
    };

    let err = handle_callback_query(&status_cq, &ctx)
        .await
        .expect_err("send_message failure should propagate");
    assert!(matches!(err, BotError::Telegram(_)));

    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].callback_query_id, "cq-send-err");
        assert_eq!(answers[0].show_alert, Some(true));
        assert_eq!(
            answers[0].text.as_deref(),
            Some("Something went wrong. Please try again.")
        );
    }

    // 2. Failing SqlExecutor on any callback still answers the callback query once.
    let failing_repo =
        CenvyRepository::new(FailingSqlExecutor, ProxyCipher::from_raw_key(&[0x42u8; 32]));
    let api2 = MockTelegramApi::new();
    let ctx2 = BotContext {
        topic: None,
        repo: &failing_repo,
        api: &api2,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX_SECS,
        now_iso: NOW_ISO,
    };

    let qr_cq = TelegramCallbackQuery {
        id: "cq-db-err".to_string(),
        from: alice.clone(),
        message: Some(group_msg(GROUP_CHAT_ID, 131, alice, "card")),
        data: Some(
            encode_callback(&CallbackAction::Qr {
                plan_id: "pln-1".to_string(),
            })
            .expect("encode"),
        ),
    };

    let db_err = handle_callback_query(&qr_cq, &ctx2)
        .await
        .expect_err("storage failure should propagate");
    assert!(matches!(db_err, BotError::Storage(_)));

    let answers2 = api2.answered_callbacks.lock().expect("lock");
    assert_eq!(answers2.len(), 1);
    assert_eq!(answers2[0].callback_query_id, "cq-db-err");
    assert_eq!(answers2[0].show_alert, Some(true));
    assert_eq!(
        answers2[0].text.as_deref(),
        Some("Something went wrong. Please try again.")
    );
}

#[tokio::test]
async fn a_payment_survives_telegram_being_down_and_the_host_hears_later() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    api.fail_send_message.store(true, Ordering::Relaxed);
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    add_debit(&repo, "led-d1", "pln-1", 20, 350).await;

    let alice = user(20, "Alice", Some("alice"));
    let paid_cq = TelegramCallbackQuery {
        id: "cq-paid-rollback".to_string(),
        from: alice.clone(),
        message: Some(group_msg(GROUP_CHAT_ID, 140, alice.clone(), "card")),
        data: Some(
            encode_callback(&CallbackAction::Paid {
                plan_id: "pln-1".to_string(),
            })
            .expect("encode"),
        ),
    };

    handle_callback_query(&paid_cq, &ctx)
        .await
        .expect("the payment is saved");
    {
        let answers = api.answered_callbacks.lock().expect("lock");
        let text = answers[0].text.as_deref().unwrap_or_default();
        assert!(text.contains("as soon as Telegram lets me"), "{text}");
    }
    assert!(repo.is_message_waiting("claim:clm-1").await.expect("queue"));

    // Another tap once Telegram recovers tells the host about the same payment.
    api.clear_records();
    api.fail_send_message.store(false, Ordering::Relaxed);
    let retry_cq = TelegramCallbackQuery {
        id: "cq-paid-retry".to_string(),
        from: alice.clone(),
        message: Some(group_msg(GROUP_CHAT_ID, 140, alice, "card")),
        data: Some(
            encode_callback(&CallbackAction::Paid {
                plan_id: "pln-1".to_string(),
            })
            .expect("encode"),
        ),
    };
    handle_callback_query(&retry_cq, &ctx)
        .await
        .expect("retry paid should succeed");

    let pending = repo.list_pending_claims("pln-1").await.expect("pending");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].status, ClaimStatus::Pending);
    assert_eq!(api.sent_messages.lock().expect("lock").len(), 2);
    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].callback_query_id, "cq-paid-retry");
    let text = answers[0].text.as_deref().unwrap_or_default();
    assert!(text.contains("still has to confirm"), "{text}");
}

#[tokio::test]
async fn router_answers_callback_query_when_upsert_sender_fails() {
    let failing_repo =
        CenvyRepository::new(FailingSqlExecutor, ProxyCipher::from_raw_key(&[0x42u8; 32]));
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = BotContext {
        topic: None,
        repo: &failing_repo,
        api: &api,
        ids: &ids,
        bot_username: "CenvyBot",
        now_unix_secs: NOW_UNIX_SECS,
        now_iso: NOW_ISO,
    };

    let alice = user(20, "Alice", Some("alice"));
    let update = callback_update(
        150,
        "cq-upsert-fail",
        alice,
        GROUP_CHAT_ID,
        150,
        &CallbackAction::Qr {
            plan_id: "pln-1".to_string(),
        },
    );

    let err = handle_telegram_update(&update, &ctx)
        .await
        .expect_err("upsert_sender storage error should propagate");
    assert!(matches!(err, BotError::Storage(_)));

    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].callback_query_id, "cq-upsert-fail");
    assert_eq!(answers[0].show_alert, Some(true));
    assert_eq!(
        answers[0].text.as_deref(),
        Some("Something went wrong. Please try again.")
    );
}

#[tokio::test]
async fn qr_callback_returns_friendly_alert_when_proxy_redacted() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-red-cb", 10).await;
    add_debit(&repo, "led-red-cb", "pln-red-cb", 20, 350).await;
    repo.update_plan(
        "pln-red-cb",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("archive");
    repo.forget_user("10", NOW_ISO).await.expect("forget host");

    let alice = user(20, "Alice", Some("alice"));
    let update = callback_update(
        160,
        "cq-qr-redacted",
        alice,
        GROUP_CHAT_ID,
        160,
        &CallbackAction::Qr {
            plan_id: "pln-red-cb".to_string(),
        },
    );

    handle_telegram_update(&update, &ctx)
        .await
        .expect("redacted qr callback should return Ok");

    assert!(api.sent_photos.lock().expect("lock").is_empty());
    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].callback_query_id, "cq-qr-redacted");
    assert_eq!(answers[0].show_alert, Some(true));
    assert_eq!(
        answers[0].text.as_deref(),
        Some("This plan's PayNow details have been redacted.")
    );
}

#[tokio::test]
async fn casual_group_message_and_forget_do_not_insert_or_reinsert_user_row() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    // 1. Casual group message from an unseen user MUST NOT create a row in `users`.
    let stranger = user(777, "Stranger", Some("stranger"));
    let chatter = TelegramUpdate {
        update_id: 170,
        my_chat_member: None,
        message: Some(group_msg(
            GROUP_CHAT_ID,
            170,
            stranger,
            "anyone free for lunch?",
        )),
        callback_query: None,
    };
    handle_telegram_update(&chatter, &ctx)
        .await
        .expect("casual message");
    assert!(repo.get_user("777").await.expect("get user").is_none());

    // 2. Unrecognized slash command from an unseen user MUST NOT create a row in `users`.
    let unknown_cmd_user = user(778, "OtherBotUser", None);
    let unknown_cmd = TelegramUpdate {
        update_id: 171,
        my_chat_member: None,
        message: Some(group_msg(
            GROUP_CHAT_ID,
            171,
            unknown_cmd_user,
            "/otherbotcmd",
        )),
        callback_query: None,
    };
    handle_telegram_update(&unknown_cmd, &ctx)
        .await
        .expect("unknown cmd");
    assert!(repo.get_user("778").await.expect("get user").is_none());

    // 3. Forgotten user who runs /forget and then chats in group MUST NOT be re-inserted / overwritten.
    let alice = user(779, "Alice Tan", Some("alicetan"));
    repo.upsert_user(
        "779",
        "Alice Tan",
        Some("alicetan"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed alice");

    let forget_upd = TelegramUpdate {
        update_id: 172,
        my_chat_member: None,
        message: Some(group_msg(GROUP_CHAT_ID, 172, alice.clone(), "/forget")),
        callback_query: None,
    };
    handle_telegram_update(&forget_upd, &ctx)
        .await
        .expect("forget");
    let asked = repo.get_user("779").await.expect("get").expect("row");
    assert_eq!(asked.display_name, "Alice Tan", "/forget asks first");
    let confirm = CallbackAction::Nav {
        target: format!("forget_{}", alice.id),
    };
    let confirm = callback_update(
        1721,
        "cq-forget",
        alice.clone(),
        GROUP_CHAT_ID,
        172,
        &confirm,
    );
    handle_telegram_update(&confirm, &ctx)
        .await
        .expect("confirm forget");
    let forgotten = repo
        .get_user("779")
        .await
        .expect("get")
        .expect("erased row");
    assert_eq!(forgotten.display_name, "Former Member");
    assert!(!forgotten.dm_enabled);

    let after_forget_chat = TelegramUpdate {
        update_id: 173,
        my_chat_member: None,
        message: Some(group_msg(GROUP_CHAT_ID, 173, alice, "just chatting here")),
        callback_query: None,
    };
    handle_telegram_update(&after_forget_chat, &ctx)
        .await
        .expect("post-forget chatter");
    let still_forgotten = repo
        .get_user("779")
        .await
        .expect("get")
        .expect("erased row");
    assert_eq!(still_forgotten.display_name, "Former Member");
    assert!(!still_forgotten.dm_enabled);
}

#[tokio::test]
async fn join_callback_rejects_wrong_chat_id() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-1", 10).await;
    let intruder = user(30, "Intruder", None);

    let wrong_chat_join = callback_update(
        180,
        "cq-join-wrong-chat",
        intruder,
        -1009999999,
        180,
        &CallbackAction::Join {
            plan_id: "pln-1".to_string(),
        },
    );
    handle_telegram_update(&wrong_chat_join, &ctx)
        .await
        .expect("wrong chat join");

    assert!(
        repo.list_plan_members("pln-1")
            .await
            .expect("members")
            .is_empty()
    );
    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].show_alert, Some(true));
    assert_eq!(
        answers[0].text.as_deref(),
        Some("Join from the plan's group chat.")
    );
}

#[tokio::test]
async fn snooze_callback_rejects_non_member_and_archived_plan() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-snz", 10).await;
    let outsider = user(40, "Outsider", None);

    // 1. Non-member tapping Snooze gets "Join this plan first." and is not inserted.
    let non_member_snz = callback_update(
        190,
        "cq-snz-nonmember",
        outsider,
        GROUP_CHAT_ID,
        190,
        &CallbackAction::Snooze {
            plan_id: "pln-snz".to_string(),
        },
    );
    handle_telegram_update(&non_member_snz, &ctx)
        .await
        .expect("non-member snooze");

    assert!(
        repo.list_plan_members("pln-snz")
            .await
            .expect("members")
            .is_empty()
    );
    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].show_alert, Some(true));
        assert_eq!(answers[0].text.as_deref(), Some("Join this plan first."));
    }

    // 2. Active member on an archived plan gets "Plan is archived." and snooze is not set.
    api.clear_records();
    let member = user(41, "Member", None);
    repo.upsert_plan_member("pln-snz", "41", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add member");
    repo.update_plan(
        "pln-snz",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("archive");

    let arch_snz = callback_update(
        191,
        "cq-snz-archived",
        member,
        GROUP_CHAT_ID,
        191,
        &CallbackAction::Snooze {
            plan_id: "pln-snz".to_string(),
        },
    );
    handle_telegram_update(&arch_snz, &ctx)
        .await
        .expect("archived snooze");

    let members = repo.list_plan_members("pln-snz").await.expect("members");
    assert_eq!(members[0].snoozed_until_sgt, None);
    let answers = api.answered_callbacks.lock().expect("lock");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].show_alert, Some(true));
    assert_eq!(answers[0].text.as_deref(), Some("Plan is archived."));
}

#[tokio::test]
async fn direct_dm_403_in_qr_and_paid_auto_disables_dm_enabled() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    api.fail_ephemeral_photo.store(true, Ordering::Relaxed);
    api.fail_dm_photo.store(true, Ordering::Relaxed);
    api.fail_dm_send_message_403.store(true, Ordering::Relaxed);
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-403", 10).await;
    repo.set_user_dm_enabled("10", true, NOW_ISO)
        .await
        .expect("enable host dm");
    repo.upsert_user("20", "Alice", None, Some(true), Some(NOW_ISO), NOW_ISO)
        .await
        .expect("enable alice dm");
    add_debit(&repo, "led-403", "pln-403", 20, 350).await;

    let alice = user(20, "Alice", None);

    // 1. handle_qr: DM photo 403 auto-disables Alice's dm_enabled and falls back to deep link.
    handle_telegram_update(
        &callback_update(
            200,
            "cq-qr-403",
            alice.clone(),
            GROUP_CHAT_ID,
            200,
            &CallbackAction::Qr {
                plan_id: "pln-403".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("qr 403");
    assert!(
        !repo
            .get_user("20")
            .await
            .expect("get alice")
            .expect("exists")
            .dm_enabled
    );

    // 2. handle_paid: host DM copy 403 auto-disables Host's dm_enabled.
    handle_telegram_update(
        &callback_update(
            201,
            "cq-paid-403",
            alice,
            GROUP_CHAT_ID,
            201,
            &CallbackAction::Paid {
                plan_id: "pln-403".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("paid host dm 403");
    assert!(
        !repo
            .get_user("10")
            .await
            .expect("get host")
            .expect("exists")
            .dm_enabled
    );
}

#[tokio::test]
async fn dm_qr_paid_toast_and_dm_settlement_confirm_reject_bulk_notify_members() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    // Seed a DM-hosted plan (chat_id == host_user_id == "10").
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
    repo.upsert_user("21", "Bob", Some("bob"), Some(true), Some(NOW_ISO), NOW_ISO)
        .await
        .expect("bob");
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-dm-settle".to_string(),
        chat_id: "10".to_string(),
        chat_title: None,
        name: "iCloud+".to_string(),
        host_user_id: "10".to_string(),
        proxy,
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
    .expect("create dm plan");
    repo.upsert_plan_member("pln-dm-settle", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add alice");
    repo.upsert_plan_member("pln-dm-settle", "21", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add bob");

    let host = user(10, "Host", Some("host"));
    let alice = user(20, "Alice", Some("alice"));
    let bob = user(21, "Bob", Some("bob"));

    let dm_cb_update =
        |update_id: i64, cq_id: &str, from: TelegramUser, action: &CallbackAction| TelegramUpdate {
            update_id,
            my_chat_member: None,
            message: None,
            callback_query: Some(TelegramCallbackQuery {
                id: cq_id.to_string(),
                from: from.clone(),
                message: Some(TelegramMessage {
                    document: None,
                    message_thread_id: None,
                    is_topic_message: false,
                    contact: None,
                    new_chat_members: Vec::new(),
                    left_chat_member: None,
                    message_id: update_id,
                    ephemeral_message_id: None,
                    from: None,
                    chat: TelegramChat {
                        id: from.id,
                        chat_type: "private".to_string(),
                        title: None,
                        username: from.username.clone(),
                    },
                    text: Some("dm card".to_string()),
                    caption: None,
                    photo: Vec::new(),
                    reply_to_message: None,
                    entities: Vec::new(),
                    users_shared: None,
                    migrate_to_chat_id: None,
                }),
                data: Some(encode_callback(action).expect("encode")),
            }),
        };

    // 1. Tapping Paid at S$0.00 on a DM-first plan says when the bill comes.
    handle_telegram_update(
        &dm_cb_update(
            300,
            "cq-paid-zero",
            alice.clone(),
            &CallbackAction::Paid {
                plan_id: "pln-dm-settle".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("paid zero");
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some(
            "Nothing to pay right now. Paying early? Tap PayNow QR, pay it, then tap I Paid under it."
        )
    );

    // 2. Host taps Preview QR in private DM -> non-ephemeral saveable photo straight to DM.
    api.clear_records();
    handle_telegram_update(
        &dm_cb_update(
            301,
            "cq-dm-host-qr",
            host.clone(),
            &CallbackAction::Qr {
                plan_id: "pln-dm-settle".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("dm host qr");
    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].chat_id.as_deref(), Some("10"));
        assert_eq!(photos[0].ephemeral, None);
        assert!(
            photos[0]
                .caption
                .as_deref()
                .unwrap_or("")
                .contains("For one person's share")
        );
    }

    // 3. Debit Alice and Bob; Alice taps Paid in DM -> confirmation card goes directly to host DM ("10").
    add_debit(&repo, "led-dm-a", "pln-dm-settle", 20, 400).await;
    add_debit(&repo, "led-dm-b", "pln-dm-settle", 21, 400).await;

    api.clear_records();
    handle_telegram_update(
        &dm_cb_update(
            302,
            "cq-alice-paid-dm",
            alice.clone(),
            &CallbackAction::Paid {
                plan_id: "pln-dm-settle".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice paid in dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].chat_id.as_deref(), Some("10"));
        assert!(msgs[0].text.contains("S$4.00"));
        assert_eq!(msgs[1].chat_id.as_deref(), Some("20"));
        assert!(msgs[1].text.contains("Told the host you paid"));
    }
    let alice_claim_id = repo
        .list_pending_claims("pln-dm-settle")
        .await
        .expect("claims")[0]
        .id
        .clone();

    // 4. Host rejects Alice's claim in DM -> Alice gets rejection DM.
    api.clear_records();
    handle_telegram_update(
        &dm_cb_update(
            303,
            "cq-host-reject-dm",
            host.clone(),
            &CallbackAction::RejectClaim {
                claim_id: alice_claim_id,
            },
        ),
        &ctx,
    )
    .await
    .expect("host reject in dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].chat_id.as_deref(), Some("20"));
        assert!(msgs[0].text.contains("hasn't received"));
        assert!(msgs[0].text.contains("S$4.00"));
    }

    // 5. Alice retries Paid and Bob taps Paid; host uses BulkConfirm in DM -> both get confirmation DMs!
    api.clear_records();
    handle_telegram_update(
        &dm_cb_update(
            304,
            "cq-alice-paid-2",
            alice,
            &CallbackAction::Paid {
                plan_id: "pln-dm-settle".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice retry paid");
    handle_telegram_update(
        &dm_cb_update(
            305,
            "cq-bob-paid",
            bob,
            &CallbackAction::Paid {
                plan_id: "pln-dm-settle".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("bob paid");

    api.clear_records();
    handle_telegram_update(
        &dm_cb_update(
            306,
            "cq-host-bulk-dm",
            host.clone(),
            &CallbackAction::BulkConfirm {
                plan_id: "pln-dm-settle".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host bulk confirm step 1 in dm");
    api.clear_records();
    handle_telegram_update(
        &dm_cb_update(
            307,
            "cq-host-bulk2-dm",
            host,
            &confirm_all(&repo, "pln-dm-settle").await,
        ),
        &ctx,
    )
    .await
    .expect("host bulk confirm step 2 in dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2);
        let recipients: Vec<Option<&str>> = msgs.iter().map(|m| m.chat_id.as_deref()).collect();
        assert!(recipients.contains(&Some("20")));
        assert!(recipients.contains(&Some("21")));
        for msg in msgs.iter() {
            assert!(msg.text.contains("✅ Confirmed: <b>S$4.00</b>"));
        }
    }
}

#[tokio::test]
async fn qr_callback_blocks_idor_outsider_removed_zero_balance_and_archived_zero_balance() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-idor", 10).await;
    repo.upsert_plan_member("pln-idor", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("active member");
    repo.upsert_plan_member("pln-idor", "21", MemberStatus::Removed, NOW_ISO)
        .await
        .expect("removed member");
    // Give removed member (21) a debit + full payment so they exist in `balances` with net 0!
    add_debit(&repo, "led-r1", "pln-idor", 21, 500).await;
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-r2".to_string(),
        plan_id: "pln-idor".to_string(),
        cycle_id: None,
        member_user_id: "21".to_string(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 500,
        note: None,
        actor_user_id: "10".to_string(),
        created_at: NOW_ISO.to_string(),
    })
    .await
    .expect("settle removed member");

    let outsider = user(999, "Outsider", Some("outsider"));
    let removed = user(21, "RemovedBob", Some("rembob"));
    let alice = user(20, "Alice", Some("alice"));

    let dm_qr_update = |update_id: i64, cq_id: &str, from: TelegramUser| TelegramUpdate {
        update_id,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: cq_id.to_string(),
            from: from.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: update_id,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: from.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: from.username.clone(),
                },
                text: Some("dm".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(
                encode_callback(&CallbackAction::Qr {
                    plan_id: "pln-idor".to_string(),
                })
                .expect("encode"),
            ),
        }),
    };

    // 1. Outsider tapping Qr in DM is rejected with "Plan not found." and zero photos sent.
    handle_telegram_update(&dm_qr_update(401, "cq-idor-out", outsider), &ctx)
        .await
        .expect("outsider qr");
    assert!(api.sent_photos.lock().expect("lock").is_empty());
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Plan not found.")
    );

    // 2. Removed member with 0 balance tapping Qr (even inside the group!) is rejected.
    api.clear_records();
    let removed_group_qr = callback_update(
        402,
        "cq-idor-rem",
        removed,
        GROUP_CHAT_ID,
        55,
        &CallbackAction::Qr {
            plan_id: "pln-idor".to_string(),
        },
    );
    handle_telegram_update(&removed_group_qr, &ctx)
        .await
        .expect("removed qr");
    assert!(api.sent_photos.lock().expect("lock").is_empty());
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Plan not found.")
    );

    // 3. Archive the plan: Alice with bal == 0 gets "This plan is archived." (no QR generated).
    repo.update_plan(
        "pln-idor",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("archive plan");

    api.clear_records();
    handle_telegram_update(&dm_qr_update(403, "cq-arch-zero", alice.clone()), &ctx)
        .await
        .expect("archived zero bal");
    assert!(api.sent_photos.lock().expect("lock").is_empty());
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("This plan is archived.")
    );

    // 4. Archived plan with bal > 0 (arrears) STILL allows generating a locked-amount QR!
    add_debit(&repo, "led-arr", "pln-idor", 20, 750).await;
    api.clear_records();
    handle_telegram_update(&dm_qr_update(404, "cq-arch-arrears", alice), &ctx)
        .await
        .expect("archived arrears bal");
    assert_eq!(api.sent_photos.lock().expect("lock").len(), 1);
    let cap = api.sent_photos.lock().expect("lock")[0]
        .caption
        .clone()
        .unwrap_or_default();
    assert!(cap.contains("S$7.50"), "expected arrears QR caption: {cap}");
}

#[tokio::test]
async fn paid_from_dm_on_group_plan_falls_back_to_group_when_host_dm_disabled_or_403() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    // Seed group plan with host dm_enabled == false.
    seed_plan(&repo, "pln-grp-fb", 10).await;
    repo.upsert_plan_member("pln-grp-fb", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice");
    repo.upsert_plan_member("pln-grp-fb", "21", MemberStatus::Active, NOW_ISO)
        .await
        .expect("bob");
    add_debit(&repo, "led-fb1", "pln-grp-fb", 20, 700).await;
    add_debit(&repo, "led-fb2", "pln-grp-fb", 21, 700).await;

    let alice = user(20, "Alice", Some("alice"));
    let bob = user(21, "Bob", Some("bob"));
    let dm_paid = |update_id: i64, cq_id: &str, from: TelegramUser| TelegramUpdate {
        update_id,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: cq_id.to_string(),
            from: from.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: update_id,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: from.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: from.username.clone(),
                },
                text: Some("dm qr".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(
                encode_callback(&CallbackAction::Paid {
                    plan_id: "pln-grp-fb".to_string(),
                })
                .expect("encode"),
            ),
        }),
    };

    // Case 1: Host dm_enabled == false -> skips host DM and sends directly to GROUP_CHAT_ID + private follow-up to Alice!
    handle_telegram_update(&dm_paid(501, "cq-fb-nodm", alice), &ctx)
        .await
        .expect("paid fallback no dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            msgs[0].chat_id.as_deref(),
            Some(GROUP_CHAT_ID.to_string().as_str())
        );
        assert!(msgs[0].text.contains("Alice"));
        assert_eq!(msgs[1].chat_id.as_deref(), Some("20"));
        assert!(msgs[1].text.contains("Told the host you paid"));
    }
    let pending1 = repo
        .list_pending_claims("pln-grp-fb")
        .await
        .expect("pending");
    assert_eq!(pending1.len(), 1);
    assert_eq!(pending1[0].member_user_id, "20");

    // Case 2: Host dm_enabled == true, but host DM returns 403 -> disables host dm_enabled AND
    // falls back to GROUP_CHAT_ID without cancelling Bob's claim!
    repo.set_user_dm_enabled("10", true, NOW_ISO)
        .await
        .expect("enable host dm");
    api.clear_records();
    api.fail_dm_send_message_403.store(true, Ordering::Relaxed);

    handle_telegram_update(&dm_paid(502, "cq-fb-403", bob), &ctx)
        .await
        .expect("paid fallback 403");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(
            msgs.len(),
            3,
            "expected failed host DM attempt + group fallback + best-effort Bob DM follow-up"
        );
        assert_eq!(msgs[0].chat_id.as_deref(), Some("10"));
        assert_eq!(
            msgs[1].chat_id.as_deref(),
            Some(GROUP_CHAT_ID.to_string().as_str())
        );
        assert!(msgs[1].text.contains("Bob"));
        assert_eq!(msgs[2].chat_id.as_deref(), Some("21"));
    }
    assert!(
        !repo
            .get_user("10")
            .await
            .expect("host")
            .expect("exists")
            .dm_enabled,
        "403 on host DM must auto-disable host.dm_enabled"
    );
    let pending2 = repo
        .list_pending_claims("pln-grp-fb")
        .await
        .expect("pending");
    assert_eq!(
        pending2.len(),
        2,
        "Bob's claim must remain Pending after group fallback"
    );
}

#[tokio::test]
async fn host_reviewing_group_claim_from_dm_posts_confirmation_to_group_chat_too() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-grp-rev", 10).await;
    repo.upsert_user("20", "Alice", Some("alice"), Some(false), None, NOW_ISO)
        .await
        .expect("alice no dm");
    repo.upsert_user("21", "Bob", Some("bob"), Some(true), Some(NOW_ISO), NOW_ISO)
        .await
        .expect("bob dm");
    add_debit(&repo, "led-rev1", "pln-grp-rev", 20, 600).await;
    add_debit(&repo, "led-rev2", "pln-grp-rev", 21, 600).await;

    let host = user(10, "Host", Some("host"));
    for (cid, uid) in [("clm-rev-1", "20"), ("clm-rev-2", "21")] {
        repo.create_pending_claim(&PaymentClaim {
            id: cid.to_string(),
            plan_id: "pln-grp-rev".to_string(),
            member_user_id: uid.to_string(),
            amount_cents: 600,
            proof_file_id: None,
            status: ClaimStatus::Pending,
            reviewed_by: None,
            created_at: NOW_ISO.to_string(),
            reviewed_at: None,
        })
        .await
        .expect("seed claim");
    }

    let host_dm_cb = |update_id: i64, cq_id: &str, action: &CallbackAction| TelegramUpdate {
        update_id,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: cq_id.to_string(),
            from: host.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: update_id,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: host.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: host.username.clone(),
                },
                text: Some("claim card".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(encode_callback(action).expect("encode")),
        }),
    };

    // 1. Single confirm (2-step) in DM posts confirmation to GROUP_CHAT_ID as well (so Alice without DM sees it).
    handle_telegram_update(
        &host_dm_cb(
            601,
            "cq-rev-single-1",
            &CallbackAction::ConfirmClaim {
                claim_id: "clm-rev-1".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("single confirm step 1 in dm");
    api.clear_records();
    handle_telegram_update(
        &host_dm_cb(
            6011,
            "cq-rev-single-2",
            &CallbackAction::ConfirmClaimStep2 {
                claim_id: "clm-rev-1".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("single confirm step 2 in dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert!(
            msgs.iter().any(|m| {
                m.chat_id.as_deref() == Some(GROUP_CHAT_ID.to_string().as_str())
                    && m.text.contains("✓ Confirmed")
                    && m.text.contains("S$6.00")
            }),
            "expected group confirmation message: {msgs:?}"
        );
    }

    // 2. Bulk confirm (2-step) in DM posts summary to GROUP_CHAT_ID AND notifies Bob in DM.
    api.clear_records();
    handle_telegram_update(
        &host_dm_cb(
            602,
            "cq-rev-bulk-1",
            &CallbackAction::BulkConfirm {
                plan_id: "pln-grp-rev".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("bulk confirm step 1 in dm");
    api.clear_records();
    handle_telegram_update(
        &host_dm_cb(
            6022,
            "cq-rev-bulk-2",
            &confirm_all(&repo, "pln-grp-rev").await,
        ),
        &ctx,
    )
    .await
    .expect("bulk confirm step 2 in dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert!(
            !msgs.iter().any(|m| {
                m.chat_id.as_deref() == Some(GROUP_CHAT_ID.to_string().as_str())
                    && m.text.contains("Confirmed")
            }),
            "Bob has DMs, so the group is left alone: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| {
                m.chat_id.as_deref() == Some("21") && m.text.contains("✅ Confirmed: <b>S$6.00</b>")
            }),
            "expected Bob DM notification: {msgs:?}"
        );
    }
}

#[tokio::test]
async fn join_callback_rejects_host_without_inserting_membership() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-host-join", 10).await;
    let host = user(10, "Host", Some("host"));

    let join_upd = callback_update(
        701,
        "cq-host-join",
        host,
        GROUP_CHAT_ID,
        77,
        &CallbackAction::Join {
            plan_id: "pln-host-join".to_string(),
        },
    );
    handle_telegram_update(&join_upd, &ctx)
        .await
        .expect("host join guard");

    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].text.as_deref(), Some("You host this plan."));
        assert_eq!(answers[0].show_alert, Some(false));
    }
    assert!(
        repo.list_plan_members("pln-host-join")
            .await
            .expect("members")
            .is_empty(),
        "host tapping Join Plan must not insert into plan_members"
    );
}

#[tokio::test]
async fn qr_callback_locks_prebill_share_and_offers_locked_2x_3x_topup_buttons() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    // 1. Plan with total_cents = 1500 and split_seats = Some(3) (0 members -> S$5.00/person).
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("valid proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-seats".to_string(),
        chat_id: GROUP_CHAT_ID.to_string(),
        chat_title: Some("Flatmates".to_string()),
        name: "Spotify Family".to_string(),
        host_user_id: "10".to_string(),
        proxy: proxy.clone(),
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: Some(3),
        reminder_days: vec![3, 7, 10],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan with split_seats");
    repo.upsert_user("20", "Alice", None, None, None, NOW_ISO)
        .await
        .expect("alice");
    repo.upsert_plan_member("pln-seats", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice in the plan");

    let alice = user(20, "Alice", Some("alice"));
    let host = user(10, "Host", Some("host"));
    let outsider = user(99, "Eve", Some("eve"));

    // Alice taps Qr at balance == 0 -> receives LOCKED S$5.00 PNG + [2× (S$10.00)] [3× (S$15.00)] buttons (no I Paid).
    handle_telegram_update(
        &callback_update(
            801,
            "cq-seats-qr",
            alice.clone(),
            GROUP_CHAT_ID,
            80,
            &CallbackAction::Qr {
                plan_id: "pln-seats".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice seats qr");

    let expected_5_qr = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &proxy,
            amount_cents: Some(500),
            editable: false,
            expiry_sgt: Some("20260415"),
            merchant_name: Some("Spotify Family"),
            reference: Some("SpotifyFamily-Apr26-Alice"),
        },
        PngOptions::default(),
    )
    .expect("expected 5.00 qr");
    assert!(expected_5_qr.payload.contains("03010"));
    assert!(expected_5_qr.payload.contains("54045.00"));

    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 1);
        assert_eq!(
            photos[0].photo_png, expected_5_qr.png,
            "pre-bill QR PNG must match locked S$5.00 PayNow payload"
        );
        let cap = photos[0].caption.as_deref().expect("caption");
        assert!(cap.contains("Share: <b>S$5.00</b>"), "cap: {cap}");
        assert!(
            cap.contains("Ref: <code>SpotifyFamily-Apr26-Alice</code>"),
            "cap: {cap}"
        );
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &photos[0].reply_markup else {
            panic!("expected 2x/3x top-up keyboard");
        };
        let btns: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
        let paid_early = btns
            .iter()
            .find(|b| b.text == "✅ I Paid S$5.00")
            .expect("a way to say it was paid early");
        assert_eq!(
            paid_early.callback_data.as_deref(),
            Some("pe:pln-seats:500")
        );
        let btn_2x = btns
            .iter()
            .find(|b| b.text == "2× (S$10.00)")
            .expect("2x button");
        assert_eq!(
            btn_2x.callback_data.as_deref().and_then(decode_callback),
            Some(CallbackAction::QrMultiple {
                plan_id: "pln-seats".to_string(),
                mult: 2,
            })
        );
        let btn_3x = btns
            .iter()
            .find(|b| b.text == "3× (S$15.00)")
            .expect("3x button");
        assert_eq!(
            btn_3x.callback_data.as_deref().and_then(decode_callback),
            Some(CallbackAction::QrMultiple {
                plan_id: "pln-seats".to_string(),
                mult: 3,
            })
        );
    }

    // Host taps Qr -> locked S$5.00 QR without personal name in reference, no buttons.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            802,
            "cq-seats-host",
            host,
            GROUP_CHAT_ID,
            81,
            &CallbackAction::Qr {
                plan_id: "pln-seats".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host seats qr");
    let expected_host_qr = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &proxy,
            amount_cents: Some(500),
            editable: false,
            expiry_sgt: Some("20260415"),
            merchant_name: Some("Spotify Family"),
            reference: Some("SpotifyFamily-Apr26"),
        },
        PngOptions::default(),
    )
    .expect("expected host qr");
    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].photo_png, expected_host_qr.png);
        assert_eq!(photos[0].reply_markup, None);
        let cap = photos[0].caption.as_deref().expect("caption");
        assert!(cap.contains("— <b>S$5.00</b> each"));
        assert!(cap.contains("Ref: <code>SpotifyFamily-Apr26</code>"));
    }

    // Alice taps QrMultiple { mult: 2 } -> sends locked S$10.00 QR with I Paid for that amount.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            803,
            "cq-seats-2x",
            alice.clone(),
            GROUP_CHAT_ID,
            82,
            &CallbackAction::QrMultiple {
                plan_id: "pln-seats".to_string(),
                mult: 2,
            },
        ),
        &ctx,
    )
    .await
    .expect("alice 2x qr");
    let expected_10_qr = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &proxy,
            amount_cents: Some(1000),
            editable: false,
            expiry_sgt: Some("20260415"),
            merchant_name: Some("Spotify Family"),
            reference: Some("SpotifyFamily-Apr26-Alice"),
        },
        PngOptions::default(),
    )
    .expect("expected 10.00 qr");
    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].photo_png, expected_10_qr.png);
        let paid = CallbackAction::PaidEarly {
            plan_id: "pln-seats".to_string(),
            cents: 1_000,
        };
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &photos[0].reply_markup else {
            panic!("expected I Paid");
        };
        let data = kb.inline_keyboard[0][0].callback_data.as_deref();
        assert_eq!(data.and_then(decode_callback), Some(paid));
        let cap = photos[0].caption.as_deref().expect("caption");
        assert!(cap.contains("2× Share: <b>S$10.00</b>"), "cap: {cap}");
        assert!(cap.contains("Pays 2 bills early."), "cap: {cap}");
    }

    // Unauthorized outsider tapping QrMultiple from DM -> rejected with "Plan not found."
    api.clear_records();
    let outsider_dm_qrm = TelegramUpdate {
        update_id: 804,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: "cq-outsider-qrm".to_string(),
            from: outsider.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: 804,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: outsider.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: outsider.username.clone(),
                },
                text: Some("dm".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(
                encode_callback(&CallbackAction::QrMultiple {
                    plan_id: "pln-seats".to_string(),
                    mult: 2,
                })
                .expect("encode qrm"),
            ),
        }),
    };
    handle_telegram_update(&outsider_dm_qrm, &ctx)
        .await
        .expect("outsider qrm");
    assert!(api.sent_photos.lock().expect("lock").is_empty());
    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].text.as_deref(), Some("Plan not found."));
        assert_eq!(answers[0].show_alert, Some(true));
    }

    // Archiving the plan causes QrMultiple to reject with "This plan is archived."
    api.clear_records();
    repo.update_plan(
        "pln-seats",
        &PlanPatch {
            status: Some(PlanStatus::Archived),
            ..PlanPatch::default()
        },
        NOW_ISO,
    )
    .await
    .expect("archive plan");
    handle_telegram_update(
        &callback_update(
            805,
            "cq-archived-qrm",
            alice.clone(),
            GROUP_CHAT_ID,
            83,
            &CallbackAction::QrMultiple {
                plan_id: "pln-seats".to_string(),
                mult: 2,
            },
        ),
        &ctx,
    )
    .await
    .expect("archived qrm");
    assert!(api.sent_photos.lock().expect("lock").is_empty());
    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].text.as_deref(), Some("This plan is archived."));
        assert_eq!(answers[0].show_alert, Some(true));
    }

    // 2. Plan with split_seats = None and 0 billable members falls back to editable: true.
    api.clear_records();
    seed_plan(&repo, "pln-noseats", 10).await;
    repo.upsert_plan_member("pln-noseats", "20", MemberStatus::Paused, NOW_ISO)
        .await
        .expect("alice in the plan");
    handle_telegram_update(
        &callback_update(
            806,
            "cq-noseats-qr",
            alice,
            GROUP_CHAT_ID,
            84,
            &CallbackAction::Qr {
                plan_id: "pln-noseats".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("noseats qr");
    let expected_editable_qr = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &proxy,
            amount_cents: None,
            editable: true,
            expiry_sgt: None,
            merchant_name: Some("Spotify Family"),
            reference: Some("SpotifyFamily-Apr26-Alice"),
        },
        PngOptions::default(),
    )
    .expect("expected editable qr");
    {
        let photos = api.sent_photos.lock().expect("lock");
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].photo_png, expected_editable_qr.png);
        assert_eq!(photos[0].reply_markup, None);
        let cap = photos[0].caption.as_deref().expect("caption");
        assert!(cap.contains("(editable amount)"), "cap: {cap}");
        assert!(cap.contains("set the seats"), "cap: {cap}");
    }
}

#[tokio::test]
async fn history_callback_shows_recent_activity_and_enforces_dm_first_privacy_and_auth() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    let host = user(510, "Host", Some("host510"));
    let alice = user(520, "Alice", Some("alice520"));
    let bob = user(521, "Bob Secret", Some("bob521"));
    let outsider = user(599, "Outsider", Some("out599"));

    for (id, name) in [
        ("510", "Host"),
        ("520", "Alice"),
        ("521", "Bob Secret"),
        ("599", "Outsider"),
    ] {
        repo.upsert_user(id, name, None, Some(true), Some(NOW_ISO), NOW_ISO)
            .await
            .expect("seed user");
    }

    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-hist-dm".to_string(),
        chat_id: "510".to_string(), // DM-first plan
        chat_title: None,
        name: "Private Split".to_string(),
        host_user_id: "510".to_string(),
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
    repo.upsert_plan_member("pln-hist-dm", "520", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice");
    repo.upsert_plan_member("pln-hist-dm", "521", MemberStatus::Active, NOW_ISO)
        .await
        .expect("bob");

    repo.append_ledger_entry(&LedgerEntry {
        id: "led-h1".to_string(),
        plan_id: "pln-hist-dm".to_string(),
        cycle_id: None,
        member_user_id: "520".to_string(),
        kind: LedgerEntryKind::Debit,
        amount_cents: 1000,
        note: Some("2026-04".to_string()),
        actor_user_id: "510".to_string(),
        created_at: "2026-04-01T01:00:00Z".to_string(),
    })
    .await
    .expect("debit alice");
    // Seed 12 newer entries for Bob so Alice's entry is pushed past global LIMIT 10;
    // DM-first non-host history must STILL show Alice's entry without clipping!
    for i in 1..=12 {
        repo.append_ledger_entry(&LedgerEntry {
            id: format!("led-h-bob-{i:02}"),
            plan_id: "pln-hist-dm".to_string(),
            cycle_id: None,
            member_user_id: "521".to_string(),
            kind: LedgerEntryKind::PaymentConfirmed,
            amount_cents: 1000,
            note: Some(format!("paid {i}")),
            actor_user_id: "510".to_string(),
            created_at: format!("2026-04-{:02}T01:00:00Z", i + 1),
        })
        .await
        .expect("paid bob");
    }

    let dm_cb = |upd_id: i64, cq_id: &str, from: TelegramUser| TelegramUpdate {
        update_id: upd_id,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: cq_id.to_string(),
            from: from.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: 10,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: from.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: from.username.clone(),
                },
                text: Some("card".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(
                encode_callback(&CallbackAction::History {
                    plan_id: "pln-hist-dm".to_string(),
                })
                .expect("encode"),
            ),
        }),
    };

    // 1. Outsider is blocked without leaking plan info.
    handle_telegram_update(&dm_cb(901, "cq-h-out", outsider), &ctx)
        .await
        .expect("outsider history");
    assert!(api.sent_messages.lock().expect("lock").is_empty());
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Plan not found.")
    );

    // 2. Non-host member (Alice) sees ONLY her own entry, NEVER Bob Secret!
    api.clear_records();
    handle_telegram_update(&dm_cb(902, "cq-h-alice", alice), &ctx)
        .await
        .expect("alice history");
    {
        assert!(api.sent_messages.lock().expect("lock").is_empty());
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(
            edits[0].text.contains("Recent Activity"),
            "{}",
            edits[0].text
        );
        assert!(edits[0].text.contains("1 Apr 09:00"), "{}", edits[0].text);
        assert!(edits[0].text.contains("Alice"), "{}", edits[0].text);
        assert!(edits[0].text.contains("S$10.00"), "{}", edits[0].text);
        assert!(
            !edits[0].text.contains("Bob Secret"),
            "DM-first history leaked another member: {}",
            edits[0].text
        );
    }

    // 3. Host sees BOTH Alice and Bob Secret among the 10 most recent entries!
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-h-alice-latest".to_string(),
        plan_id: "pln-hist-dm".to_string(),
        cycle_id: None,
        member_user_id: "520".to_string(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 1000,
        note: Some("paid".to_string()),
        actor_user_id: "510".to_string(),
        created_at: "2026-04-14T01:00:00Z".to_string(),
    })
    .await
    .expect("latest alice");
    api.clear_records();
    handle_telegram_update(&dm_cb(903, "cq-h-host", host), &ctx)
        .await
        .expect("host history");
    {
        assert!(api.sent_messages.lock().expect("lock").is_empty());
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.contains("Alice"), "{}", edits[0].text);
        assert!(edits[0].text.contains("Bob Secret"), "{}", edits[0].text);
        assert!(edits[0].text.contains("14 Apr 09:00"), "{}", edits[0].text);
        assert!(edits[0].text.contains("13 Apr 09:00"), "{}", edits[0].text);
    }
    let _ = bob;
}

#[tokio::test]
async fn remind_now_callback_host_only_respects_snooze_pending_and_dm_first_safety() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    let host = user(610, "Host", Some("host610"));
    let alice = user(620, "Alice", Some("alice620"));
    let bob = user(621, "Bob", Some("bob621"));
    let cara = user(622, "Cara", Some("cara622"));

    for (id, name, dm) in [
        ("610", "Host", true),
        ("620", "Alice", true),
        ("621", "Bob", true),
        ("622", "Cara", true),
    ] {
        repo.upsert_user(id, name, None, Some(dm), Some(NOW_ISO), NOW_ISO)
            .await
            .expect("seed user");
    }

    // Group plan with 3 unpaid members: Alice (eligible), Bob (pending claim), Cara (snoozed).
    seed_plan(&repo, "pln-rmd-grp", 610).await;
    for uid in ["620", "621", "622"] {
        repo.upsert_plan_member("pln-rmd-grp", uid, MemberStatus::Active, NOW_ISO)
            .await
            .expect("add member");
    }
    add_debit(&repo, "led-rmd-a", "pln-rmd-grp", 620, 700).await;
    add_debit(&repo, "led-rmd-b", "pln-rmd-grp", 621, 700).await;
    add_debit(&repo, "led-rmd-c", "pln-rmd-grp", 622, 700).await;

    repo.create_pending_claim(&PaymentClaim {
        id: "clm-rmd-b".to_string(),
        plan_id: "pln-rmd-grp".to_string(),
        member_user_id: "621".to_string(),
        amount_cents: 700,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: NOW_ISO.to_string(),
        reviewed_at: None,
    })
    .await
    .expect("pending bob");
    repo.set_member_snooze(
        "pln-rmd-grp",
        "622",
        CivilDate::new(2026, 4, 3).expect("date"),
        NOW_ISO,
    )
    .await
    .expect("snooze cara");

    // 1. Non-host is rejected.
    handle_telegram_update(
        &callback_update(
            950,
            "cq-rmd-nonhost",
            alice.clone(),
            GROUP_CHAT_ID,
            90,
            &CallbackAction::RemindNow {
                plan_id: "pln-rmd-grp".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("non-host remind");
    assert!(api.sent_messages.lock().expect("lock").is_empty());
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0].show_alert,
        Some(true)
    );

    // 2. Host reminds -> sends group reminder + Alice DM ONLY (never Bob or Cara!).
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            951,
            "cq-rmd-host",
            host.clone(),
            GROUP_CHAT_ID,
            90,
            &CallbackAction::RemindNow {
                plan_id: "pln-rmd-grp".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host remind");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].chat_id.as_deref(), Some("-1001234567890"));
        assert!(msgs[0].text.contains("Alice"), "{}", msgs[0].text);
        assert!(!msgs[0].text.contains("Bob"), "{}", msgs[0].text);
        assert!(!msgs[0].text.contains("Cara"), "{}", msgs[0].text);
        assert_eq!(msgs[1].chat_id.as_deref(), Some("620"));
        assert!(msgs[1].text.contains("Alice"));
    }

    // 3. DM-first plan -> sends ONLY to opt-in unpaid members' DMs, NEVER to host's DM!
    api.clear_records();
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-rmd-dm".to_string(),
        chat_id: "610".to_string(),
        chat_title: None,
        name: "DM Plan".to_string(),
        host_user_id: "610".to_string(),
        proxy,
        total_cents: 1000,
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
    repo.upsert_plan_member("pln-rmd-dm", "620", MemberStatus::Active, NOW_ISO)
        .await
        .expect("alice");
    add_debit(&repo, "led-rmd-dm", "pln-rmd-dm", 620, 1000).await;

    let dm_remind_upd = TelegramUpdate {
        update_id: 952,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: "cq-rmd-dm".to_string(),
            from: host.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: 91,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: host.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: host.username.clone(),
                },
                text: Some("status".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(
                encode_callback(&CallbackAction::RemindNow {
                    plan_id: "pln-rmd-dm".to_string(),
                })
                .expect("encode"),
            ),
        }),
    };
    handle_telegram_update(&dm_remind_upd, &ctx)
        .await
        .expect("dm remind");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].chat_id.as_deref(),
            Some("620"),
            "DM-first RemindNow must ONLY ping unpaid member DM, never host DM"
        );
    }

    // 4. Snoozing Alice too leaves 0 eligible -> answers "Nobody needs a reminder: everyone has paid, says they paid, or snoozed."
    api.clear_records();
    repo.set_member_snooze(
        "pln-rmd-dm",
        "620",
        CivilDate::new(2026, 4, 3).expect("date"),
        NOW_ISO,
    )
    .await
    .expect("snooze alice");
    handle_telegram_update(&dm_remind_upd, &ctx)
        .await
        .expect("remind none");
    assert!(api.sent_messages.lock().expect("lock").is_empty());
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Nobody needs a reminder: everyone has paid, says they paid, or snoozed.")
    );
    let _ = (bob, cara);
}

#[tokio::test]
async fn optional_proof_screenshot_attaches_file_id_warns_host_and_blocks_outsider() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-proof", 10).await;
    repo.set_user_dm_enabled("10", true, NOW_ISO)
        .await
        .expect("enable host dm");
    repo.upsert_user(
        "20",
        "Alice",
        Some("alice"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed alice");
    add_debit(&repo, "led-prf-1", "pln-proof", 20, 500).await;

    let alice = user(20, "Alice", Some("alice"));
    let outsider = user(99, "Eve", Some("eve"));

    // 1. Alice taps Paid -> creates pending claim + receives optional proof / cancel follow-up.
    handle_telegram_update(
        &callback_update(
            1001,
            "cq-prf-paid",
            alice.clone(),
            GROUP_CHAT_ID,
            10,
            &CallbackAction::Paid {
                plan_id: "pln-proof".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("paid");
    let claim_id = repo
        .list_pending_claims("pln-proof")
        .await
        .expect("pending")[0]
        .id
        .clone();
    {
        let msgs = api.sent_messages.lock().expect("lock");
        let followup = msgs
            .iter()
            .find(|m| m.text.contains("Told the host you paid"))
            .expect("private optional-proof follow-up");
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &followup.reply_markup else {
            panic!("expected inline keyboard on follow-up");
        };
        let actions: Vec<CallbackAction> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        // In a group, everyone would see the screenshot.
        assert!(!actions.contains(&CallbackAction::AttachProof {
            claim_id: claim_id.clone(),
        }));
        assert!(actions.contains(&CallbackAction::CancelClaim {
            claim_id: claim_id.clone(),
        }));
    }

    // 2. Outsider tapping AttachProof is blocked with alert and zero outbound prompts.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1002,
            "cq-prf-outsider",
            outsider,
            GROUP_CHAT_ID,
            11,
            &CallbackAction::AttachProof {
                claim_id: claim_id.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("outsider attach proof");
    assert!(api.sent_messages.lock().expect("lock").is_empty());
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0].show_alert,
        Some(true)
    );
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Payment claim not found.")
    );

    // 3. Alice taps AttachProof -> receives non-ephemeral ForceReply prompt.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1003,
            "cq-prf-alice",
            alice.clone(),
            GROUP_CHAT_ID,
            11,
            &CallbackAction::AttachProof {
                claim_id: claim_id.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice attach proof");
    let prompt_msg = api.last_prompt_msg(GROUP_CHAT_ID);
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].ephemeral, None,
            "ForceReply prompt must be non-ephemeral"
        );
        assert_eq!(
            msgs[0].reply_markup,
            Some(ReplyMarkup::ForceReply(ForceReply {
                force_reply: true,
                selective: true,
            }))
        );
        assert!(msgs[0].text.contains("PayNow screenshot"));
    }

    // 4. Casual non-reply photo in group from Alice is ignored (Privacy Mode ON).
    api.clear_records();
    let mut casual_photo = group_msg(GROUP_CHAT_ID, 50, alice.clone(), "");
    casual_photo.text = None;
    casual_photo.photo = vec![TelegramPhotoSize {
        file_id: "file-casual".to_string(),
        file_unique_id: "u-casual".to_string(),
        width: 100,
        height: 100,
        file_size: Some(1000),
    }];
    handle_telegram_update(
        &TelegramUpdate {
            update_id: 1004,
            my_chat_member: None,
            message: Some(casual_photo),
            callback_query: None,
        },
        &ctx,
    )
    .await
    .expect("casual photo ignored");
    assert!(api.sent_photo_file_ids.lock().expect("lock").is_empty());
    assert_eq!(
        repo.get_claim(&claim_id)
            .await
            .expect("claim")
            .expect("exists")
            .proof_file_id,
        None
    );

    // 5. Alice replies to prompt with 2 photo sizes -> attaches highest-res file_id, warns host, never credits ledger.
    let mut reply_photo = group_msg(GROUP_CHAT_ID, 51, alice.clone(), "");
    reply_photo.text = None;
    reply_photo.reply_to_message = Some(Box::new(prompt_msg));
    reply_photo.photo = vec![
        TelegramPhotoSize {
            file_id: "file-thumb".to_string(),
            file_unique_id: "u-thumb".to_string(),
            width: 90,
            height: 90,
            file_size: Some(500),
        },
        TelegramPhotoSize {
            file_id: "file-fullres".to_string(),
            file_unique_id: "u-fullres".to_string(),
            width: 1080,
            height: 1920,
            file_size: Some(85000),
        },
    ];
    handle_telegram_update(
        &TelegramUpdate {
            update_id: 1005,
            my_chat_member: None,
            message: Some(reply_photo),
            callback_query: None,
        },
        &ctx,
    )
    .await
    .expect("proof photo upload");

    let updated_claim = repo
        .get_claim(&claim_id)
        .await
        .expect("claim")
        .expect("exists");
    assert_eq!(updated_claim.proof_file_id.as_deref(), Some("file-fullres"));
    assert_eq!(updated_claim.status, ClaimStatus::Pending);
    // Ledger MUST NOT be credited by proof upload!
    assert_eq!(
        repo.list_ledger_entries("pln-proof")
            .await
            .expect("entries")
            .len(),
        1
    );
    {
        let proofs = api.sent_photo_file_ids.lock().expect("lock");
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].chat_id, "10");
        assert_eq!(proofs[0].photo_file_id, "file-fullres");
        let cap = proofs[0].caption.as_deref().expect("caption");
        assert!(
            cap.contains("⚠️ Verify in your bank app — screenshots can be edited."),
            "missing anti-fake warning: {cap}"
        );
        assert!(proofs[0].reply_markup.is_some());
    }
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert!(
            msgs.iter()
                .any(|m| m.text.contains("Screenshot sent to the host")),
            "expected member confirmation: {msgs:?}"
        );
    }

    // 6. Host DM 403 fallback on proof photo delivery auto-disables host DM and falls back to group chat!
    api.clear_records();
    api.fail_dm_photo_file_id_403.store(true, Ordering::Relaxed);
    handle_telegram_update(
        &callback_update(
            1006,
            "cq-prf-retry",
            alice.clone(),
            GROUP_CHAT_ID,
            12,
            &CallbackAction::AttachProof {
                claim_id: claim_id.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("re-attach proof prompt");
    let prompt2 = api.last_prompt_msg(GROUP_CHAT_ID);
    api.clear_records();
    let mut reply_photo2 = group_msg(GROUP_CHAT_ID, 52, alice, "");
    reply_photo2.text = None;
    reply_photo2.reply_to_message = Some(Box::new(prompt2));
    reply_photo2.photo = vec![TelegramPhotoSize {
        file_id: "file-fb".to_string(),
        file_unique_id: "u-fb".to_string(),
        width: 800,
        height: 1200,
        file_size: Some(40000),
    }];
    handle_telegram_update(
        &TelegramUpdate {
            update_id: 1007,
            my_chat_member: None,
            message: Some(reply_photo2),
            callback_query: None,
        },
        &ctx,
    )
    .await
    .expect("proof photo 403 fallback");
    assert!(
        !repo
            .get_user("10")
            .await
            .expect("host")
            .expect("exists")
            .dm_enabled,
        "403 must auto-disable host dm_enabled"
    );
    {
        let proofs = api.sent_photo_file_ids.lock().expect("lock");
        assert_eq!(proofs.len(), 2);
        assert_eq!(proofs[0].chat_id, "10");
        assert_eq!(proofs[1].chat_id, GROUP_CHAT_ID.to_string());
    }
}

#[tokio::test]
async fn host_double_confirm_and_different_amount_and_member_cancel_and_pending_claims_menu() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-2step", 10).await;
    for (uid, name) in [("20", "Alice"), ("21", "Bob"), ("22", "Cara")] {
        repo.upsert_user(uid, name, None, Some(true), Some(NOW_ISO), NOW_ISO)
            .await
            .expect("seed user");
        repo.upsert_plan_member("pln-2step", uid, MemberStatus::Active, NOW_ISO)
            .await
            .expect("add member");
    }
    add_debit(&repo, "led-2s-a", "pln-2step", 20, 700).await;
    add_debit(&repo, "led-2s-b", "pln-2step", 21, 700).await;
    add_debit(&repo, "led-2s-c", "pln-2step", 22, 700).await;

    let host = user(10, "Host", Some("host"));
    let alice = user(20, "Alice", Some("alice"));
    let bob = user(21, "Bob", Some("bob"));
    let cara = user(22, "Cara", Some("cara"));

    for (upd_id, cq_id, u) in [
        (1101, "cq-p-a", alice.clone()),
        (1102, "cq-p-b", bob.clone()),
        (1103, "cq-p-c", cara.clone()),
    ] {
        handle_telegram_update(
            &callback_update(
                upd_id,
                cq_id,
                u,
                GROUP_CHAT_ID,
                20,
                &CallbackAction::Paid {
                    plan_id: "pln-2step".to_string(),
                },
            ),
            &ctx,
        )
        .await
        .expect("paid");
    }

    let pending = repo
        .list_pending_claims("pln-2step")
        .await
        .expect("pending");
    assert_eq!(pending.len(), 3);
    let alice_claim = pending
        .iter()
        .find(|c| c.member_user_id == "20")
        .expect("alice claim")
        .id
        .clone();
    let bob_claim = pending
        .iter()
        .find(|c| c.member_user_id == "21")
        .expect("bob claim")
        .id
        .clone();
    let cara_claim = pending
        .iter()
        .find(|c| c.member_user_id == "22")
        .expect("cara claim")
        .id
        .clone();

    // Attach proof to Alice's claim so PendingClaims displays the proof badge.
    assert!(
        repo.attach_claim_proof(&alice_claim, "20", "proof-file-1")
            .await
            .expect("attach proof")
    );

    // 1. Host opens PendingClaims menu -> lists all 3, shows proof badge on Alice, per-claim buttons + Confirm All.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1104,
            "cq-pnd-1",
            host.clone(),
            GROUP_CHAT_ID,
            21,
            &CallbackAction::PendingClaims {
                plan_id: "pln-2step".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("pending menu");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].text.contains("Alice"));
        assert!(msgs[0].text.contains("📸 proof"), "{}", msgs[0].text);
        assert!(msgs[0].text.contains("Bob"));
        assert!(msgs[0].text.contains("Cara"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = &msgs[0].reply_markup else {
            panic!("expected pending claims keyboard");
        };
        let actions: Vec<CallbackAction> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(actions.contains(&CallbackAction::ConfirmClaim {
            claim_id: alice_claim.clone()
        }));
        assert!(actions.contains(&CallbackAction::BulkConfirm {
            plan_id: "pln-2step".to_string()
        }));
    }

    // 2. Outsider (Alice) cannot cancel Cara's claim; Cara cancels her own claim cleanly.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1105,
            "cq-can-wrong",
            alice,
            GROUP_CHAT_ID,
            22,
            &CallbackAction::CancelClaim {
                claim_id: cara_claim.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("wrong user cancel");
    assert_eq!(
        repo.get_claim(&cara_claim)
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Pending
    );

    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1106,
            "cq-can-cara",
            cara,
            GROUP_CHAT_ID,
            22,
            &CallbackAction::CancelClaim {
                claim_id: cara_claim.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("cara cancel");
    assert_eq!(
        repo.get_claim(&cara_claim)
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Cancelled
    );
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Undone. The host won't count it.")
    );

    // 3. Host taps ConfirmClaim on Alice -> step-2 bank prompt with all 4 buttons, NO ledger credit yet!
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1107,
            "cq-ok1-a",
            host.clone(),
            GROUP_CHAT_ID,
            23,
            &CallbackAction::ConfirmClaim {
                claim_id: alice_claim.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("confirm step 1");
    assert_eq!(
        repo.get_claim(&alice_claim)
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Pending
    );
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.contains("Verify in your bank app"));
        let kb = edits[0].reply_markup.as_ref().expect("step 2 keyboard");
        let actions: Vec<CallbackAction> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| b.callback_data.as_deref().and_then(decode_callback))
            .collect();
        assert!(actions.contains(&CallbackAction::ConfirmClaimStep2 {
            claim_id: alice_claim.clone()
        }));
        assert!(actions.contains(&CallbackAction::ConfirmClaimCustom {
            claim_id: alice_claim.clone()
        }));
        assert!(actions.contains(&CallbackAction::RejectClaim {
            claim_id: alice_claim.clone()
        }));
        assert!(actions.contains(&CallbackAction::PendingClaims {
            plan_id: "pln-2step".to_string()
        }));
    }

    // 4. Host confirms Alice step 2 -> Alice balance goes to 0.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1108,
            "cq-ok2-a",
            host.clone(),
            GROUP_CHAT_ID,
            23,
            &CallbackAction::ConfirmClaimStep2 {
                claim_id: alice_claim.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("confirm step 2");
    let entries_a = repo
        .list_ledger_entries("pln-2step")
        .await
        .expect("entries");
    assert_eq!(
        compute_member_balances(&entries_a)
            .expect("bal")
            .get("20")
            .copied(),
        Some(0)
    );

    // 5. Host taps ConfirmClaimCustom ("Different Amt") on Bob -> ForceReply -> replies "5.50" -> credits S$5.50!
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1109,
            "cq-okd-b",
            host.clone(),
            GROUP_CHAT_ID,
            24,
            &CallbackAction::ConfirmClaimCustom {
                claim_id: bob_claim.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("confirm custom start");
    let custom_prompt = api.last_prompt_msg(GROUP_CHAT_ID);
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].ephemeral, None);
        assert!(msgs[0].text.contains("actual SGD amount"));
    }

    api.clear_records();
    let mut custom_reply = group_msg(GROUP_CHAT_ID, 60, host.clone(), "5.50");
    custom_reply.reply_to_message = Some(Box::new(custom_prompt));
    handle_telegram_update(
        &TelegramUpdate {
            update_id: 1110,
            my_chat_member: None,
            message: Some(custom_reply),
            callback_query: None,
        },
        &ctx,
    )
    .await
    .expect("custom amt reply");

    assert_eq!(
        repo.get_claim(&bob_claim)
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Confirmed
    );
    let entries_b = repo
        .list_ledger_entries("pln-2step")
        .await
        .expect("entries");
    let bob_payment = entries_b
        .iter()
        .find(|e| e.member_user_id == "21" && e.kind == LedgerEntryKind::PaymentConfirmed)
        .expect("bob payment entry");
    assert_eq!(bob_payment.amount_cents, 550);
    assert_eq!(
        bob_payment.note.as_deref(),
        Some("Confirmed (adjusted amount)")
    );
    assert_eq!(
        compute_member_balances(&entries_b)
            .expect("bal")
            .get("21")
            .copied(),
        Some(150)
    );

    // 6. PendingClaims when empty shows clean empty message.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1111,
            "cq-pnd-empty",
            host,
            GROUP_CHAT_ID,
            25,
            &CallbackAction::PendingClaims {
                plan_id: "pln-2step".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("empty pending");
    assert!(
        api.sent_messages.lock().expect("lock")[0]
            .text
            .contains("No payments to confirm")
    );
}

#[tokio::test]
async fn cross_group_attach_proof_cancel_claim_pending_back_and_dm_proof_403_copy() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-xg", 10).await;
    repo.upsert_user(
        "20",
        "Alice",
        Some("alice"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed alice");
    repo.upsert_plan_member("pln-xg", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("member");
    add_debit(&repo, "led-xg-1", "pln-xg", 20, 600).await;

    let host = user(10, "Host", Some("host"));
    let alice = user(20, "Alice", Some("alice"));
    let other_group_id = -100999888;

    handle_telegram_update(
        &callback_update(
            1201,
            "cq-xg-paid",
            alice.clone(),
            GROUP_CHAT_ID,
            10,
            &CallbackAction::Paid {
                plan_id: "pln-xg".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("paid");
    let claim_id = repo.list_pending_claims("pln-xg").await.expect("pending")[0]
        .id
        .clone();

    // 1. Cross-group AttachProof and CancelClaim are rejected with "Payment claim not found." and no mutation.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1202,
            "cq-xg-prf",
            alice.clone(),
            other_group_id,
            11,
            &CallbackAction::AttachProof {
                claim_id: claim_id.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("cross-group attach proof");
    assert!(api.sent_messages.lock().expect("lock").is_empty());
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Payment claim not found.")
    );

    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1203,
            "cq-xg-can",
            alice.clone(),
            other_group_id,
            12,
            &CallbackAction::CancelClaim {
                claim_id: claim_id.clone(),
            },
        ),
        &ctx,
    )
    .await
    .expect("cross-group cancel");
    assert_eq!(
        repo.get_claim(&claim_id)
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Pending
    );
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("Payment claim not found.")
    );

    // 2. Tapping PendingClaims ("Back") on a public group step-2 bank card sends private reply instead of overwriting the group card.
    api.clear_records();
    let mut back_upd = callback_update(
        1204,
        "cq-xg-back",
        host,
        GROUP_CHAT_ID,
        13,
        &CallbackAction::PendingClaims {
            plan_id: "pln-xg".to_string(),
        },
    );
    back_upd
        .callback_query
        .as_mut()
        .expect("cq")
        .message
        .as_mut()
        .expect("msg")
        .text = Some("⚠️ Verify in your bank app".to_string());
    handle_telegram_update(&back_upd, &ctx)
        .await
        .expect("group back to pending");
    assert!(
        api.edited_messages.lock().expect("lock").is_empty(),
        "must not overwrite public group card with host Pending Claims menu"
    );
    assert_eq!(api.sent_messages.lock().expect("lock").len(), 1);
    assert!(
        api.sent_messages.lock().expect("lock")[0]
            .text
            .contains("Payments to Confirm")
    );

    // 3. DM-first plan proof upload when host DM returns 403 tells member "Screenshot saved, but I couldn't reach the host privately."
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-dm-prf".to_string(),
        chat_id: "10".to_string(),
        chat_title: None,
        name: "DM Proof Plan".to_string(),
        host_user_id: "10".to_string(),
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
    .expect("create dm plan");
    repo.upsert_plan_member("pln-dm-prf", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("member");
    add_debit(&repo, "led-dm-prf", "pln-dm-prf", 20, 500).await;
    repo.create_pending_claim(&PaymentClaim {
        id: "clm-dm-prf".to_string(),
        plan_id: "pln-dm-prf".to_string(),
        member_user_id: "20".to_string(),
        amount_cents: 500,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: NOW_ISO.to_string(),
        reviewed_at: None,
    })
    .await
    .expect("seed dm claim");

    api.clear_records();
    api.fail_dm_photo_file_id_403.store(true, Ordering::Relaxed);
    let attach_dm = TelegramUpdate {
        update_id: 1205,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: "cq-dm-prf".to_string(),
            from: alice.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: 90,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: alice.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: alice.username.clone(),
                },
                text: Some("dm card".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(
                encode_callback(&CallbackAction::AttachProof {
                    claim_id: "clm-dm-prf".to_string(),
                })
                .expect("encode"),
            ),
        }),
    };
    handle_telegram_update(&attach_dm, &ctx)
        .await
        .expect("dm attach proof");

    api.clear_records();
    let dm_photo = TelegramMessage {
        document: None,
        message_thread_id: None,
        is_topic_message: false,
        contact: None,
        new_chat_members: Vec::new(),
        left_chat_member: None,
        message_id: 91,
        ephemeral_message_id: None,
        from: Some(alice.clone()),
        chat: TelegramChat {
            id: alice.id,
            chat_type: "private".to_string(),
            title: None,
            username: alice.username,
        },
        text: None,
        caption: None,
        photo: vec![TelegramPhotoSize {
            file_id: "file-dm-403".to_string(),
            file_unique_id: "u-dm-403".to_string(),
            width: 800,
            height: 1200,
            file_size: Some(32000),
        }],
        reply_to_message: None,
        entities: Vec::new(),
        users_shared: None,
        migrate_to_chat_id: None,
    };
    handle_telegram_update(
        &TelegramUpdate {
            update_id: 1206,
            my_chat_member: None,
            message: Some(dm_photo),
            callback_query: None,
        },
        &ctx,
    )
    .await
    .expect("dm proof upload 403");

    assert_eq!(
        repo.get_claim("clm-dm-prf")
            .await
            .expect("claim")
            .expect("exists")
            .proof_file_id
            .as_deref(),
        Some("file-dm-403")
    );
    let msgs = api.sent_messages.lock().expect("lock");
    assert!(
        msgs.iter().any(|m| m
            .text
            .contains("Screenshot saved, but I couldn't reach the host privately.")),
        "expected DM 403 fallback copy: {msgs:?}"
    );
}

#[tokio::test]
async fn cross_group_callbacks_reject_foreign_group_and_allow_own_group_and_dm() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-xg4", 10).await;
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
    repo.upsert_plan_member("pln-xg4", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("enroll alice");
    add_debit(&repo, "led-xg4-1", "pln-xg4", 20, 500).await;

    let alice = user(20, "Alice", Some("alice"));
    let foreign_group_id = -9999_i64;

    // 1. All 4 callbacks from foreign group (-9999) are rejected with "Plan not found." and zero mutations.
    for (idx, (cq_id, action)) in [
        (
            "cq-xg4-qr",
            CallbackAction::Qr {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        (
            "cq-xg4-paid",
            CallbackAction::Paid {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        (
            "cq-xg4-hist",
            CallbackAction::History {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        (
            "cq-xg4-snz",
            CallbackAction::Snooze {
                plan_id: "pln-xg4".to_string(),
            },
        ),
    ]
    .into_iter()
    .enumerate()
    {
        api.clear_records();
        handle_telegram_update(
            &callback_update(
                1300 + idx as i64,
                cq_id,
                alice.clone(),
                foreign_group_id,
                50 + idx as i64,
                &action,
            ),
            &ctx,
        )
        .await
        .expect("foreign group callback");

        assert!(api.sent_photos.lock().expect("lock").is_empty());
        assert!(api.sent_messages.lock().expect("lock").is_empty());
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].show_alert, Some(true));
        assert_eq!(answers[0].text.as_deref(), Some("Plan not found."));
    }
    assert!(
        repo.list_pending_claims("pln-xg4")
            .await
            .expect("claims")
            .is_empty()
    );
    assert_eq!(
        repo.list_plan_members("pln-xg4").await.expect("members")[0].snoozed_until_sgt,
        None
    );

    // 2. All 4 callbacks from the plan's own group succeed.
    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1310,
            "cq-own-qr",
            alice.clone(),
            GROUP_CHAT_ID,
            60,
            &CallbackAction::Qr {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("own group qr");
    assert_eq!(api.sent_photos.lock().expect("lock").len(), 1);

    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1311,
            "cq-own-hist",
            alice.clone(),
            GROUP_CHAT_ID,
            61,
            &CallbackAction::History {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("own group history");
    assert!(
        api.sent_messages.lock().expect("lock")[0]
            .text
            .contains("Recent Activity")
    );

    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1312,
            "cq-own-snz",
            alice.clone(),
            GROUP_CHAT_ID,
            62,
            &CallbackAction::Snooze {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("own group snooze");
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("No reminders until 3 Apr 2026.")
    );

    api.clear_records();
    handle_telegram_update(
        &callback_update(
            1313,
            "cq-own-paid",
            alice.clone(),
            GROUP_CHAT_ID,
            63,
            &CallbackAction::Paid {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("own group paid");
    let group_claim = repo.list_pending_claims("pln-xg4").await.expect("claims");
    assert_eq!(group_claim.len(), 1);

    // Cancel Alice's claim so private DM Paid can also be exercised cleanly.
    repo.apply_claim_transition(
        &PaymentClaim {
            status: ClaimStatus::Cancelled,
            reviewed_by: Some("20".to_string()),
            reviewed_at: Some(NOW_ISO.to_string()),
            ..group_claim[0].clone()
        },
        None,
    )
    .await
    .expect("cancel claim");

    // 3. All 4 callbacks from private DM succeed.
    let dm_cb = |update_id: i64, cq_id: &str, action: &CallbackAction| TelegramUpdate {
        update_id,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: cq_id.to_string(),
            from: alice.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: update_id,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: alice.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: alice.username.clone(),
                },
                text: Some("dm card".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(encode_callback(action).expect("encode")),
        }),
    };

    api.clear_records();
    handle_telegram_update(
        &dm_cb(
            1320,
            "cq-dm-qr",
            &CallbackAction::Qr {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("dm qr");
    assert_eq!(api.sent_photos.lock().expect("lock").len(), 1);

    api.clear_records();
    handle_telegram_update(
        &dm_cb(
            1321,
            "cq-dm-hist",
            &CallbackAction::History {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("dm history");
    assert!(
        api.edited_messages.lock().expect("lock")[0]
            .text
            .contains("Recent Activity")
    );

    api.clear_records();
    handle_telegram_update(
        &dm_cb(
            1322,
            "cq-dm-snz",
            &CallbackAction::Snooze {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("dm snooze");
    assert_eq!(
        api.answered_callbacks.lock().expect("lock")[0]
            .text
            .as_deref(),
        Some("No reminders until 3 Apr 2026.")
    );

    api.clear_records();
    handle_telegram_update(
        &dm_cb(
            1323,
            "cq-dm-paid",
            &CallbackAction::Paid {
                plan_id: "pln-xg4".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("dm paid");
    assert_eq!(
        repo.list_pending_claims("pln-xg4")
            .await
            .expect("dm claim")
            .len(),
        1
    );
}

#[tokio::test]
async fn mark_paid_double_tap_is_atomic_and_cancels_pending_claim() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    seed_plan(&repo, "pln-mp-dbl", 10).await;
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
    repo.upsert_plan_member("pln-mp-dbl", "20", MemberStatus::Active, NOW_ISO)
        .await
        .expect("enroll alice");
    add_debit(&repo, "led-mp-dbl", "pln-mp-dbl", 20, 600).await;
    repo.create_pending_claim(&PaymentClaim {
        id: "clm-mp-dbl".to_string(),
        plan_id: "pln-mp-dbl".to_string(),
        member_user_id: "20".to_string(),
        amount_cents: 600,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: NOW_ISO.to_string(),
        reviewed_at: None,
    })
    .await
    .expect("seed pending claim");

    let host = user(10, "Host", Some("host"));
    let mp_action = CallbackAction::MemberAction {
        plan_id: "pln-mp-dbl".to_string(),
        action: "mp".to_string(),
        user_id: "20".to_string(),
    };

    // First tap marks paid, cancels pending claim, and sends one DM notification.
    handle_telegram_update(
        &callback_update(1401, "cq-mp-1", host.clone(), GROUP_CHAT_ID, 80, &mp_action),
        &ctx,
    )
    .await
    .expect("first mark paid");
    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].text.as_deref(), Some("Marked S$6.00 paid!"));
        assert_eq!(answers[0].show_alert, Some(false));
    }
    assert_eq!(
        repo.get_claim("clm-mp-dbl")
            .await
            .expect("claim")
            .expect("exists")
            .status,
        ClaimStatus::Cancelled
    );
    let dm_notifs_first = api
        .sent_messages
        .lock()
        .expect("lock")
        .iter()
        .filter(|m| m.chat_id.as_deref() == Some("20") && m.text.contains("Marked paid"))
        .count();
    assert_eq!(dm_notifs_first, 1);

    // Second tap returns "Already settled." (show_alert: false), inserts 0 extra PaymentConfirmed rows,
    // and sends 0 extra DM notifications.
    api.clear_records();
    handle_telegram_update(
        &callback_update(1402, "cq-mp-2", host, GROUP_CHAT_ID, 80, &mp_action),
        &ctx,
    )
    .await
    .expect("second mark paid");
    {
        let answers = api.answered_callbacks.lock().expect("lock");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].text.as_deref(), Some("Already settled."));
        assert_eq!(answers[0].show_alert, Some(false));
    }
    assert!(api.sent_messages.lock().expect("lock").is_empty());

    let entries = repo
        .list_ledger_entries("pln-mp-dbl")
        .await
        .expect("entries");
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.kind == LedgerEntryKind::PaymentConfirmed)
            .count(),
        1
    );
}

#[tokio::test]
async fn remind_now_reports_truthful_delivery_uses_nicknames_and_human_month_label() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    let host = user(710, "Host", Some("host710"));
    repo.upsert_user(
        "710",
        "Host",
        Some("host710"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed host");
    repo.upsert_user(
        "720",
        "Matthew Tan",
        Some("matthew_sg"),
        Some(false),
        None,
        NOW_ISO,
    )
    .await
    .expect("seed matthew unregistered");
    repo.upsert_user(
        "721",
        "Jason",
        Some("jason_sg"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed jason registered");

    // 1. Group plan with NO billing cycle yet and 1 in-group unregistered member ("Matty" nickname).
    seed_plan(&repo, "pln-rmd-truth", 710).await;
    repo.upsert_plan_member("pln-rmd-truth", "720", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add matthew");
    repo.set_member_nickname("pln-rmd-truth", "720", Some("Matty"), NOW_ISO)
        .await
        .expect("set nickname");
    add_debit(&repo, "led-rt-1", "pln-rmd-truth", 720, 350).await;

    handle_telegram_update(
        &callback_update(
            1501,
            "cq-rt-grponly",
            host.clone(),
            GROUP_CHAT_ID,
            90,
            &CallbackAction::RemindNow {
                plan_id: "pln-rmd-truth".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("remind group only");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 1, "only group message sent");
        assert_eq!(msgs[0].chat_id.as_deref(), Some("-1001234567890"));
        assert!(
            msgs[0].text.contains("(Apr 2026)"),
            "must use human month label instead of 'current': {}",
            msgs[0].text
        );
        assert!(!msgs[0].text.contains("(current)"));
        assert!(
            msgs[0]
                .text
                .contains(r#"<a href="tg://user?id=720">Matty</a>"#),
            "must use the nickname in a mention that notifies: {}",
            msgs[0].text
        );
        assert!(!msgs[0].text.contains("Matthew Tan"));

        let ans = api.answered_callbacks.lock().expect("lock");
        assert_eq!(ans[0].show_alert, Some(false));
        let toast = ans[0].text.as_deref().unwrap_or("");
        assert_eq!(toast, "🔔 Reminded 1 person in the group.");
    }
    let act_1 = repo
        .list_recent_activity("pln-rmd-truth", 5)
        .await
        .expect("activity");
    assert_eq!(act_1.len(), 1);
    assert_eq!(act_1[0].event_type, "reminder_sent");
    assert_eq!(act_1[0].detail.as_deref(), Some("group only: 1"));

    // 2. Add registered Jason -> mixed group + DM delivery!
    // (Later the same day, once the 10-minute gap between reminders is over.)
    let later_iso = format_utc_rfc3339(ctx.now_unix_secs + 3_600);
    let ctx = BotContext {
        topic: None,
        now_unix_secs: ctx.now_unix_secs + 3_600,
        now_iso: &later_iso,
        ..ctx
    };
    api.clear_records();
    repo.upsert_plan_member("pln-rmd-truth", "721", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add jason");
    add_debit(&repo, "led-rt-2", "pln-rmd-truth", 721, 350).await;

    handle_telegram_update(
        &callback_update(
            1502,
            "cq-rt-mixed",
            host.clone(),
            GROUP_CHAT_ID,
            90,
            &CallbackAction::RemindNow {
                plan_id: "pln-rmd-truth".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("remind mixed");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2, "group message + Jason DM");
        assert_eq!(msgs[0].chat_id.as_deref(), Some("-1001234567890"));
        assert_eq!(msgs[1].chat_id.as_deref(), Some("721"));
        let ans = api.answered_callbacks.lock().expect("lock");
        assert_eq!(ans[0].show_alert, Some(false));
        let toast = ans[0].text.as_deref().unwrap_or("");
        assert_eq!(toast, "🔔 Reminded 2 people.");
    }

    // 3. DM-hosted plan with unregistered Matthew -> 0 sent, show_alert: true, NO bogus reminder activity!
    api.clear_records();
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-rmd-dm-unreg".to_string(),
        chat_id: "710".to_string(),
        chat_title: None,
        name: "Private DM Plan".to_string(),
        host_user_id: "710".to_string(),
        proxy,
        total_cents: 1000,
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
    repo.upsert_plan_member("pln-rmd-dm-unreg", "720", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add matthew");
    repo.set_member_nickname("pln-rmd-dm-unreg", "720", Some("Matty"), NOW_ISO)
        .await
        .expect("nickname matty");
    add_debit(&repo, "led-rt-dm1", "pln-rmd-dm-unreg", 720, 500).await;

    let dm_remind = TelegramUpdate {
        update_id: 1503,
        my_chat_member: None,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: "cq-rt-dm-unreg".to_string(),
            from: host.clone(),
            message: Some(TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: 91,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: host.id,
                    chat_type: "private".to_string(),
                    title: None,
                    username: host.username.clone(),
                },
                text: Some("Manage Plan".to_string()),
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }),
            data: Some(
                encode_callback(&CallbackAction::RemindNow {
                    plan_id: "pln-rmd-dm-unreg".to_string(),
                })
                .expect("encode"),
            ),
        }),
    };
    handle_telegram_update(&dm_remind, &ctx)
        .await
        .expect("dm remind unreg");
    assert!(api.sent_messages.lock().expect("lock").is_empty());
    {
        let ans = api.answered_callbacks.lock().expect("lock");
        assert_eq!(ans[0].show_alert, Some(true));
        let alert = ans[0].text.as_deref().unwrap_or("");
        assert!(
            alert.contains("Couldn't DM Matty") && alert.contains("haven't started @CenvyBot"),
            "unexpected DM unreg alert: {alert}"
        );
    }
    assert!(
        repo.list_recent_activity("pln-rmd-dm-unreg", 10)
            .await
            .expect("activity")
            .is_empty(),
        "must NOT record reminder_sent when 0 DMs delivered"
    );
}

#[tokio::test]
async fn remind_now_group_plan_handles_external_dm_only_member_via_get_chat_member() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    let host = user(730, "Host", Some("host730"));
    repo.upsert_user(
        "730",
        "Host",
        Some("host730"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed host");
    repo.upsert_user(
        "740",
        "Matthew",
        Some("matt_ext"),
        Some(false),
        None,
        NOW_ISO,
    )
    .await
    .expect("seed matthew");
    repo.upsert_user(
        "741",
        "Jason",
        Some("jason_in"),
        Some(true),
        Some(NOW_ISO),
        NOW_ISO,
    )
    .await
    .expect("seed jason");

    seed_plan(&repo, "pln-ext", 730).await;
    repo.upsert_plan_member("pln-ext", "740", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add matthew");
    add_debit(&repo, "led-ext-m", "pln-ext", 740, 350).await;

    // Mark Matthew (740) as NOT in the group chat (`status: "left"`).
    api.chat_member_statuses
        .lock()
        .expect("lock")
        .insert((GROUP_CHAT_ID.to_string(), 740), Ok("left".to_string()));

    // 1. External member with dm_enabled == false: 0 group msgs, 0 DMs, 0 activity, show_alert: true!
    handle_telegram_update(
        &callback_update(
            1510,
            "cq-ext-unreach",
            host.clone(),
            GROUP_CHAT_ID,
            92,
            &CallbackAction::RemindNow {
                plan_id: "pln-ext".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("remind unreachable external");
    assert!(
        api.sent_messages.lock().expect("lock").is_empty(),
        "must send 0 group and 0 DM messages for unreachable external member"
    );
    {
        let ans = api.answered_callbacks.lock().expect("lock");
        assert_eq!(ans[0].show_alert, Some(true));
        let alert = ans[0].text.as_deref().unwrap_or("");
        assert!(
            alert.contains("Can't reach Matthew") && alert.contains("not in the group"),
            "unexpected unreachable alert: {alert}"
        );
    }
    assert!(
        repo.list_recent_activity("pln-ext", 10)
            .await
            .expect("activity")
            .is_empty(),
        "must log 0 reminder_sent when 0 channels delivered"
    );

    // 2. Enable DM on Matthew -> 0 group msgs, 1 private DM reminder, logs "DM only: 1"!
    api.clear_records();
    repo.set_user_dm_enabled("740", true, NOW_ISO)
        .await
        .expect("enable dm");
    handle_telegram_update(
        &callback_update(
            1511,
            "cq-ext-dm",
            host.clone(),
            GROUP_CHAT_ID,
            92,
            &CallbackAction::RemindNow {
                plan_id: "pln-ext".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("remind external via dm");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 1, "only 1 private DM, 0 group msgs");
        assert_eq!(msgs[0].chat_id.as_deref(), Some("740"));
        assert!(msgs[0].text.contains("Matthew"), "{}", msgs[0].text);
        let ans = api.answered_callbacks.lock().expect("lock");
        assert_eq!(ans[0].show_alert, Some(false));
        assert_eq!(ans[0].text.as_deref(), Some("🔔 Reminded 1 person by DM."));
    }
    let acts = repo
        .list_recent_activity("pln-ext", 5)
        .await
        .expect("activity");
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].detail.as_deref(), Some("DM only: 1"));

    // 3. Mixed: Jason IS in group (`member`), Matthew returns HTTP 400 (`PARTICIPANT_ID_INVALID`) with dm_enabled == false.
    //    Group message must mention ONLY Jason (never leak Matthew into the group!).
    //    (Later the same day, once the 10-minute gap between reminders is over.)
    let later_iso = format_utc_rfc3339(ctx.now_unix_secs + 3_600);
    let ctx = BotContext {
        topic: None,
        now_unix_secs: ctx.now_unix_secs + 3_600,
        now_iso: &later_iso,
        ..ctx
    };
    api.clear_records();
    repo.set_user_dm_enabled("740", false, NOW_ISO)
        .await
        .expect("disable matthew dm");
    repo.upsert_plan_member("pln-ext", "741", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add jason");
    add_debit(&repo, "led-ext-j", "pln-ext", 741, 350).await;
    {
        let mut map = api.chat_member_statuses.lock().expect("lock");
        map.insert((GROUP_CHAT_ID.to_string(), 740), Err(400));
        map.insert((GROUP_CHAT_ID.to_string(), 741), Ok("member".to_string()));
    }

    handle_telegram_update(
        &callback_update(
            1512,
            "cq-ext-mixed",
            host,
            GROUP_CHAT_ID,
            92,
            &CallbackAction::RemindNow {
                plan_id: "pln-ext".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("remind mixed external + in-group");
    {
        let msgs = api.sent_messages.lock().expect("lock");
        assert_eq!(msgs.len(), 2, "group msg for Jason + DM for Jason");
        assert_eq!(msgs[0].chat_id.as_deref(), Some("-1001234567890"));
        assert!(msgs[0].text.contains("Jason"), "{}", msgs[0].text);
        assert!(
            !msgs[0].text.contains("Matthew"),
            "must NEVER post external friend's debt in group: {}",
            msgs[0].text
        );
        assert_eq!(msgs[1].chat_id.as_deref(), Some("741"));
        let ans = api.answered_callbacks.lock().expect("lock");
        assert_eq!(ans[0].show_alert, Some(true));
        let alert = ans[0].text.as_deref().unwrap_or("");
        assert!(
            alert.contains("Can't reach Matthew"),
            "expected unreachable warning for Matthew: {alert}"
        );
    }
}

#[tokio::test]
async fn activity_log_records_events_renders_sgt_nicknames_privacy_and_caps_at_15_and_100() {
    let repo = setup_repo().await;
    let api = MockTelegramApi::new();
    let ids = SeqIdGen::new();
    let ctx = make_ctx(&repo, &api, &ids);

    let host = user(750, "Host", Some("host750"));
    let alice = user(760, "Alice RealName", Some("alice760"));
    let bob = user(761, "Bob SecretName", Some("bob761"));

    for (id, name, un) in [
        ("750", "Host", Some("host750")),
        ("760", "Alice RealName", Some("alice760")),
        ("761", "Bob SecretName", Some("bob761")),
    ] {
        repo.upsert_user(id, name, un, Some(true), Some(NOW_ISO), NOW_ISO)
            .await
            .expect("seed user");
    }

    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-act".to_string(),
        chat_id: "750".to_string(), // DM plan to test non-host privacy too
        chat_title: None,
        name: "Spotify Family".to_string(),
        host_user_id: "750".to_string(),
        proxy,
        total_cents: 2100,
        cadence: Cadence::Monthly,
        anchor_day: 3,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: false,
        split_seats: Some(3),
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 3).expect("date"),
        now_iso: NOW_ISO.to_string(),
    })
    .await
    .expect("create plan");
    repo.upsert_plan_member("pln-act", "760", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add alice");
    repo.upsert_plan_member("pln-act", "761", MemberStatus::Active, NOW_ISO)
        .await
        .expect("add bob");
    repo.set_member_nickname("pln-act", "760", Some("AliNick"), NOW_ISO)
        .await
        .expect("nickname alice");

    // Seed 90 older filler events + trigger real events (skip bill, mark paid, remind) to test >100 rolling cap!
    for i in 1..=95usize {
        let mins = i / 60;
        let secs = i % 60;
        repo.record_activity(&storage::ActivityLogInput {
            id: format!("act-seed-{i:03}"),
            plan_id: "pln-act".to_string(),
            event_type: "plan_edited".to_string(),
            actor_user_id: Some("750".to_string()),
            target_user_id: None,
            amount_cents: None,
            detail: Some("Reminders".to_string()),
            created_at: format!("2026-03-01T00:{mins:02}:{secs:02}Z"),
        })
        .await
        .expect("seed old activity");
    }

    // Add an Alice event and several Bob events using real UTC rollover timestamp `2027-01-01T16:33:00Z` -> `2 Jan 00:33`.
    repo.record_activity(&storage::ActivityLogInput {
        id: "act-plan-created".to_string(),
        plan_id: "pln-act".to_string(),
        event_type: "plan_created".to_string(),
        actor_user_id: Some("750".to_string()),
        target_user_id: None,
        amount_cents: Some(2100),
        detail: None,
        created_at: "2027-01-01T16:30:00Z".to_string(),
    })
    .await
    .expect("plan_created");
    repo.record_activity(&storage::ActivityLogInput {
        id: "act-alice-paid".to_string(),
        plan_id: "pln-act".to_string(),
        event_type: "claim_confirmed".to_string(),
        actor_user_id: Some("750".to_string()),
        target_user_id: Some("760".to_string()),
        amount_cents: Some(700),
        detail: None,
        created_at: "2027-01-01T16:31:00Z".to_string(),
    })
    .await
    .expect("alice paid");
    for j in 1..=6 {
        repo.record_activity(&storage::ActivityLogInput {
            id: format!("act-bob-paid-{j}"),
            plan_id: "pln-act".to_string(),
            event_type: "marked_paid".to_string(),
            actor_user_id: Some("750".to_string()),
            target_user_id: Some("761".to_string()),
            amount_cents: Some(700),
            detail: None,
            created_at: format!("2027-01-01T16:32:{j:02}Z"),
        })
        .await
        .expect("bob paid");
    }

    // Trigger real `skipok` flow via callback to verify live activity recording too!
    let dm_cb =
        |upd_id: i64, cq_id: &str, from: TelegramUser, action: &CallbackAction| TelegramUpdate {
            update_id: upd_id,
            my_chat_member: None,
            message: None,
            callback_query: Some(TelegramCallbackQuery {
                id: cq_id.to_string(),
                from: from.clone(),
                message: Some(TelegramMessage {
                    document: None,
                    message_thread_id: None,
                    is_topic_message: false,
                    contact: None,
                    new_chat_members: Vec::new(),
                    left_chat_member: None,
                    message_id: 50,
                    ephemeral_message_id: None,
                    from: None,
                    chat: TelegramChat {
                        id: from.id,
                        chat_type: "private".to_string(),
                        title: None,
                        username: from.username.clone(),
                    },
                    text: Some("Manage Plan".to_string()),
                    caption: None,
                    photo: Vec::new(),
                    reply_to_message: None,
                    entities: Vec::new(),
                    users_shared: None,
                    migrate_to_chat_id: None,
                }),
                data: Some(encode_callback(action).expect("encode")),
            }),
        };

    handle_telegram_update(
        &dm_cb(
            1520,
            "cq-act-skip",
            host.clone(),
            &CallbackAction::Edit {
                plan_id: "pln-act".to_string(),
                field: "skipok".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("skipok");

    // 95 + 1 + 1 + 6 + 1 = 104 inserts -> rolling cut-off MUST cap raw table at strictly 100!
    let stored = repo
        .list_recent_activity("pln-act", 200)
        .await
        .expect("list all");
    assert_eq!(stored.len(), storage::MAX_ACTIVITY_LOGS_PER_PLAN);
    // PDPA hygiene: NO display names or nicknames persisted in `detail`!
    for row in &stored {
        if let Some(d) = &row.detail {
            assert!(!d.contains("Alice"));
            assert!(!d.contains("AliNick"));
            assert!(!d.contains("Bob"));
            assert!(!d.contains(RAW_MOBILE_DIGITS));
        }
    }

    // 1. Host taps 📜 Activity -> sees latest 15 events, SGT timestamps (`2 Jan 00:31`), nickname `AliNick`,
    //    cut-off footer, and `[ ⬅️ Manage ]` + `[ 📊 My Plans ]` buttons!
    api.clear_records();
    handle_telegram_update(
        &dm_cb(
            1521,
            "cq-act-host",
            host.clone(),
            &CallbackAction::History {
                plan_id: "pln-act".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host history");
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        let text = &edits[0].text;
        assert!(
            text.contains("2 Jan 00:31"),
            "expected SGT rollover: {text}"
        );
        assert!(
            text.contains("AliNick"),
            "expected nickname applied: {text}"
        );
        assert!(!text.contains("Alice RealName"), "{text}");
        assert!(text.contains("Bob SecretName"), "{text}");
        assert!(
            text.contains("Skipped bill (3 Apr 2026 → 3 May 2026)"),
            "{text}"
        );
        assert!(text.contains("Latest 15 changes, Singapore time"), "{text}");
        let kb = edits[0].reply_markup.as_ref().expect("kb");
        assert_eq!(kb.inline_keyboard.len(), 1);
        assert_eq!(kb.inline_keyboard[0][0].text, "⬅️ Back");
        assert_eq!(kb.inline_keyboard[0].len(), 1);
    }

    // 2. Non-host DM member (Alice) sees her own event + plan-wide events, NEVER Bob SecretName,
    //    and gets ONLY `[ 📊 My Plans ]`!
    api.clear_records();
    handle_telegram_update(
        &dm_cb(
            1522,
            "cq-act-alice",
            alice,
            &CallbackAction::History {
                plan_id: "pln-act".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("alice history");
    {
        let edits = api.edited_messages.lock().expect("lock");
        assert_eq!(edits.len(), 1);
        let text = &edits[0].text;
        assert!(text.contains("AliNick"), "{text}");
        assert!(text.contains("Plan created"), "{text}");
        assert!(text.contains("Skipped bill"), "{text}");
        assert!(
            !text.contains("Bob SecretName"),
            "DM-plan non-host activity leaked Bob: {text}"
        );
        let kb = edits[0].reply_markup.as_ref().expect("kb");
        assert_eq!(kb.inline_keyboard[0].len(), 1);
        assert_eq!(kb.inline_keyboard[0][0].text, "⬅️ Back");
    }

    // 3. PDPA `/forget` on Bob automatically anonymizes Bob's past activity to `Former Member`!
    let _ = repo.forget_user("761", NOW_ISO).await.expect("forget bob");
    api.clear_records();
    handle_telegram_update(
        &dm_cb(
            1523,
            "cq-act-host-after-forget",
            host,
            &CallbackAction::History {
                plan_id: "pln-act".to_string(),
            },
        ),
        &ctx,
    )
    .await
    .expect("host history after forget");
    {
        let edits = api.edited_messages.lock().expect("lock");
        let text = &edits[0].text;
        assert!(text.contains("Former Member"), "{text}");
        assert!(!text.contains("Bob SecretName"), "{text}");
    }
    let _ = bob;
}
