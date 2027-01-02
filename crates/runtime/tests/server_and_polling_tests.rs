use std::collections::VecDeque;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use runtime::{
    DEFAULT_BILLING_HOUR_SGT, DEFAULT_CRON_BATCH_LIMIT, MAX_WEBHOOK_BODY_BYTES,
    NativeServerOptions, PollBatchStats, RuntimeApp, RuntimeConfig, RuntimeError, build_native_app,
    default_bot_commands, poll_updates_once, register_bot_commands, register_webhook,
    resolve_bot_username, run_polling_loop, start_native_server, start_server_with_app,
    wait_for_bot_username,
};
use storage::{CenvyRepository, ProxyCipher, SqlExecutor, SqliteExecutor, run_migrations};
use telegram_bot::{
    AnswerCallbackQueryRequest, EditMessageTextRequest, SendDocumentRequest, SendMessageRequest,
    SendPhotoFileIdRequest, SendPhotoRequest, TelegramApi, TelegramApiError, TelegramChat,
    TelegramMessage,
};

const TEST_WEBHOOK_SECRET: &str = "super_secret_webhook_token_12345";
const TEST_BOT_TOKEN: &str = "123456:ABC-DEF-SECRET-BOT-TOKEN";
const TEST_UNIX_2026_04_02_0900_SGT: i64 = 1_775_091_600;
const EXPECTED_COMMANDS: [&str; 11] = [
    "start",
    "newplan",
    "status",
    "addmember",
    "credit",
    "editplan",
    "snooze",
    "export",
    "forget",
    "cancel",
    "help",
];

fn valid_test_key_b64() -> String {
    STANDARD.encode([0x42_u8; 32])
}

#[derive(Default)]
struct MockTelegramApi {
    sent_messages: Mutex<Vec<SendMessageRequest>>,
    raw_calls: Mutex<Vec<(String, serde_json::Value)>>,
    raw_responses: Mutex<VecDeque<Result<serde_json::Value, TelegramApiError>>>,
    fail_chat_id: Mutex<Option<String>>,
    panic_chat_id: Mutex<Option<String>>,
    send_delay_ms: std::sync::atomic::AtomicU64,
    sending: std::sync::atomic::AtomicUsize,
    most_at_once: std::sync::atomic::AtomicUsize,
}

impl MockTelegramApi {
    fn push_raw_response(&self, resp: Result<serde_json::Value, TelegramApiError>) {
        self.raw_responses.lock().expect("lock").push_back(resp);
    }

    fn set_fail_chat_id(&self, chat_id: impl Into<String>) {
        *self.fail_chat_id.lock().expect("lock") = Some(chat_id.into());
    }

