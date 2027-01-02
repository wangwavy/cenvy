mod do_sql;
mod migrate;
mod tg_fetch;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_channel::oneshot;
use futures_util::StreamExt as _;
use ledger_core::format_utc_rfc3339;
use storage::{CenvyRepository, ProxyCipher, SqlExecutor, run_migrations};
use telegram_bot::{
    BotContext, IdGenerator, ScheduledTickOptions, TelegramApi, TelegramUpdate,
    handle_telegram_update, run_scheduled_tick,
};
use worker::*;

use crate::do_sql::DoSqlExecutor;
use crate::migrate::{DbSnapshot, import_snapshot};
use crate::tg_fetch::{FetchTelegramClient, splitmix64};

const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;
const MAX_IMPORT_BODY_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_BILLING_HOUR_SGT: u8 = 9;
const DEFAULT_CRON_BATCH_LIMIT: usize = 12;
const MAX_CRON_BATCH_LIMIT: usize = 15;
const DEFAULT_MAX_ATTEMPTS: u32 = 5;
const UPDATE_DEDUPE_TTL_SECS: i64 = 48 * 3_600;
const DO_SINGLETON_NAME: &str = "main";
const SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";
const ADMIN_HEADER: &str = "x-cenvy-admin-token";

#[allow(unsafe_code)]
#[event(fetch)]
pub async fn fetch(mut req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let path = req.path();
    let method = req.method();

    match (method, path.as_str()) {
        (Method::Get, "/health") => forward_to_store(&env, Method::Get, "/health", None).await,
        (Method::Post, "/webhook") => {
            let expected = env
                .secret("TELEGRAM_WEBHOOK_SECRET")
                .map(|s| s.to_string().trim().to_owned())
                .unwrap_or_default();
            let provided = req.headers().get(SECRET_HEADER).ok().flatten();
            if expected.starts_with("REPLACE_WITH_")
                || !verify_secret(provided.as_deref(), &expected)
            {
                return json_response(401, r#"{"ok":false,"error":"unauthorized"}"#);
            }
            let body = match read_body_capped(&mut req, MAX_WEBHOOK_BODY_BYTES).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            forward_to_store(&env, Method::Post, "/webhook", Some(body)).await
        }
        (Method::Post, "/admin/import") => {
            let expected = env
                .secret("ADMIN_MIGRATE_SECRET")
                .map(|s| s.to_string().trim().to_owned())
                .unwrap_or_default();
            if expected.is_empty() || expected.starts_with("REPLACE_WITH_") {
                return json_response(404, r#"{"ok":false,"error":"not_found"}"#);
            }
            let provided = req.headers().get(ADMIN_HEADER).ok().flatten();
            if !verify_secret(provided.as_deref(), &expected) {
                return json_response(401, r#"{"ok":false,"error":"unauthorized"}"#);
            }
            let body = match read_body_capped(&mut req, MAX_IMPORT_BODY_BYTES).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            forward_to_store(&env, Method::Post, "/admin/import", Some(body)).await
        }
        _ => json_response(404, r#"{"ok":false,"error":"not_found"}"#),
    }
}

#[allow(unsafe_code)]
#[event(scheduled)]
pub async fn scheduled(_event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    match forward_to_store(&env, Method::Post, "/scheduled", None).await {
        Ok(mut resp) => {
            let status = resp.status_code();
            let body = resp.text().await.unwrap_or_default();
            if status >= 400 {
                console_error!("[cenvy] scheduled tick returned HTTP {status}: {body}");
            }
        }
        Err(err) => {
            console_error!("[cenvy] scheduled tick dispatch failed: {err}");
        }
    }
}

/// Reads an incoming request body up to `max_bytes` using streaming chunks, rejecting oversized
/// payloads with 413 before buffering them and mapping read errors to JSON 400.
async fn read_body_capped(
    req: &mut Request,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, Result<Response>> {
    if let Ok(Some(len_hdr)) = req.headers().get("content-length")
        && let Ok(declared) = len_hdr.trim().parse::<usize>()
        && declared > max_bytes
    {
        return Err(json_response(
            413,
            r#"{"ok":false,"error":"payload_too_large"}"#,
        ));
    }

    let mut stream = match req.stream() {
        Ok(s) => s,
        Err(_) => return Err(json_response(400, r#"{"ok":false,"error":"invalid_body"}"#)),
    };

    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = match chunk {
            Ok(b) => b,
            Err(_) => return Err(json_response(400, r#"{"ok":false,"error":"invalid_body"}"#)),
        };
        if buf.len().saturating_add(bytes.len()) > max_bytes {
            return Err(json_response(
                413,
                r#"{"ok":false,"error":"payload_too_large"}"#,
            ));
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(buf)
}

async fn forward_to_store(
    env: &Env,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<Response> {
    let namespace = env.durable_object("CENVY_STORE")?;
    let id = namespace.id_from_name(DO_SINGLETON_NAME)?;
    let stub = id.get_stub()?;
    let url = format!("https://cenvy.internal{path}");
    let mut init = RequestInit::new();
    init.with_method(method);
    if let Some(bytes) = body {
        let arr = js_sys::Uint8Array::from(bytes.as_slice());
        init.with_body(Some(wasm_bindgen::JsValue::from(arr)));
    }
    let req = Request::new_with_init(&url, &init)?;
    stub.fetch_with_request(req).await
}

struct StoreDeps {
    repo: CenvyRepository<DoSqlExecutor>,
    api: FetchTelegramClient,
    cipher: ProxyCipher,
    bot_username: String,
    billing_hour_sgt: u8,
    cron_batch_limit: usize,
}

#[allow(unsafe_code)]
#[durable_object(fetch)]
pub struct CenvyStore {
    state: State,
    env: Env,
    migrated: Cell<bool>,
    deps: OnceCell<StoreDeps>,
    turn: AsyncTurnLock,
    ids: WasmIdGenerator,
}

impl DurableObject for CenvyStore {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            migrated: Cell::new(false),
            deps: OnceCell::new(),
            turn: AsyncTurnLock::new(),
            ids: WasmIdGenerator::new(),
        }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        if !self.migrated.get() {
            let exec = DoSqlExecutor::new(self.state.storage());
            if let Err(err) = run_migrations(&exec).await {
                console_error!("[cenvy] migration failed: {err}");
                return json_response(500, r#"{"ok":false,"error":"migration_failed"}"#);
            }
            self.migrated.set(true);
        }

        let path = req.path();
        match (req.method(), path.as_str()) {
            (Method::Get, "/health") => {
                let exec = DoSqlExecutor::new(self.state.storage());
                match exec.query_one("SELECT 1", &[]).await {
                    Ok(_) => json_response(200, r#"{"ok":true,"service":"cenvy","db":"ok"}"#),
                    Err(_) => json_response(503, r#"{"ok":false,"service":"cenvy","db":"error"}"#),
                }
            }
            (Method::Post, "/webhook") => {
                let body = match read_body_capped(&mut req, MAX_WEBHOOK_BODY_BYTES).await {
                    Ok(b) => b,
                    Err(resp) => return resp,
                };
                let _guard = self.turn.acquire().await;
                self.handle_webhook(&body).await
            }
            (Method::Post, "/scheduled") => {
                let _guard = self.turn.acquire().await;
                self.handle_scheduled().await
            }
            (Method::Post, "/admin/import") => {
                let body = match read_body_capped(&mut req, MAX_IMPORT_BODY_BYTES).await {
                    Ok(b) => b,
                    Err(resp) => return resp,
                };
                let _guard = self.turn.acquire().await;
                let deps = match self.ensure_deps(false).await {
                    Ok(d) => d,
                    Err(msg) => {
                        console_error!("[cenvy] config error: {msg}");
                        return json_response(500, r#"{"ok":false,"error":"config_error"}"#);
                    }
                };
                match serde_json::from_slice::<DbSnapshot>(&body) {
                    Ok(snapshot) => {
                        match import_snapshot(
                            deps.repo.executor().storage(),
                            &deps.cipher,
                            &snapshot,
                        ) {
                            Ok(summary) => Response::from_json(&summary),
                            Err(err) => {
                                console_error!("[cenvy] snapshot import failed: {err}");
                                json_response(400, r#"{"ok":false,"error":"import_failed"}"#)
                            }
                        }
                    }
                    Err(_) => json_response(400, r#"{"ok":false,"error":"invalid_json"}"#),
                }
            }
            _ => json_response(404, r#"{"ok":false,"error":"not_found"}"#),
        }
    }
}

impl CenvyStore {
    async fn ensure_deps(&self, check_key: bool) -> std::result::Result<&StoreDeps, String> {
        if let Some(deps) = self.deps.get() {
            deps.api.reset_subrequest_budget();
            return Ok(deps);
        }

        let bot_token = self
            .env
            .secret("TELEGRAM_BOT_TOKEN")
            .map(|v| v.to_string().trim().to_owned())
            .map_err(|_| "TELEGRAM_BOT_TOKEN is not set".to_owned())?;
        if bot_token.is_empty() || bot_token.starts_with("REPLACE_WITH_") {
            return Err("TELEGRAM_BOT_TOKEN is empty or placeholder".to_owned());
        }

        let key_b64 = self
            .env
            .secret("PROXY_ENCRYPTION_KEY_B64")
            .map(|v| v.to_string().trim().to_owned())
            .map_err(|_| "PROXY_ENCRYPTION_KEY_B64 is not set".to_owned())?;
        if key_b64.is_empty() || key_b64.starts_with("REPLACE_WITH_") {
            return Err("PROXY_ENCRYPTION_KEY_B64 is empty or placeholder".to_owned());
        }
        let cipher = ProxyCipher::from_base64_key(&key_b64)
            .map_err(|e| format!("invalid PROXY_ENCRYPTION_KEY_B64: {e}"))?;

        let api_url = self
            .env
            .var("TELEGRAM_API_URL")
            .map(|v| v.to_string().trim().to_owned())
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "https://api.telegram.org".to_owned());
        validate_telegram_api_url(&api_url)?;

        let billing_hour_sgt = self
            .env
            .var("BILLING_HOUR_SGT")
            .ok()
            .and_then(|v| v.to_string().trim().parse::<u8>().ok())
            .unwrap_or(DEFAULT_BILLING_HOUR_SGT)
            .min(23);
        let cron_batch_limit = self
            .env
            .var("CRON_BATCH_LIMIT")
            .ok()
            .and_then(|v| v.to_string().trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_CRON_BATCH_LIMIT)
            .clamp(1, MAX_CRON_BATCH_LIMIT);

        let api = FetchTelegramClient::new(bot_token, api_url);
        let repo = CenvyRepository::new(DoSqlExecutor::new(self.state.storage()), cipher.clone());

        if check_key {
            repo.check_encryption_key()
                .await
                .map_err(|e| format!("encryption key check failed: {e}"))?;
        }

        let mut bot_username = self
            .env
            .var("BOT_USERNAME")
            .or_else(|_| self.env.secret("BOT_USERNAME"))
            .map(|v| v.to_string().trim().trim_start_matches('@').to_owned())
            .unwrap_or_default();
        if bot_username.is_empty()
            && let Ok(me) = api.raw_call("getMe", &serde_json::json!({})).await
            && let Some(u) = me.get("username").and_then(|v| v.as_str())
        {
            let trimmed = u.trim().trim_start_matches('@');
            if is_valid_bot_username(trimmed) {
                bot_username = trimmed.to_owned();
            }
        }
        if !bot_username.is_empty() && !is_valid_bot_username(&bot_username) {
            return Err("invalid BOT_USERNAME".to_owned());
        }

        api.reset_subrequest_budget();
        let _ = self.deps.set(StoreDeps {
            repo,
            api,
            cipher,
            bot_username,
            billing_hour_sgt,
            cron_batch_limit,
        });
        Ok(self.deps.get().expect("just initialized"))
    }

    async fn handle_webhook(&self, body: &[u8]) -> Result<Response> {
        let update = match serde_json::from_slice::<TelegramUpdate>(body) {
            Ok(update) => update,
            Err(_) => {
                if serde_json::from_slice::<serde_json::Value>(body).is_ok() {
                    console_log!("[cenvy] skipped webhook update with unexpected shape");
                    return json_response(200, r#"{"ok":true}"#);
                }
                return json_response(400, r#"{"ok":false,"error":"invalid_json"}"#);
            }
        };

        if update.message.is_none()
            && update.callback_query.is_none()
            && update.my_chat_member.is_none()
        {
            return json_response(200, r#"{"ok":true}"#);
        }

        let deps = match self.ensure_deps(true).await {
            Ok(d) => d,
            Err(msg) => {
                console_error!("[cenvy] config error: {msg}");
                return json_response(500, r#"{"ok":false,"error":"config_error"}"#);
            }
        };
        let now_unix_secs = (Date::now().as_millis() / 1_000) as i64;
        let now_iso = format_utc_rfc3339(now_unix_secs);

        let first_delivery = match deps
            .repo
            .claim_idempotency_key(
                &format!("upd:{}", update.update_id),
                &format_utc_rfc3339(now_unix_secs.saturating_add(UPDATE_DEDUPE_TTL_SECS)),
                &now_iso,
            )
            .await
        {
            Ok(claimed) => claimed,
            Err(err) => {
                console_error!("[cenvy] idempotency claim failed: {err}");
                return json_response(500, r#"{"ok":false,"error":"internal_error"}"#);
            }
        };
        if !first_delivery {
            return json_response(200, r#"{"ok":true}"#);
        }

        let ctx = BotContext {
            topic: None,
            repo: &deps.repo,
            api: &deps.api,
            ids: &self.ids,
            bot_username: &deps.bot_username,
            now_unix_secs,
            now_iso: &now_iso,
        };

        match handle_telegram_update(&update, &ctx).await {
            Ok(()) => json_response(200, r#"{"ok":true}"#),
            Err(err) => {
                console_error!(
                    "[cenvy] failed to handle webhook update {}: {err}",
                    update.update_id
                );
                json_response(500, r#"{"ok":false,"error":"internal_error"}"#)
            }
        }
    }

    async fn handle_scheduled(&self) -> Result<Response> {
        let deps = match self.ensure_deps(true).await {
            Ok(d) => d,
            Err(msg) => {
                console_error!("[cenvy] config error: {msg}");
                return json_response(500, r#"{"ok":false,"error":"config_error"}"#);
            }
        };
        let now_unix_secs = (Date::now().as_millis() / 1_000) as i64;
        let now_iso = format_utc_rfc3339(now_unix_secs);
        let ctx = BotContext {
            topic: None,
            repo: &deps.repo,
            api: &deps.api,
            ids: &self.ids,
            bot_username: &deps.bot_username,
            now_unix_secs,
            now_iso: &now_iso,
        };

        match run_scheduled_tick(
            &ctx,
            ScheduledTickOptions {
                billing_hour_sgt: deps.billing_hour_sgt,
                max_batch: deps.cron_batch_limit,
                max_attempts: DEFAULT_MAX_ATTEMPTS,
            },
        )
        .await
        {
            Ok(stats) => {
                console_log!(
                    "[cenvy] cron tick ok: bills={}, reminders={}, outbox_sent={}, outbox_failed={}",
                    stats.cycles_created,
                    stats.reminders_enqueued,
                    stats.outbox_sent,
                    stats.outbox_failed
                );
                json_response(200, r#"{"ok":true}"#)
            }
            Err(err) => {
                console_error!("[cenvy] scheduled tick failed: {err}");
                json_response(500, r#"{"ok":false,"error":"internal_error"}"#)
            }
        }
    }
}

/// FIFO async mutex for single-threaded WASM Durable Objects, serializing turns across `fetch` awaits.
struct AsyncTurnLock {
    state: RefCell<TurnState>,
}

struct TurnState {
    locked: bool,
    waiters: VecDeque<oneshot::Sender<()>>,
}

struct TurnGuard<'a>(&'a AsyncTurnLock);

impl AsyncTurnLock {
    fn new() -> Self {
        Self {
            state: RefCell::new(TurnState {
                locked: false,
                waiters: VecDeque::new(),
            }),
        }
    }

    async fn acquire(&self) -> TurnGuard<'_> {
        let rx = {
            let mut st = self.state.borrow_mut();
            if !st.locked {
                st.locked = true;
                return TurnGuard(self);
            }
            let (tx, rx) = oneshot::channel();
            st.waiters.push_back(tx);
            rx
        };
        let _ = rx.await;
        TurnGuard(self)
    }

    fn release(&self) {
        let mut st = self.state.borrow_mut();
        while let Some(waiter) = st.waiters.pop_front() {
            if waiter.send(()).is_ok() {
                return;
            }
        }
        st.locked = false;
    }
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct WasmIdGenerator {
    fallback_seq: Cell<u64>,
}

impl WasmIdGenerator {
    fn new() -> Self {
        Self {
            fallback_seq: Cell::new(1),
        }
    }
}

impl IdGenerator for WasmIdGenerator {
    fn next_id(&self, prefix: &str) -> String {
        let mut bytes = [0u8; 12];
        if getrandom::getrandom(&mut bytes).is_err() {
            let seq = self.fallback_seq.get();
            self.fallback_seq.set(seq.wrapping_add(1));
            let seed = Date::now().as_millis().wrapping_add(seq);
            let a = splitmix64(seed);
            let b = splitmix64(seed.wrapping_add(0x9e37_79b9_7f4a_7c15));
            bytes[..8].copy_from_slice(&a.to_le_bytes());
            bytes[8..].copy_from_slice(&b.to_le_bytes()[..4]);
        }
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        let mut out = String::with_capacity(prefix.len() + 1 + encoded.len());
        out.push_str(prefix);
        out.push('_');
        out.push_str(&encoded);
        out
    }
}

fn is_valid_bot_username(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn validate_telegram_api_url(url: &str) -> std::result::Result<(), String> {
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#'))
    {
        return Err("invalid TELEGRAM_API_URL: forbidden character".to_owned());
    }
    let (is_http, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (false, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (true, rest)
    } else {
        return Err("invalid TELEGRAM_API_URL: must start with https://".to_owned());
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid TELEGRAM_API_URL: missing host or contains userinfo".to_owned());
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = bracketed.split_once(']') else {
            return Err("invalid TELEGRAM_API_URL: malformed IPv6 host".to_owned());
        };
        if !tail.is_empty() && !tail.starts_with(':') {
            return Err("invalid TELEGRAM_API_URL: malformed port".to_owned());
        }
        ipv6
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err("invalid TELEGRAM_API_URL: missing host".to_owned());
    }
    if is_http && !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return Err(
            "invalid TELEGRAM_API_URL: plaintext http:// allowed only for loopback".to_owned(),
        );
    }
    Ok(())
}

fn verify_secret(provided: Option<&str>, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let Some(provided) = provided else {
        return false;
    };
    let a = provided.as_bytes();
    let b = expected.as_bytes();
    let max_len = a.len().max(b.len());
    let mut diff: usize = a.len() ^ b.len();
    for i in 0..max_len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(av ^ bv);
    }
    core::hint::black_box(diff) == 0
}

fn json_response(status: u16, body: &str) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", "application/json")?;
    Ok(Response::ok(body)?
        .with_status(status)
        .with_headers(headers))
}
