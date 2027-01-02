use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use runtime::{
    DEFAULT_BILLING_HOUR_SGT, DEFAULT_CRON_BATCH_LIMIT, MAX_WEBHOOK_BODY_BYTES, RuntimeApp,
    RuntimeConfig, RuntimeError, SystemIdGenerator, constant_time_eq, generate_random_secrets,
    verify_webhook_secret,
};
use storage::{
    CenvyRepository, ProxyCipher, SqlExecutor, SqlRow, SqlStatement, SqlValue, SqliteExecutor,
    StorageError, run_migrations,
};
use telegram_bot::{
    AnswerCallbackQueryRequest, EditMessageTextRequest, IdGenerator, SendDocumentRequest,
    SendMessageRequest, SendPhotoFileIdRequest, SendPhotoRequest, TelegramApi, TelegramApiError,
    TelegramChat, TelegramMessage,
};

const TEST_WEBHOOK_SECRET: &str = "super_secret_webhook_token_12345";
const TEST_BOT_TOKEN: &str = "123456:ABC-DEF-SECRET-BOT-TOKEN";
const TEST_UNIX_2026_04_02_0900_SGT: i64 = 1_775_091_600; // 2026-04-02T01:00:00Z = 09:00 SGT

fn valid_test_key_b64() -> String {
    STANDARD.encode([0x42_u8; 32])
}

struct CountingExecutor<E> {
    inner: E,
    sql_calls: AtomicUsize,
}

impl<E> CountingExecutor<E> {
    fn new(inner: E) -> Self {
        Self {
            inner,
            sql_calls: AtomicUsize::new(0),
        }
    }

    fn reset(&self) {
        self.sql_calls.store(0, Ordering::SeqCst);
    }

    fn count(&self) -> usize {
        self.sql_calls.load(Ordering::SeqCst)
    }
}

impl<E: SqlExecutor> SqlExecutor for CountingExecutor<E> {
    async fn query_all(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StorageError> {
        self.sql_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.query_all(sql, params).await
    }

    async fn query_one(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> Result<Option<SqlRow>, StorageError> {
        self.sql_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.query_one(sql, params).await
    }

    async fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<u64, StorageError> {
        self.sql_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.execute(sql, params).await
    }

    async fn batch(&self, statements: &[SqlStatement]) -> Result<Vec<u64>, StorageError> {
        self.sql_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.batch(statements).await
    }
}

struct FailingExecutor;

impl SqlExecutor for FailingExecutor {
    async fn query_all(
        &self,
        _sql: &str,
        _params: &[SqlValue],
    ) -> Result<Vec<SqlRow>, StorageError> {
        Err(StorageError::Database("simulated db outage".to_owned()))
    }

    async fn query_one(
        &self,
        _sql: &str,
        _params: &[SqlValue],
    ) -> Result<Option<SqlRow>, StorageError> {
        Err(StorageError::Database("simulated db outage".to_owned()))
    }

    async fn execute(&self, _sql: &str, _params: &[SqlValue]) -> Result<u64, StorageError> {
        Err(StorageError::Database("simulated db outage".to_owned()))
    }

    async fn batch(&self, _statements: &[SqlStatement]) -> Result<Vec<u64>, StorageError> {
        Err(StorageError::Database("simulated db outage".to_owned()))
    }
}

struct MockTelegramApi {
    api_calls: AtomicUsize,
    sent_messages: Mutex<Vec<SendMessageRequest>>,
    raw_calls: Mutex<Vec<(String, serde_json::Value)>>,
    forbidden_chat_ids: Mutex<BTreeSet<String>>,
}

impl Default for MockTelegramApi {
    fn default() -> Self {
        Self {
            api_calls: AtomicUsize::new(0),
            sent_messages: Mutex::new(Vec::new()),
            raw_calls: Mutex::new(Vec::new()),
            forbidden_chat_ids: Mutex::new(BTreeSet::new()),
        }
    }
}

impl MockTelegramApi {
    fn call_count(&self) -> usize {
        self.api_calls.load(Ordering::SeqCst)
    }

    fn forbid_chat_id(&self, chat_id: impl Into<String>) {
        self.forbidden_chat_ids
            .lock()
            .expect("lock")
            .insert(chat_id.into());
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
        self.api_calls.fetch_add(1, Ordering::SeqCst);
        let chat_id = req
            .chat_id
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        self.sent_messages.lock().expect("lock").push(req);
        Ok(Self::fake_message(chat_id))
    }

    async fn send_photo(&self, req: SendPhotoRequest) -> Result<TelegramMessage, TelegramApiError> {
        self.api_calls.fetch_add(1, Ordering::SeqCst);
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
        self.api_calls.fetch_add(1, Ordering::SeqCst);
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        Ok(Self::fake_message(chat_id))
    }

    async fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.api_calls.fetch_add(1, Ordering::SeqCst);
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        Ok(Self::fake_message(chat_id))
    }

    async fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.api_calls.fetch_add(1, Ordering::SeqCst);
        let chat_id = req.chat_id.parse::<i64>().unwrap_or(0);
        Ok(Self::fake_message(chat_id))
    }