    fn fake_message(chat_id: i64) -> TelegramMessage {
        TelegramMessage {
            document: None,
            message_thread_id: None,
            is_topic_message: false,
            contact: None,
            new_chat_members: Vec::new(),
            left_chat_member: None,
            message_id: 100,
            ephemeral_message_id: None,
            from: None,
            chat: TelegramChat {
                id: chat_id,
                chat_type: "private".to_owned(),
                title: None,
                username: None,
            },
            text: None,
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
        let delay = self
            .send_delay_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        let sending = self.sending.fetch_add(1, SeqCst) + 1;
        self.most_at_once.fetch_max(sending, SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        self.sending.fetch_sub(1, SeqCst);
        let panic_chat_id = self.panic_chat_id.lock().expect("lock").clone();
        assert!(
            panic_chat_id.is_none() || req.chat_id != panic_chat_id,
            "simulated bug"
        );
        let fail_match = self
            .fail_chat_id
            .lock()
            .expect("lock")
            .as_deref()
            .is_some_and(|id| req.chat_id.as_deref() == Some(id));
        if fail_match {
            return Err(TelegramApiError {
                status_code: 500,
                description: "simulated sendMessage failure".to_owned(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        let chat_id = req
            .chat_id
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        self.sent_messages.lock().expect("lock").push(req);
        Ok(Self::fake_message(chat_id))
    }

    async fn send_photo(&self, req: SendPhotoRequest) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req
            .chat_id
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        Ok(Self::fake_message(chat_id))
    }

    async fn send_photo_file_id(
        &self,
        req: SendPhotoFileIdRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        Ok(Self::fake_message(chat_id))
    }

    async fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        Ok(Self::fake_message(chat_id))
    }

    async fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        Ok(Self::fake_message(chat_id))
    }

    async fn answer_callback_query(
        &self,
        _req: AnswerCallbackQueryRequest,
    ) -> Result<(), TelegramApiError> {
        Ok(())
    }

    async fn delete_message(
        &self,
        _chat_id: &str,
        _message_id: i64,
    ) -> Result<(), TelegramApiError> {
        Ok(())
    }

    async fn raw_call(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, TelegramApiError> {
        self.raw_calls
            .lock()
            .expect("lock")
            .push((method.to_owned(), payload.clone()));
        if let Some(resp) = self.raw_responses.lock().expect("lock").pop_front() {
            return resp;
        }
        Ok(serde_json::json!(true))
    }
}

async fn setup_app() -> Arc<RuntimeApp<SqliteExecutor, MockTelegramApi>> {
    let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&sqlite).await.expect("migrations");
    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let repo = CenvyRepository::new(sqlite, cipher);
    Arc::new(RuntimeApp::new(
        repo,
        MockTelegramApi::default(),
        TEST_WEBHOOK_SECRET,
        "CenvyBot",
        DEFAULT_CRON_BATCH_LIMIT,
        DEFAULT_BILLING_HOUR_SGT,
    ))
}

fn start_update_json(
    update_id: i64,
    user_id: i64,
    first_name: &str,
    username: &str,
) -> serde_json::Value {
    serde_json::json!({
        "update_id": update_id,
        "message": {
            "message_id": update_id,
            "from": {
                "id": user_id,
                "first_name": first_name,
                "username": username
            },
            "chat": {
                "id": user_id,
                "type": "private",
                "username": username
            },
            "text": "/start"
        }
    })
}

#[tokio::test]
async fn axum_server_enforces_routes_auth_limits_and_persists_start_update() {
    let app = setup_app().await;
    let handle = start_server_with_app(
        Arc::clone(&app),
        NativeServerOptions {
            bind_addr: "127.0.0.1:0".to_owned(),
            cron_interval_secs: 0,
        },
    )
    .await
    .expect("start server");

    let base_url = format!("http://{}", handle.local_addr);
    let client = reqwest::Client::new();

    // GET /health -> 200 JSON
    let health = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), 200);
    let health_json: serde_json::Value = health.json().await.expect("health json");
    assert_eq!(
        health_json,
        serde_json::json!({ "ok": true, "service": "cenvy", "db": "ok" })
    );

    // POST /webhook without secret -> 401
    let no_secret = client
        .post(format!("{base_url}/webhook"))
        .body(r#"{"update_id":1}"#)
        .send()
        .await
        .expect("no secret request");
    assert_eq!(no_secret.status(), 401);
    let no_secret_body = no_secret.text().await.expect("body");
    assert!(!no_secret_body.contains(TEST_WEBHOOK_SECRET));

    // POST /webhook with wrong secret -> 401
    let wrong_secret = client
        .post(format!("{base_url}/webhook"))
        .header("X-Telegram-Bot-Api-Secret-Token", "wrong_secret")
        .body(r#"{"update_id":1}"#)
        .send()
        .await
        .expect("wrong secret request");
    assert_eq!(wrong_secret.status(), 401);

    // POST /webhook with duplicate secret headers -> 401
    let dup_secret = client
        .post(format!("{base_url}/webhook"))
        .header("X-Telegram-Bot-Api-Secret-Token", TEST_WEBHOOK_SECRET)
        .header("X-Telegram-Bot-Api-Secret-Token", TEST_WEBHOOK_SECRET)
        .body(r#"{"update_id":1}"#)
        .send()
        .await
        .expect("duplicate secret request");
    assert_eq!(dup_secret.status(), 401);

    // POST /webhook with valid secret + malformed JSON -> 400
    let bad_json = client
        .post(format!("{base_url}/webhook"))
        .header("X-Telegram-Bot-Api-Secret-Token", TEST_WEBHOOK_SECRET)
        .body("{not valid json")
        .send()
        .await
        .expect("bad json request");
    assert_eq!(bad_json.status(), 400);
    let bad_json_val: serde_json::Value = bad_json.json().await.expect("bad json body");
    assert_eq!(bad_json_val["ok"], false);

    // POST /webhook without secret advertising > 1 MiB body -> 401 immediately without reading body (not 413).
    // Sending headers with no body bytes proves the handler authenticates before buffering, and avoids
    // Windows TCP RST races when a server rejects an unread > 1 MiB upload early.
    let unauth_raw_resp = {
        let addr = handle.local_addr;
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            use std::net::TcpStream;
            use std::time::Duration;

            let mut stream = TcpStream::connect(addr).expect("connect for unauth oversized");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
            let req = format!(
                "POST /webhook HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_WEBHOOK_BODY_BYTES + 1
            );
            stream.write_all(req.as_bytes()).expect("write headers");
            stream.flush().expect("flush headers");
            let mut resp = String::new();
            stream.read_to_string(&mut resp).expect("read 401 response");
            resp
        })
        .await
        .expect("spawn_blocking unauth oversized")
    };
    assert!(
        unauth_raw_resp.starts_with("HTTP/1.1 401 "),
        "expected HTTP/1.1 401, got: {unauth_raw_resp}"
    );
    assert!(
        unauth_raw_resp.contains(r#"{"ok":false,"error":"unauthorized"}"#),
        "expected unauthorized JSON body, got: {unauth_raw_resp}"
    );

    // POST /webhook with valid secret + oversized body (> 1 MiB) -> 413 JSON
    let oversized = vec![b' '; MAX_WEBHOOK_BODY_BYTES + 1];
    let too_large = client
        .post(format!("{base_url}/webhook"))
        .header("X-Telegram-Bot-Api-Secret-Token", TEST_WEBHOOK_SECRET)
        .body(oversized)
        .send()
        .await
        .expect("oversized request");
    assert_eq!(too_large.status(), 413);
    let too_large_json: serde_json::Value = too_large.json().await.expect("413 json body");
    assert_eq!(
        too_large_json,
        serde_json::json!({ "ok": false, "error": "payload_too_large" })
    );

    // POST /webhook with valid secret + /start update -> 200 and user persisted + welcome sent
    let start_payload = start_update_json(77, 9001, "Alice", "alice_sg");
    let ok_resp = client
        .post(format!("{base_url}/webhook"))
        .header("X-Telegram-Bot-Api-Secret-Token", TEST_WEBHOOK_SECRET)
        .json(&start_payload)
        .send()
        .await
        .expect("valid webhook request");
    assert_eq!(ok_resp.status(), 200);
    let ok_json: serde_json::Value = ok_resp.json().await.expect("ok json");
    assert_eq!(ok_json, serde_json::json!({ "ok": true }));

    let user = app
        .repo()
        .get_user("9001")
        .await
        .expect("get_user")
        .expect("user exists");
    assert_eq!(user.display_name, "Alice");
    assert_eq!(user.username.as_deref(), Some("alice_sg"));
    {
        let sent = app.api().sent_messages.lock().expect("lock");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].chat_id.as_deref(), Some("9001"));
    }

    // GET /webhook -> 405
    let method_not_allowed = client
        .get(format!("{base_url}/webhook"))
        .send()
        .await
        .expect("get webhook request");
    assert_eq!(method_not_allowed.status(), 405);

    // GET /does-not-exist -> 404
    let not_found = client
        .get(format!("{base_url}/does-not-exist"))
        .send()
        .await
        .expect("not found request");
    assert_eq!(not_found.status(), 404);

    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn start_native_server_with_in_memory_db_runs_migrations_and_shuts_down() {
    let config = RuntimeConfig {
        bot_token: TEST_BOT_TOKEN.to_owned(),
        webhook_secret: TEST_WEBHOOK_SECRET.to_owned(),
        proxy_encryption_key_b64: valid_test_key_b64(),
        bot_username: Some("CenvyBot".to_owned()),
        cron_batch_limit: DEFAULT_CRON_BATCH_LIMIT,
        billing_hour_sgt: DEFAULT_BILLING_HOUR_SGT,
        db_path: ":memory:".to_owned(),
        bind_addr: "127.0.0.1:0".to_owned(),
        // Nothing is due, but no test should ever be able to reach the real one.
        telegram_api_url: "http://127.0.0.1:9".to_owned(),
    };

    let handle = start_native_server(&config, 60)
        .await
        .expect("start_native_server");
    let base_url = format!("http://{}", handle.local_addr);
    let client = reqwest::Client::new();

    let health = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), 200);
    let health_json: serde_json::Value = health.json().await.expect("health json");
    assert_eq!(
        health_json,
        serde_json::json!({ "ok": true, "service": "cenvy", "db": "ok" })
    );