    async fn answer_callback_query(
        &self,
        _req: AnswerCallbackQueryRequest,
    ) -> Result<(), TelegramApiError> {
        self.api_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn delete_message(
        &self,
        _chat_id: &str,
        _message_id: i64,
    ) -> Result<(), TelegramApiError> {
        self.api_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn raw_call(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, TelegramApiError> {
        self.api_calls.fetch_add(1, Ordering::SeqCst);
        self.raw_calls
            .lock()
            .expect("lock")
            .push((method.to_owned(), payload.clone()));
        let is_forbidden = payload
            .get("chat_id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| self.forbidden_chat_ids.lock().expect("lock").contains(id));
        if is_forbidden {
            return Err(TelegramApiError {
                status_code: 403,
                description: "Forbidden: bot was blocked by the user".to_owned(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        Ok(serde_json::json!({ "ok": true, "message_id": 42 }))
    }
}

async fn setup_app() -> RuntimeApp<CountingExecutor<SqliteExecutor>, MockTelegramApi> {
    let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
    run_migrations(&sqlite).await.expect("migrations");
    let exec = CountingExecutor::new(sqlite);
    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let repo = CenvyRepository::new(exec, cipher);
    RuntimeApp::new(
        repo,
        MockTelegramApi::default(),
        TEST_WEBHOOK_SECRET,
        "CenvyBot",
        DEFAULT_CRON_BATCH_LIMIT,
        DEFAULT_BILLING_HOUR_SGT,
    )
}

#[test]
fn constant_time_eq_and_verify_webhook_secret_cases() {
    assert!(constant_time_eq(b"secret", b"secret"));
    assert!(constant_time_eq(b"", b""));
    assert!(!constant_time_eq(b"secret", b"secreT"));
    assert!(!constant_time_eq(b"secret", b"secret2"));
    assert!(!constant_time_eq(b"secret2", b"secret"));

    assert!(verify_webhook_secret(
        Some(TEST_WEBHOOK_SECRET),
        TEST_WEBHOOK_SECRET
    ));
    assert!(!verify_webhook_secret(
        Some("wrong_secret"),
        TEST_WEBHOOK_SECRET
    ));
    assert!(!verify_webhook_secret(
        Some("super_secret_webhook_token"),
        TEST_WEBHOOK_SECRET
    ));
    assert!(!verify_webhook_secret(None, TEST_WEBHOOK_SECRET));
    assert!(!verify_webhook_secret(Some(""), ""));
    assert!(!verify_webhook_secret(Some("anything"), ""));
}

#[test]
fn runtime_config_from_lookup_clamps_strips_validates_and_redacts_debug() {
    let key_b64 = valid_test_key_b64();
    let mut env = BTreeMap::new();
    env.insert("TELEGRAM_BOT_TOKEN", TEST_BOT_TOKEN.to_owned());
    env.insert("TELEGRAM_WEBHOOK_SECRET", TEST_WEBHOOK_SECRET.to_owned());
    env.insert("PROXY_ENCRYPTION_KEY_B64", key_b64.clone());
    env.insert("BOT_USERNAME", "@  MyCustomBot  ".to_owned());
    env.insert("CRON_BATCH_LIMIT", "99".to_owned());
    env.insert("BILLING_HOUR_SGT", "23".to_owned());
    env.insert("CENVY_DB_PATH", "/data/custom.db".to_owned());
    env.insert("CENVY_BIND_ADDR", "127.0.0.1:9090".to_owned());

    let cfg = RuntimeConfig::from_lookup(|k| env.get(k).cloned()).expect("valid config");
    assert_eq!(cfg.bot_token, TEST_BOT_TOKEN);
    assert_eq!(cfg.webhook_secret, TEST_WEBHOOK_SECRET);
    assert_eq!(cfg.proxy_encryption_key_b64, key_b64);
    assert_eq!(cfg.bot_username.as_deref(), Some("MyCustomBot"));
    assert_eq!(cfg.cron_batch_limit, 25);
    assert_eq!(cfg.billing_hour_sgt, 23);
    assert_eq!(cfg.db_path, "/data/custom.db");
    assert_eq!(cfg.bind_addr, "127.0.0.1:9090");

    let dbg = format!("{cfg:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains(TEST_BOT_TOKEN));
    assert!(!dbg.contains(TEST_WEBHOOK_SECRET));
    assert!(!dbg.contains(&key_b64));

    // Clamp low bound and verify defaults when optionals are omitted.
    env.insert("CRON_BATCH_LIMIT", "0".to_owned());
    env.insert("BOT_USERNAME", "@  ".to_owned());
    let low_cfg = RuntimeConfig::from_lookup(|k| env.get(k).cloned()).expect("low clamp config");
    assert_eq!(low_cfg.cron_batch_limit, 1);
    assert_eq!(low_cfg.bot_username, None);

    // An hour that does not exist is a mistake to point out, not to round.
    for bad_hour in ["24", "42", "-1", "nine"] {
        env.insert("BILLING_HOUR_SGT", bad_hour.to_owned());
        let err = RuntimeConfig::from_lookup(|k| env.get(k).cloned()).expect_err("bad hour");
        assert!(err.to_string().contains("0 to 23"), "{err}");
    }
    env.insert("BILLING_HOUR_SGT", "0".to_owned());

    // Values left as they are in .env.example are not secrets.
    for key in [
        "TELEGRAM_BOT_TOKEN",
        "TELEGRAM_WEBHOOK_SECRET",
        "PROXY_ENCRYPTION_KEY_B64",
    ] {
        let mut env = env.clone();
        env.insert(key, "REPLACE_WITH_SOMETHING".to_owned());
        let err = RuntimeConfig::from_lookup(|k| env.get(k).cloned()).expect_err("placeholder");
        assert!(err.to_string().contains(key), "{err}");
    }

    let mut minimal = BTreeMap::new();
    minimal.insert("TELEGRAM_BOT_TOKEN", TEST_BOT_TOKEN.to_owned());
    minimal.insert("TELEGRAM_WEBHOOK_SECRET", TEST_WEBHOOK_SECRET.to_owned());
    minimal.insert("PROXY_ENCRYPTION_KEY_B64", key_b64.clone());
    let def_cfg = RuntimeConfig::from_lookup(|k| minimal.get(k).cloned()).expect("default config");
    assert_eq!(def_cfg.bot_username, None);
    assert_eq!(def_cfg.telegram_api_url, "https://api.telegram.org");
    assert_eq!(def_cfg.cron_batch_limit, DEFAULT_CRON_BATCH_LIMIT);
    assert_eq!(def_cfg.billing_hour_sgt, DEFAULT_BILLING_HOUR_SGT);
    assert_eq!(def_cfg.db_path, "cenvy.db");
    assert_eq!(def_cfg.bind_addr, "127.0.0.1:8080");

    // Invalid base64 key must fail fast without leaking the secret value.
    let bad_key = "not-valid-base64!!!";
    minimal.insert("PROXY_ENCRYPTION_KEY_B64", bad_key.to_owned());
    let err = RuntimeConfig::from_lookup(|k| minimal.get(k).cloned()).expect_err("bad key");
    assert!(matches!(err, RuntimeError::Config(_)));
    assert!(!err.to_string().contains(bad_key));
    assert!(!format!("{err:?}").contains(bad_key));

    // Wrong key length (16 bytes instead of 32).
    minimal.insert("PROXY_ENCRYPTION_KEY_B64", STANDARD.encode([0x11_u8; 16]));
    assert!(matches!(
        RuntimeConfig::from_lookup(|k| minimal.get(k).cloned()),
        Err(RuntimeError::Config(_))
    ));

    // Missing required variable.
    minimal.remove("TELEGRAM_BOT_TOKEN");
    assert!(matches!(
        RuntimeConfig::from_lookup(|k| minimal.get(k).cloned()),
        Err(RuntimeError::Config(_))
    ));

    // TELEGRAM_API_URL rejects non-loopback plaintext HTTP, userinfo, and query/fragment.
    for bad_url in [
        "http://api.telegram.org",
        "https://user:pass@api.telegram.org",
        "https://api.telegram.org?foo=bar",
        "https://api.telegram.org#frag",
        "ftp://api.telegram.org",
    ] {
        let mut cfg_env = env.clone();
        cfg_env.insert("TELEGRAM_API_URL", bad_url.to_owned());
        assert!(
            matches!(
                RuntimeConfig::from_lookup(|k| cfg_env.get(k).cloned()),
                Err(RuntimeError::Config(_))
            ),
            "expected invalid TELEGRAM_API_URL rejection for {bad_url}"
        );
    }

    // Loopback plaintext HTTP is allowed for local Bot API servers / tests.
    for ok_url in [
        "http://127.0.0.1:8081",
        "http://localhost:8081",
        "http://[::1]:8081",
        "https://bot-api.example.com",
    ] {
        let mut cfg_env = env.clone();
        cfg_env.insert("TELEGRAM_API_URL", ok_url.to_owned());
        assert!(
            RuntimeConfig::from_lookup(|k| cfg_env.get(k).cloned()).is_ok(),
            "expected valid TELEGRAM_API_URL for {ok_url}"
        );
    }

    // Invalid BOT_USERNAME fails fast instead of producing malformed invite links offline.
    for bad_bot in ["bad/name", "has space", "a".repeat(65).as_str()] {
        let mut cfg_env = env.clone();
        cfg_env.insert("BOT_USERNAME", bad_bot.to_owned());
        assert!(
            matches!(
                RuntimeConfig::from_lookup(|k| cfg_env.get(k).cloned()),
                Err(RuntimeError::Config(_))
            ),
            "expected invalid BOT_USERNAME rejection for {bad_bot}"
        );
    }
}

#[test]
fn generate_random_secrets_returns_distinct_valid_secrets_with_redacted_debug() {
    let first = generate_random_secrets().expect("first secrets");
    let second = generate_random_secrets().expect("second secrets");

    assert!(ProxyCipher::from_base64_key(&first.proxy_encryption_key_b64).is_ok());
    assert!(ProxyCipher::from_base64_key(&second.proxy_encryption_key_b64).is_ok());
    assert_eq!(first.webhook_secret_hex.len(), 64);
    assert_eq!(second.webhook_secret_hex.len(), 64);
    assert!(
        first
            .webhook_secret_hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert_ne!(
        first.proxy_encryption_key_b64,
        second.proxy_encryption_key_b64
    );
    assert_ne!(first.webhook_secret_hex, second.webhook_secret_hex);

    let dbg = format!("{first:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains(&first.proxy_encryption_key_b64));
    assert!(!dbg.contains(&first.webhook_secret_hex));
}

#[test]
fn system_id_generator_produces_compact_unique_prefixed_ids() {
    let id_gen = SystemIdGenerator::default();
    let id1 = id_gen.next_id("pln");
    let id2 = id_gen.next_id("pln");

    assert_ne!(id1, id2);
    for id in [&id1, &id2] {
        assert!(id.starts_with("pln_"));
        assert_eq!(
            id.len(),
            20,
            "expected 3-char prefix + '_' + 16 base64url chars: {id}"
        );
        assert!(id.len() <= 24, "id too long: {id}");
        assert!(
            !id.contains(':'),
            "id must not contain callback delimiter: {id}"
        );
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "unexpected char in id: {id}"
        );
    }
}

#[test]
fn system_id_generator_avoids_cold_start_collisions_across_fresh_instances() {
    let mut seen = BTreeSet::new();
    for _ in 0..256 {
        let fresh = SystemIdGenerator::new();
        let id = fresh.next_id("pln");
        assert_eq!(id.len(), 20);
        assert!(
            seen.insert(id.clone()),
            "duplicate id across cold-start generators: {id}"
        );
    }
}

#[tokio::test]
async fn health_returns_200_when_db_ok_and_503_when_db_fails() {
    let healthy_app = setup_app().await;
    let ok_resp = healthy_app.handle_health().await;
    assert_eq!(ok_resp.status, 200);
    assert_eq!(ok_resp.content_type, "application/json");
    assert_eq!(ok_resp.body, r#"{"ok":true,"service":"cenvy","db":"ok"}"#);

    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let failing_repo = CenvyRepository::new(FailingExecutor, cipher);
    let failing_app = RuntimeApp::new(
        failing_repo,
        MockTelegramApi::default(),
        TEST_WEBHOOK_SECRET,
        "CenvyBot",
        DEFAULT_CRON_BATCH_LIMIT,
        DEFAULT_BILLING_HOUR_SGT,
    );
    let err_resp = failing_app.handle_health().await;
    assert_eq!(err_resp.status, 503);
    assert_eq!(err_resp.content_type, "application/json");
    assert_eq!(
        err_resp.body,
        r#"{"ok":false,"service":"cenvy","db":"error"}"#
    );
}

#[tokio::test]
async fn webhook_rejects_unauthorized_oversized_and_malformed_requests_without_side_effects() {
    let app = setup_app().await;
    assert!(!format!("{app:?}").contains(TEST_WEBHOOK_SECRET));
    app.repo().executor().reset();

    let valid_body = br#"{"update_id":1}"#;

    let missing = app
        .handle_webhook(None, valid_body, TEST_UNIX_2026_04_02_0900_SGT)
        .await;
    assert_eq!(missing.status, 401);
    assert_eq!(missing.content_type, "application/json");
    assert_eq!(missing.body, r#"{"ok":false,"error":"unauthorized"}"#);

    let wrong = app
        .handle_webhook(
            Some("wrong_secret"),
            valid_body,
            TEST_UNIX_2026_04_02_0900_SGT,
        )
        .await;
    assert_eq!(wrong.status, 401);

    // 401 takes precedence over 400 when secret is invalid and JSON is malformed.
    let unauth_bad_json = app
        .handle_webhook(
            Some("wrong_secret"),
            b"{not valid json",
            TEST_UNIX_2026_04_02_0900_SGT,
        )
        .await;
    assert_eq!(unauth_bad_json.status, 401);
    assert_eq!(
        unauth_bad_json.body,
        r#"{"ok":false,"error":"unauthorized"}"#
    );

    let oversized = vec![b' '; MAX_WEBHOOK_BODY_BYTES + 1];
    let too_large = app
        .handle_webhook(
            Some(TEST_WEBHOOK_SECRET),
            &oversized,
            TEST_UNIX_2026_04_02_0900_SGT,
        )
        .await;
    assert_eq!(too_large.status, 413);
    assert_eq!(
        too_large.body,
        r#"{"ok":false,"error":"payload_too_large"}"#
    );

    let bad_json = app
        .handle_webhook(
            Some(TEST_WEBHOOK_SECRET),
            b"{not valid json",
            TEST_UNIX_2026_04_02_0900_SGT,
        )
        .await;
    assert_eq!(bad_json.status, 400);
    assert_eq!(bad_json.body, r#"{"ok":false,"error":"invalid_json"}"#);

    assert_eq!(app.api().call_count(), 0);
    assert_eq!(app.repo().executor().count(), 0);
}

#[tokio::test]
async fn webhook_valid_start_dm_upserts_user_and_sends_welcome_reply() {
    let app = setup_app().await;
    let payload = serde_json::json!({
        "update_id": 42,
        "message": {
            "message_id": 7,
            "from": {
                "id": 12345,
                "first_name": "Alice",
                "last_name": "Tan",
                "username": "alicetan"
            },
            "chat": {
                "id": 12345,
                "type": "private",
                "username": "alicetan"
            },
            "text": "/start"
        }
    });
    let body = serde_json::to_vec(&payload).expect("serialize update");

    let resp = app
        .handle_webhook(
            Some(TEST_WEBHOOK_SECRET),
            &body,
            TEST_UNIX_2026_04_02_0900_SGT,
        )
        .await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.content_type, "application/json");
    assert_eq!(resp.body, r#"{"ok":true}"#);

    let user = app
        .repo()
        .get_user("12345")
        .await
        .expect("get_user")
        .expect("user exists");
    assert_eq!(user.display_name, "Alice Tan");
    assert_eq!(user.username.as_deref(), Some("alicetan"));

    assert_eq!(app.api().call_count(), 1);
    let sent = app.api().sent_messages.lock().expect("lock");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].chat_id.as_deref(), Some("12345"));
}

#[tokio::test]
async fn webhook_accepts_exact_max_body_bytes_and_redacts_internal_errors() {
    let app = setup_app().await;
    let mut exact_body = br#"{"update_id":99}"#.to_vec();
    exact_body.resize(MAX_WEBHOOK_BODY_BYTES, b' ');
    assert_eq!(exact_body.len(), MAX_WEBHOOK_BODY_BYTES);

    let ok_resp = app
        .handle_webhook(
            Some(TEST_WEBHOOK_SECRET),
            &exact_body,
            TEST_UNIX_2026_04_02_0900_SGT,
        )
        .await;
    assert_eq!(ok_resp.status, 200);
    assert_eq!(ok_resp.body, r#"{"ok":true}"#);

    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let failing_repo = CenvyRepository::new(FailingExecutor, cipher);
    let failing_app = RuntimeApp::new(
        failing_repo,
        MockTelegramApi::default(),
        TEST_WEBHOOK_SECRET,
        "CenvyBot",
        DEFAULT_CRON_BATCH_LIMIT,
        DEFAULT_BILLING_HOUR_SGT,
    );
    let start_body = serde_json::to_vec(&serde_json::json!({
        "update_id": 100,
        "message": {
            "message_id": 1,
            "from": { "id": 12345, "first_name": "Alice" },
            "chat": { "id": 12345, "type": "private" },
            "text": "/start"
        }
    }))
    .expect("serialize update");
    let err_resp = failing_app
        .handle_webhook(
            Some(TEST_WEBHOOK_SECRET),
            &start_body,
            TEST_UNIX_2026_04_02_0900_SGT,
        )
        .await;
    assert_eq!(err_resp.status, 500);
    assert_eq!(err_resp.content_type, "application/json");
    assert_eq!(err_resp.body, r#"{"ok":false,"error":"internal_error"}"#);
    assert!(!err_resp.body.contains("simulated db outage"));
}

#[tokio::test]
async fn blocking_the_bot_turns_dms_off() {
    let app = setup_app().await;
    let repo = app.repo();
    let now = "2026-04-01T00:00:00Z";
    repo.upsert_user("20", "Alice", None, Some(true), Some(now), now)
        .await
        .expect("user");
    let update = serde_json::from_value(serde_json::json!({
        "update_id": 1,
        "my_chat_member": {
            "chat": { "id": 20, "type": "private" },
            "from": { "id": 20, "first_name": "Alice" },
            "date": 1,
            "old_chat_member": { "status": "member" },
            "new_chat_member": { "status": "kicked" }
        }
    }))
    .expect("update");
    app.handle_update(&update, TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("handled");
    let user = repo.get_user("20").await.expect("user").expect("Alice");
    assert!(!user.dm_enabled);
}

#[tokio::test]
async fn draining_20_messages_writes_each_outcome_once() {
    let app = setup_app().await;
    let due_iso = "2026-04-02T00:00:00Z";

    for i in 0..20 {
        let payload = serde_json::json!({
            "chat_id": format!("1000{i}"),
            "text": format!("Reminder {i}")
        })
        .to_string();
        let inserted = app
            .repo()
            .enqueue_outbox(
                &format!("obx_seed_{i}"),
                &format!("dedupe_{i}"),
                &format!("1000{i}"),
                "sendMessage",
                &payload,
                due_iso,
            )
            .await
            .expect("enqueue outbox");
        assert!(inserted);
    }

    app.repo().executor().reset();

    let stats = app
        .handle_scheduled(TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("handle_scheduled");
    let sql_calls = app.repo().executor().count();
    let api_calls = app.api().call_count();

    assert_eq!(stats.outbox_sent, 20);
    assert_eq!(stats.outbox_retried, 0);
    assert_eq!(stats.outbox_failed, 0);
    assert_eq!(api_calls, 20);
    // One write per message keeps a crash from repeating more than one of them.
    assert!(sql_calls <= api_calls + 6, "{sql_calls} SQL calls");
}

#[tokio::test]
async fn a_tick_over_several_plans_reads_each_plan_once() {
    let app = setup_app().await;
    let cipher = ProxyCipher::from_base64_key(&valid_test_key_b64()).expect("cipher");
    let now_iso = "2026-04-02T01:00:00Z";
    let due_iso = "2026-04-02T00:00:00Z";

    // Seed 2 shared active members and 5 DM users that will return 403 Forbidden.
    for (id, name) in [("1001", "Host"), ("1002", "Member")] {
        app.repo()
            .upsert_user(id, name, None, Some(true), Some(now_iso), now_iso)
            .await
            .expect("upsert shared user");
    }
    for i in 1..=5 {
        let uid = format!("2000{i}");
        app.repo()
            .upsert_user(
                &uid,
                &format!("Blocked {i}"),
                None,
                Some(true),
                Some(now_iso),
                now_iso,
            )
            .await
            .expect("upsert blocked user");
        app.api().forbid_chat_id(&uid);
    }

    // Seed 2 active due plans on 2026-04-02 (no reminders due on day 0).
    for idx in 1..=2 {
        let plan_id = format!("pln_budget_{idx}");
        let chat_id = format!("-100100{idx}");
        let proxy_enc = cipher.encrypt("+6591234567", &chat_id).expect("encrypt");
        app.repo()
            .executor()
            .execute(
                "INSERT INTO plans (
                    id, chat_id, name, host_user_id,
                    paynow_proxy_type, paynow_proxy_enc, paynow_proxy_mask,
                    total_cents, cadence, anchor_day, rounding_mode, host_participates,
                    reminder_days_json, next_bill_date, cycle_count, status, created_at, updated_at
                ) VALUES (?, ?, ?, '1001', 'mobile', ?, '+65 **** 4567', 2000, 'monthly', 2, 'host_safe_ceil', 1, '[3,7]', '2026-04-02', 0, 'active', ?, ?)",
                &[
                    SqlValue::Text(plan_id.clone()),
                    SqlValue::Text(chat_id),
                    SqlValue::Text(format!("Plan {idx}")),
                    SqlValue::Text(proxy_enc),
                    SqlValue::Text(now_iso.to_owned()),
                    SqlValue::Text(now_iso.to_owned()),
                ],
            )
            .await
            .expect("insert due plan");
        for uid in ["1001", "1002"] {
            app.repo()
                .executor()
                .execute(
                    "INSERT INTO plan_members (plan_id, user_id, status, snoozed_until, joined_at, updated_at)
                     VALUES (?, ?, 'active', NULL, ?, ?)",
                    &[
                        SqlValue::Text(plan_id.clone()),
                        SqlValue::Text(uid.to_owned()),
                        SqlValue::Text(now_iso.to_owned()),
                        SqlValue::Text(now_iso.to_owned()),
                    ],
                )
                .await
                .expect("insert plan member");
        }
    }

    // Seed 15 pending outbox messages: 10 normal + 5 DMs returning 403.
    for i in 0..15 {
        let chat_id = if i < 5 {
            format!("2000{}", i + 1)
        } else {
            format!("-100900{i}")
        };
        let payload = serde_json::json!({
            "chat_id": chat_id,
            "text": format!("Pending {i}")
        })
        .to_string();
        app.repo()
            .enqueue_outbox(
                &format!("obx_mp_{i}"),
                &format!("mp_dedupe_{i}"),
                &chat_id,
                "sendMessage",
                &payload,
                due_iso,
            )
            .await
            .expect("enqueue pending outbox");
    }

    app.repo().executor().reset();

    let stats = app
        .handle_scheduled(TEST_UNIX_2026_04_02_0900_SGT)
        .await
        .expect("handle_scheduled");
    let sql_calls = app.repo().executor().count();
    let api_calls = app.api().call_count();

    assert_eq!(stats.cycles_created, 2);
    assert_eq!(stats.outbox_sent, 14);
    assert_eq!(stats.outbox_retried, 0);
    assert_eq!(stats.outbox_failed, 5);
    assert_eq!(api_calls, 19);
    // Each bill is read again when it is sent, so this grows with the messages, not the plans.
    assert!(sql_calls <= 60, "{sql_calls} SQL calls");

    for i in 1..=5 {
        let user = app
            .repo()
            .get_user(&format!("2000{i}"))
            .await
            .expect("get user")
            .expect("user exists");
        assert!(!user.dm_enabled, "expected dm_enabled=false for 2000{i}");
    }
}