    let unauthorized = client
        .post(format!("{base_url}/webhook"))
        .body(r#"{"update_id":1}"#)
        .send()
        .await
        .expect("unauthorized webhook request");
    assert_eq!(unauthorized.status(), 401);
    let unauth_text = unauthorized.text().await.expect("body");
    assert!(!unauth_text.contains(TEST_BOT_TOKEN));
    assert!(!unauth_text.contains(TEST_WEBHOOK_SECRET));
    assert!(!unauth_text.contains(&config.proxy_encryption_key_b64));

    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn register_bot_commands_sends_every_command() {
    let api = MockTelegramApi::default();
    register_bot_commands(&api)
        .await
        .expect("register commands");

    let expected = default_bot_commands();
    let arr = expected.as_array().expect("commands array");
    assert_eq!(arr.len(), EXPECTED_COMMANDS.len());
    let names: Vec<&str> = arr
        .iter()
        .map(|entry| entry["command"].as_str().expect("command string"))
        .collect();
    assert_eq!(names, EXPECTED_COMMANDS);

    let calls = api.raw_calls.lock().expect("lock");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "setMyCommands");
    assert_eq!(calls[0].1, serde_json::json!({ "commands": expected }));
}

#[tokio::test]
async fn register_webhook_validates_inputs_and_calls_set_webhook() {
    let api = MockTelegramApi::default();

    for bad_url in [
        "http://example.com/webhook",
        "ftp://example.com/webhook",
        "https://",
        "https:///webhook",
        "https://example.com/my webhook",
        "https://exa mple.com/webhook",
        "",
    ] {
        let err = register_webhook(&api, bad_url, TEST_WEBHOOK_SECRET)
            .await
            .expect_err("invalid url rejected");
        assert!(matches!(err, RuntimeError::Config(_)));
        assert!(!err.to_string().contains(TEST_WEBHOOK_SECRET));
    }

    let too_long_secret = "a".repeat(257);
    for bad_secret in [
        "",
        "   ",
        "bad!secret_that_is_long_enough_otherwise",
        "has space_that_is_long_enough_otherwise",
        "short-but-valid-characters",
        too_long_secret.as_str(),
    ] {
        let err = register_webhook(&api, "https://cenvy.example/webhook", bad_secret)
            .await
            .expect_err("invalid secret rejected");
        assert!(matches!(err, RuntimeError::Config(_)));
        if !bad_secret.trim().is_empty() {
            assert!(!err.to_string().contains(bad_secret));
        }
    }

    assert!(api.raw_calls.lock().expect("lock").is_empty());

    register_webhook(&api, "https://cenvy.example/webhook", TEST_WEBHOOK_SECRET)
        .await
        .expect("valid webhook registration");

    let calls = api.raw_calls.lock().expect("lock");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "setWebhook");
    assert_eq!(
        calls[0].1,
        serde_json::json!({
            "url": "https://cenvy.example/webhook",
            "secret_token": TEST_WEBHOOK_SECRET,
            "allowed_updates": ["message", "callback_query", "my_chat_member"]
        })
    );
}

#[tokio::test]
async fn poll_updates_once_processes_batch_and_advances_past_failures() {
    let app = setup_app().await;
    app.api().push_raw_response(Ok(serde_json::json!([
        start_update_json(10, 2001, "Bob", "bob_sg"),
        start_update_json(11, 2002, "Carol", "carol_sg")
    ])));

    let stats = poll_updates_once(&app, 0, 5, TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("first poll");
    assert_eq!(
        stats,
        PollBatchStats {
            updates_received: 2,
            updates_processed: 2,
            updates_failed: 0,
            next_offset: 12,
        }
    );

    assert!(app.repo().get_user("2001").await.expect("get").is_some());
    assert!(app.repo().get_user("2002").await.expect("get").is_some());

    // Fail delivery for user 3001; next_offset must still advance past update 12 and process 13.
    app.api().set_fail_chat_id("3001");
    app.api().push_raw_response(Ok(serde_json::json!([
        start_update_json(12, 3001, "Dan", "dan_sg"),
        start_update_json(13, 3002, "Eve", "eve_sg")
    ])));

    let second = poll_updates_once(&app, stats.next_offset, 5, TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("second poll");
    assert_eq!(
        second,
        PollBatchStats {
            updates_received: 2,
            updates_processed: 1,
            updates_failed: 1,
            next_offset: 14,
        }
    );
    assert!(app.repo().get_user("3002").await.expect("get").is_some());

    let raw_calls = app.api().raw_calls.lock().expect("lock");
    assert_eq!(raw_calls.len(), 2);
    assert_eq!(raw_calls[0].0, "getUpdates");
    assert_eq!(raw_calls[0].1["offset"], 0);
    assert_eq!(raw_calls[1].0, "getUpdates");
    assert_eq!(raw_calls[1].1["offset"], 12);
}

#[tokio::test]
async fn run_polling_loop_deletes_webhook_and_stops_on_shutdown() {
    let app = setup_app().await;
    app.api().push_raw_response(Ok(serde_json::json!(true))); // deleteWebhook
    app.api().push_raw_response(Ok(serde_json::json!([]))); // getUpdates

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let loop_app = Arc::clone(&app);
    let task = tokio::spawn(async move { run_polling_loop(loop_app, 1, 0, shutdown_rx).await });

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let _ = shutdown_tx.send(());
    task.await
        .expect("join polling task")
        .expect("polling loop exits cleanly");

    let raw_calls = app.api().raw_calls.lock().expect("lock");
    assert!(!raw_calls.is_empty());
    assert_eq!(raw_calls[0].0, "deleteWebhook");
    assert_eq!(
        raw_calls[0].1,
        serde_json::json!({ "drop_pending_updates": false })
    );
}

#[tokio::test]
async fn run_polling_loop_cancels_promptly_during_hanging_delete_webhook() {
    use tokio::sync::Notify;

    struct HangingDeleteWebhookApi {
        entered: Arc<Notify>,
    }

    impl TelegramApi for HangingDeleteWebhookApi {
        async fn send_message(
            &self,
            _req: SendMessageRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_photo(
            &self,
            _req: SendPhotoRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_photo_file_id(
            &self,
            _req: SendPhotoFileIdRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_document(
            &self,
            _req: SendDocumentRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn edit_message_text(
            &self,
            _req: EditMessageTextRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn answer_callback_query(
            &self,
            _req: AnswerCallbackQueryRequest,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }
        async fn delete_message(
            &self,
            _chat_id: &str,
            _message_id: i64,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }
        async fn raw_call(
            &self,
            method: &str,
            _payload: &serde_json::Value,
        ) -> Result<serde_json::Value, TelegramApiError> {
            assert_eq!(method, "deleteWebhook");
            self.entered.notify_one();
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    let entered = Arc::new(Notify::new());
    let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&sqlite).await.expect("migrations");
    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let app = Arc::new(RuntimeApp::new(
        CenvyRepository::new(sqlite, cipher),
        HangingDeleteWebhookApi {
            entered: Arc::clone(&entered),
        },
        TEST_WEBHOOK_SECRET,
        "CenvyBot",
        DEFAULT_CRON_BATCH_LIMIT,
        DEFAULT_BILLING_HOUR_SGT,
    ));

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move { run_polling_loop(app, 30, 0, shutdown_rx).await });

    entered.notified().await;
    let _ = shutdown_tx.send(());

    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("shutdown during deleteWebhook must not hang")
        .expect("join polling task")
        .expect("polling loop returns Ok(())");
}

#[tokio::test]
async fn run_polling_loop_cancels_promptly_during_idle_get_updates() {
    use tokio::sync::Notify;

    struct HangingIdlePollApi {
        poll_entered: Arc<Notify>,
    }

    impl TelegramApi for HangingIdlePollApi {
        async fn send_message(
            &self,
            _req: SendMessageRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_photo(
            &self,
            _req: SendPhotoRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_photo_file_id(
            &self,
            _req: SendPhotoFileIdRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_document(
            &self,
            _req: SendDocumentRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn edit_message_text(
            &self,
            _req: EditMessageTextRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn answer_callback_query(
            &self,
            _req: AnswerCallbackQueryRequest,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }
        async fn delete_message(
            &self,
            _chat_id: &str,
            _message_id: i64,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }
        async fn raw_call(
            &self,
            method: &str,
            _payload: &serde_json::Value,
        ) -> Result<serde_json::Value, TelegramApiError> {
            if method == "deleteWebhook" {
                return Ok(serde_json::json!(true));
            }
            assert_eq!(method, "getUpdates");
            self.poll_entered.notify_one();
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    let poll_entered = Arc::new(Notify::new());
    let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&sqlite).await.expect("migrations");
    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let app = Arc::new(RuntimeApp::new(
        CenvyRepository::new(sqlite, cipher),
        HangingIdlePollApi {
            poll_entered: Arc::clone(&poll_entered),
        },
        TEST_WEBHOOK_SECRET,
        "CenvyBot",
        DEFAULT_CRON_BATCH_LIMIT,
        DEFAULT_BILLING_HOUR_SGT,
    ));

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move { run_polling_loop(app, 30, 0, shutdown_rx).await });

    poll_entered.notified().await;
    let _ = shutdown_tx.send(());

    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("shutdown during idle getUpdates must not hang")
        .expect("join polling task")
        .expect("polling loop returns Ok(())");
}

#[tokio::test]
async fn run_polling_loop_cancels_idle_poll_but_finishes_in_flight_update_handler() {
    use tokio::sync::Notify;

    struct SlowHandlerThenHangPollApi {
        handler_started: Arc<Notify>,
        release_handler: Arc<Notify>,
        poll_count: std::sync::atomic::AtomicUsize,
        sent_messages: Mutex<Vec<SendMessageRequest>>,
    }

    impl TelegramApi for SlowHandlerThenHangPollApi {
        async fn send_message(
            &self,
            req: SendMessageRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            self.handler_started.notify_one();
            self.release_handler.notified().await;
            let chat_id = req
                .chat_id
                .as_deref()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            self.sent_messages.lock().expect("lock").push(req);
            Ok(MockTelegramApi::fake_message(chat_id))
        }
        async fn send_photo(
            &self,
            _req: SendPhotoRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_photo_file_id(
            &self,
            _req: SendPhotoFileIdRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_document(
            &self,
            _req: SendDocumentRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn edit_message_text(
            &self,
            _req: EditMessageTextRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn answer_callback_query(
            &self,
            _req: AnswerCallbackQueryRequest,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }
        async fn delete_message(
            &self,
            _chat_id: &str,
            _message_id: i64,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }
        async fn raw_call(
            &self,
            method: &str,
            _payload: &serde_json::Value,
        ) -> Result<serde_json::Value, TelegramApiError> {
            if method == "deleteWebhook" {
                return Ok(serde_json::json!(true));
            }
            let n = self
                .poll_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Ok(serde_json::json!([start_update_json(
                    50, 8888, "Grace", "grace_sg"
                )]))
            } else {
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
    }

    let handler_started = Arc::new(Notify::new());
    let release_handler = Arc::new(Notify::new());
    let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&sqlite).await.expect("migrations");
    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let app = Arc::new(RuntimeApp::new(
        CenvyRepository::new(sqlite, cipher),
        SlowHandlerThenHangPollApi {
            handler_started: Arc::clone(&handler_started),
            release_handler: Arc::clone(&release_handler),
            poll_count: std::sync::atomic::AtomicUsize::new(0),
            sent_messages: Mutex::new(Vec::new()),
        },
        TEST_WEBHOOK_SECRET,
        "CenvyBot",
        DEFAULT_CRON_BATCH_LIMIT,
        DEFAULT_BILLING_HOUR_SGT,
    ));

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let loop_app = Arc::clone(&app);
    let task = tokio::spawn(async move { run_polling_loop(loop_app, 30, 0, shutdown_rx).await });

    // Wait until update 50 is mid-handler inside send_message, then trigger shutdown.
    handler_started.notified().await;
    let _ = shutdown_tx.send(());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !task.is_finished(),
        "in-flight update handler must not be cancelled mid-execution"
    );

    // Let the handler finish; the loop should then exit cleanly without hanging on a second poll.
    release_handler.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("polling loop exits promptly after in-flight update finishes")
        .expect("join polling task")
        .expect("polling loop ok");

    assert_eq!(app.api().sent_messages.lock().expect("lock").len(), 1);
    assert!(
        app.repo()
            .get_user("8888")
            .await
            .expect("get user")
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn run_polling_loop_bounds_stuck_cron_shutdown() {
    use tokio::sync::Notify;

    struct StuckCronOutboxApi {
        cron_stuck: Arc<Notify>,
    }

    impl TelegramApi for StuckCronOutboxApi {
        async fn send_message(
            &self,
            _req: SendMessageRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_photo(
            &self,
            _req: SendPhotoRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_photo_file_id(
            &self,
            _req: SendPhotoFileIdRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn send_document(
            &self,
            _req: SendDocumentRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn edit_message_text(
            &self,
            _req: EditMessageTextRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(MockTelegramApi::fake_message(0))
        }
        async fn answer_callback_query(
            &self,
            _req: AnswerCallbackQueryRequest,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }
        async fn delete_message(
            &self,
            _chat_id: &str,
            _message_id: i64,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }
        async fn raw_call(
            &self,
            method: &str,
            _payload: &serde_json::Value,
        ) -> Result<serde_json::Value, TelegramApiError> {
            match method {
                "deleteWebhook" => Ok(serde_json::json!(true)),
                "getUpdates" => {
                    std::future::pending::<()>().await;
                    unreachable!()
                }
                _ => {
                    // Scheduled outbox drain hits sendMessage and hangs indefinitely.
                    self.cron_stuck.notify_one();
                    std::future::pending::<()>().await;
                    unreachable!()
                }
            }
        }
    }

    let cron_stuck = Arc::new(Notify::new());
    let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&sqlite).await.expect("migrations");
    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let app = Arc::new(RuntimeApp::new(
        CenvyRepository::new(sqlite, cipher),
        StuckCronOutboxApi {
            cron_stuck: Arc::clone(&cron_stuck),
        },
        TEST_WEBHOOK_SECRET,
        "CenvyBot",
        DEFAULT_CRON_BATCH_LIMIT,
        DEFAULT_BILLING_HOUR_SGT,
    ));

    // Seed a due outbox item so the 1s cron tick enters raw_call("sendMessage") and hangs.
    app.repo()
        .enqueue_outbox(
            "obx_stuck",
            "dk_stuck",
            "12345",
            "sendMessage",
            r#"{"chat_id":"12345","text":"stuck"}"#,
            "1970-01-01T00:00:00Z",
        )
        .await
        .expect("enqueue outbox");

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move { run_polling_loop(app, 30, 1, shutdown_rx).await });

    // Wait for cron tick to enter the hanging outbox send, then trigger shutdown.
    tokio::time::timeout(std::time::Duration::from_secs(5), cron_stuck.notified())
        .await
        .expect("cron tick should start within 5s");
    let _ = shutdown_tx.send(());

    // Bounded SHUTDOWN_CRON_TIMEOUT (10s) must abort the stuck cron task rather than hanging forever.
    tokio::time::timeout(std::time::Duration::from_secs(14), task)
        .await
        .expect("run_polling_loop must bound stuck cron shutdown")
        .expect("join polling task")
        .expect("polling loop returns Ok(())");
}

#[tokio::test]
async fn webhook_retry_of_a_handled_update_does_nothing_the_second_time() {
    let app = setup_app().await;
    let body = serde_json::to_vec(&start_update_json(77, 9001, "Alice", "alice_sg")).expect("json");

    for _ in 0..2 {
        let resp = app
            .handle_webhook_verified(&body, TEST_UNIX_2026_04_02_0900_SGT)
            .await;
        assert_eq!(resp.status, 200);
    }

    assert_eq!(app.api().sent_messages.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn webhook_retry_after_a_failed_reply_does_not_repeat_the_update() {
    let app = setup_app().await;
    let body = serde_json::to_vec(&start_update_json(77, 9001, "Alice", "alice_sg")).expect("json");

    // The reply fails after the update's work was done, so Telegram sees a 500 and sends it again.
    app.api().set_fail_chat_id("9001");
    let first = app
        .handle_webhook_verified(&body, TEST_UNIX_2026_04_02_0900_SGT)
        .await;
    assert_eq!(first.status, 500);

    app.api().set_fail_chat_id("nobody");
    let retry = app
        .handle_webhook_verified(&body, TEST_UNIX_2026_04_02_0900_SGT)
        .await;
    assert_eq!(retry.status, 200);
    assert!(app.api().sent_messages.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn polling_restart_does_not_replay_the_last_batch() {
    let app = setup_app().await;
    for _ in 0..2 {
        app.api()
            .push_raw_response(Ok(serde_json::json!([start_update_json(
                10, 2001, "Bob", "bob_sg"
            )])));
        // Offset 0 both times: the process stopped before confirming the first batch.
        let stats = poll_updates_once(&app, 0, 5, TEST_UNIX_2026_04_02_0900_SGT)
            .await
            .expect("poll");
        assert_eq!(stats.next_offset, 11);
    }
    assert_eq!(app.api().sent_messages.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn one_unreadable_update_does_not_block_the_ones_around_it() {
    let app = setup_app().await;
    app.api().push_raw_response(Ok(serde_json::json!([
        start_update_json(10, 2001, "Bob", "bob_sg"),
        { "update_id": 11, "callback_query": { "id": "cq" } },
        "not an object",
        start_update_json(12, 2002, "Carol", "carol_sg"),
        { "update_id": 13, "message": { "chat": "oops" } }
    ])));

    let stats = poll_updates_once(&app, 0, 5, TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("poll");
    assert_eq!(
        stats,
        PollBatchStats {
            updates_received: 5,
            updates_processed: 2,
            updates_failed: 3,
            next_offset: 14,
        }
    );
    assert!(app.repo().get_user("2002").await.expect("get").is_some());
}

#[tokio::test]
async fn webhook_accepts_an_update_it_cannot_read_so_telegram_stops_resending_it() {
    let app = setup_app().await;
    let resp = app
        .handle_webhook_verified(
            br#"{"update_id":11,"callback_query":{"id":"cq"}}"#,
            TEST_UNIX_2026_04_02_0900_SGT,
        )
        .await;
    assert_eq!(resp.status, 200);
}

#[tokio::test]
async fn webhook_work_finishes_even_when_the_connection_drops() {
    let app = setup_app().await;
    app.api()
        .send_delay_ms
        .store(200, std::sync::atomic::Ordering::Relaxed);
    let handle = start_server_with_app(
        Arc::clone(&app),
        NativeServerOptions {
            bind_addr: "127.0.0.1:0".to_owned(),
            cron_interval_secs: 0,
        },
    )
    .await
    .expect("start server");

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");
    // Warm up the client/listener so cold connection setup does not race the 60 ms timeout.
    let health = client
        .get(format!("http://{}/health", handle.local_addr))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), 200);

    let dropped = client
        .post(format!("http://{}/webhook", handle.local_addr))
        .header("X-Telegram-Bot-Api-Secret-Token", TEST_WEBHOOK_SECRET)
        .json(&start_update_json(77, 9001, "Alice", "alice_sg"))
        .timeout(std::time::Duration::from_millis(60))
        .send()
        .await;
    assert!(dropped.is_err(), "the client should give up first");

    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert_eq!(app.api().sent_messages.lock().expect("lock").len(), 1);
    handle.shutdown().await.expect("clean shutdown");
}

fn api_error(status_code: u16) -> TelegramApiError {
    TelegramApiError {
        status_code,
        description: "simulated".to_owned(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    }
}

async fn start_on_any_port(
    app: &Arc<RuntimeApp<SqliteExecutor, MockTelegramApi>>,
    cron_interval_secs: u64,
) -> runtime::NativeServerHandle {
    let options = NativeServerOptions {
        bind_addr: "127.0.0.1:0".to_owned(),
        cron_interval_secs,
    };
    start_server_with_app(Arc::clone(app), options)
        .await
        .expect("start server")
}

#[tokio::test]
async fn what_was_due_while_the_bot_was_off_goes_out_at_once() {
    let app = setup_app().await;
    app.repo()
        .enqueue_outbox("o1", "k1", "5", "sendMessage", "{}", "2026-01-01T00:00:00Z")
        .await
        .expect("queue");
    let handle = start_on_any_port(&app, 900).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle.shutdown().await.expect("clean shutdown");
    let calls = app.api().raw_calls.lock().expect("lock");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].0, "sendMessage");
}

#[tokio::test]
async fn a_half_sent_request_cannot_hold_up_a_shutdown() {
    use tokio::io::AsyncWriteExt as _;
    let app = setup_app().await;
    let handle = start_on_any_port(&app, 0).await;
    let mut stuck = tokio::net::TcpStream::connect(handle.local_addr)
        .await
        .expect("connect");
    stuck
        .write_all(b"POST /webhook HTTP/1.1\r\nHost: x\r\n")
        .await
        .expect("half a request");
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(8), handle.shutdown())
        .await
        .expect("must not wait forever")
        .expect("clean shutdown");
}

#[tokio::test]
async fn webhook_updates_are_handled_one_after_the_other() {
    let app = setup_app().await;
    app.api().send_delay_ms.store(60, SeqCst);
    let handle = start_on_any_port(&app, 0).await;
    let client = reqwest::Client::new();
    let posts: Vec<_> = (0..4)
        .map(|i| {
            let post = client
                .post(format!("http://{}/webhook", handle.local_addr))
                .header("X-Telegram-Bot-Api-Secret-Token", TEST_WEBHOOK_SECRET)
                .json(&start_update_json(80 + i, 9_001 + i, "Alice", "alice_sg"));
            tokio::spawn(post.send())
        })
        .collect();
    for post in posts {
        let response = post.await.expect("join").expect("response");
        assert_eq!(response.status(), 200);
    }
    assert_eq!(app.api().sent_messages.lock().expect("lock").len(), 4);
    assert_eq!(app.api().most_at_once.load(SeqCst), 1);
    handle.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn the_bot_uses_the_name_telegram_knows_it_by() {
    let api = MockTelegramApi::default();
    let me = serde_json::json!({ "id": 1, "username": "RealBot" });
    api.push_raw_response(Ok(me.clone()));
    let name = resolve_bot_username(&api, Some("CenvyBot")).await;
    assert_eq!(name.expect("name"), "RealBot");

    // Offline: the configured name, or a clear error.
    api.push_raw_response(Err(api_error(0)));
    let name = resolve_bot_username(&api, Some("CenvyBot")).await;
    assert_eq!(name.expect("name"), "CenvyBot");
    api.push_raw_response(Err(api_error(0)));
    let err = resolve_bot_username(&api, None).await.expect_err("no name");
    assert!(err.to_string().contains("BOT_USERNAME"), "{err}");

    api.push_raw_response(Err(api_error(401)));
    let err = resolve_bot_username(&api, Some("CenvyBot"))
        .await
        .expect_err("refused");
    assert!(err.to_string().contains("TELEGRAM_BOT_TOKEN"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn a_start_without_internet_waits_for_it() {
    let api = MockTelegramApi::default();
    for _ in 0..40 {
        api.push_raw_response(Err(api_error(0)));
    }
    api.push_raw_response(Ok(serde_json::json!({ "id": 1, "username": "RealBot" })));
    let name = wait_for_bot_username(&api, None).await;
    assert_eq!(name.expect("name"), "RealBot");

    // A wrong token never gets better.
    api.push_raw_response(Err(api_error(401)));
    wait_for_bot_username(&api, None).await.expect_err("token");
}

#[tokio::test]
async fn a_bug_in_one_update_does_not_stop_the_bot() {
    let app = setup_app().await;
    *app.api().panic_chat_id.lock().expect("lock") = Some("2001".to_owned());
    app.api().push_raw_response(Ok(serde_json::json!([
        start_update_json(10, 2001, "Bob", "bob_sg"),
        start_update_json(11, 2002, "Carol", "carol_sg")
    ])));
    let stats = poll_updates_once(&app, 0, 5, TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("poll");
    assert_eq!((stats.updates_processed, stats.updates_failed), (1, 1));
    assert_eq!(stats.next_offset, 12);
}

#[tokio::test]
async fn an_update_the_database_could_not_take_on_comes_again() {
    let app = setup_app().await;
    let batch = serde_json::json!([start_update_json(10, 2001, "Bob", "bob_sg")]);
    let rename = |from: &str, to: &str| format!("ALTER TABLE {from} RENAME TO {to}");
    let exec = app.repo().executor();
    exec.execute(&rename("idempotency_keys", "gone"), &[])
        .await
        .expect("break");
    app.api().push_raw_response(Ok(batch.clone()));
    let stats = poll_updates_once(&app, 5, 5, TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("poll");
    assert_eq!(stats.next_offset, 5, "still waiting at Telegram");

    exec.execute(&rename("gone", "idempotency_keys"), &[])
        .await
        .expect("repair");
    app.api().push_raw_response(Ok(batch));
    let stats = poll_updates_once(&app, 5, 5, TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("poll");
    assert_eq!((stats.updates_processed, stats.next_offset), (1, 11));
}

#[tokio::test]
async fn a_webhook_set_while_polling_is_taken_off_again() {
    let app = setup_app().await;
    app.api().push_raw_response(Ok(serde_json::json!(true)));
    app.api().push_raw_response(Err(api_error(409)));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(run_polling_loop(Arc::clone(&app), 1, 0, shutdown_rx));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = shutdown_tx.send(());
    task.await.expect("join").expect("clean exit");
    let calls = app.api().raw_calls.lock().expect("lock");
    let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(methods, ["deleteWebhook", "getUpdates", "deleteWebhook"]);
}

#[tokio::test]
async fn a_shutdown_does_not_wait_for_the_rest_of_the_batch() {
    let app = setup_app().await;
    app.api().send_delay_ms.store(100, SeqCst);
    app.api().push_raw_response(Ok(serde_json::json!(true)));
    let batch: Vec<_> = (0..20)
        .map(|i| start_update_json(10 + i, 2_001 + i, "Bob", "bob_sg"))
        .collect();
    app.api().push_raw_response(Ok(serde_json::json!(batch)));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(run_polling_loop(Arc::clone(&app), 1, 0, shutdown_rx));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let _ = shutdown_tx.send(());
    task.await.expect("join").expect("clean exit");
    let sent = app.api().sent_messages.lock().expect("lock").len();
    assert!(
        (1..=3).contains(&sent),
        "the one in hand is finished: {sent}"
    );
}

#[tokio::test]
async fn a_wrong_encryption_key_is_refused_at_the_start() {
    let path = std::env::temp_dir().join(format!("cenvy-key-{}.db", std::process::id()));
    let config = |key: u8| RuntimeConfig {
        bot_token: TEST_BOT_TOKEN.to_owned(),
        webhook_secret: TEST_WEBHOOK_SECRET.to_owned(),
        proxy_encryption_key_b64: STANDARD.encode([key; 32]),
        bot_username: None,
        cron_batch_limit: DEFAULT_CRON_BATCH_LIMIT,
        billing_hour_sgt: DEFAULT_BILLING_HOUR_SGT,
        db_path: path.display().to_string(),
        bind_addr: "127.0.0.1:0".to_owned(),
        telegram_api_url: "http://127.0.0.1:9".to_owned(),
    };
    let app = build_native_app(&config(1)).await.expect("first start");
    let proxy = paynow_qr::PayNowProxy::parse("91234567").expect("proxy");
    app.repo()
        .create_plan(&storage::CreatePlanInput {
            id: "pln-1".to_owned(),
            chat_id: "10".to_owned(),
            chat_title: None,
            name: "Music".to_owned(),
            host_user_id: "10".to_owned(),
            proxy,
            total_cents: 1_000,
            cadence: ledger_core::Cadence::Monthly,
            anchor_day: 1,
            rounding_mode: ledger_core::RoundingMode::HostSafeCeil,
            host_participates: true,
            split_seats: None,
            reminder_days: vec![3],
            next_bill_date: ledger_core::CivilDate::new(2027, 2, 1).expect("date"),
            now_iso: "2027-01-01T00:00:00Z".to_owned(),
        })
        .await
        .expect("plan");
    drop(app);

    let refused = build_native_app(&config(2)).await.expect_err("refused");
    assert!(
        refused.to_string().contains("Put the old key back"),
        "{refused}"
    );
    assert!(build_native_app(&config(1)).await.is_ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).expect("file").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "only its owner can read it");
    }
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[tokio::test]
async fn a_lower_update_id_after_a_quiet_week_is_confirmed() {
    let app = setup_app().await;
    let update = start_update_json(300, 2001, "Bob", "bob_sg");
    app.api().push_raw_response(Ok(serde_json::json!([update])));
    let stats = poll_updates_once(&app, 900, 5, TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("poll");
    assert_eq!(stats.next_offset, 301);
}

#[tokio::test(start_paused = true)]
async fn run_polling_loop_backs_off_after_delete_webhook_failure_and_stops_cleanly() {
    let app = setup_app().await;
    // First deleteWebhook fails (transient unreachable), then succeeds, then getUpdates blocks.
    app.api().push_raw_response(Err(TelegramApiError {
        status_code: 0,
        description: "connection refused".to_owned(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    }));
    app.api().push_raw_response(Ok(serde_json::json!(true)));
    app.api().push_raw_response(Ok(serde_json::json!([])));

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let app_clone = Arc::clone(&app);
    let task = tokio::spawn(async move { run_polling_loop(app_clone, 5, 0, shutdown_rx).await });

    // Advance virtual time past the initial 2s retry delay so deleteWebhook retries and succeeds.
    tokio::time::advance(std::time::Duration::from_secs(3)).await;
    tokio::task::yield_now().await;
    let _ = shutdown_tx.send(());

    task.await
        .expect("join polling task")
        .expect("clean shutdown");
}
