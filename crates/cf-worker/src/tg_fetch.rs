#![forbid(unsafe_code)]

use std::cell::Cell;
use std::fmt;
use std::time::Duration;

use futures_util::future::{Either, select};
use js_sys::Uint8Array;
use serde::Serialize;
use serde::de::DeserializeOwned;
use telegram_bot::{
    AnswerCallbackQueryRequest, EditMessageTextRequest, SendDocumentRequest, SendMessageRequest,
    SendPhotoFileIdRequest, SendPhotoRequest, TelegramApi, TelegramApiError, TelegramMessage,
    parse_telegram_response,
};
use wasm_bindgen::JsValue;
use worker::{
    AbortController, Date, Delay, Fetch, Headers, Method, Request, RequestInit, RequestRedirect,
};

/// Default request timeout covering connect, response headers, and full body read.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);
/// Short timeout for interactive group-presence checks (matches native `LOOKUP_TIMEOUT`).
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// Soft budget per Worker invocation, staying safely under Cloudflare Free Plan's 50-subrequest cap.
const MAX_SUBREQUESTS_PER_TURN: usize = 45;

/// Cloudflare Workers `Fetch`-backed Telegram Bot API client.
pub struct FetchTelegramClient {
    bot_token: String,
    base_url: String,
    subrequests: Cell<usize>,
    rng_fallback_seq: Cell<u64>,
}

impl fmt::Debug for FetchTelegramClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchTelegramClient")
            .field("base_url", &self.base_url)
            .field("bot_token", &"[REDACTED]")
            .finish()
    }
}

impl FetchTelegramClient {
    pub fn new(bot_token: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            bot_token: bot_token.into(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            subrequests: Cell::new(0),
            rng_fallback_seq: Cell::new(1),
        }
    }

    /// Resets the per-invocation subrequest counter at the start of a new serialized request turn.
    pub fn reset_subrequest_budget(&self) {
        self.subrequests.set(0);
    }

    fn endpoint(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.base_url, self.bot_token, method)
    }

    fn redact(&self, text: &str) -> String {
        if self.bot_token.is_empty() || !text.contains(&self.bot_token) {
            text.to_owned()
        } else {
            text.replace(&self.bot_token, "[REDACTED]")
        }
    }

    fn map_fetch_err(&self, err: worker::Error, maybe_sent: bool) -> TelegramApiError {
        let raw = err.to_string();
        let lower = raw.to_ascii_lowercase();
        let is_pre_send = !maybe_sent
            || lower.contains("too many subrequests")
            || lower.contains("subrequest")
            || lower.contains("invalid url")
            || lower.contains("dns")
            || lower.contains("connection refused");
        TelegramApiError {
            status_code: if is_pre_send { 0 } else { 408 },
            description: self.redact(&raw),
            retry_after_sec: None,
            migrate_to_chat_id: None,
        }
    }

    async fn send_bytes<T: DeserializeOwned>(
        &self,
        method: &str,
        content_type: &str,
        body_bytes: &[u8],
        timeout: Duration,
    ) -> Result<T, TelegramApiError> {
        let used = self.subrequests.get();
        if used >= MAX_SUBREQUESTS_PER_TURN {
            return Err(TelegramApiError {
                status_code: 0,
                description: "subrequest budget reached for this Worker invocation".to_owned(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        self.subrequests.set(used + 1);

        let headers = Headers::new();
        headers
            .set("Content-Type", content_type)
            .map_err(|e| self.map_fetch_err(e, false))?;

        let js_bytes = Uint8Array::from(body_bytes);
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual)
            .with_body(Some(JsValue::from(js_bytes)));

        let request = Request::new_with_init(&self.endpoint(method), &init)
            .map_err(|e| self.map_fetch_err(e, false))?;

        let controller = AbortController::default();
        let signal = controller.signal();
        let fetch_fut = async {
            let mut response = Fetch::Request(request).send_with_signal(&signal).await?;
            let status = response.status_code();
            let bytes = response.bytes().await?;
            Ok::<_, worker::Error>((status, bytes))
        };
        let timer = Delay::from(timeout);
        futures_util::pin_mut!(fetch_fut);
        futures_util::pin_mut!(timer);

        let (status, bytes) = match select(fetch_fut, timer).await {
            Either::Left((res, _)) => res.map_err(|e| self.map_fetch_err(e, true))?,
            Either::Right((_, _)) => {
                controller.abort();
                return Err(TelegramApiError {
                    status_code: 408,
                    description: format!(
                        "Telegram {method} request timed out after {}ms",
                        timeout.as_millis()
                    ),
                    retry_after_sec: None,
                    migrate_to_chat_id: None,
                });
            }
        };

        parse_telegram_response(status, &bytes, &self.bot_token)
    }

    async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        body: &B,
    ) -> Result<T, TelegramApiError> {
        self.post_json_with_timeout(method, body, DEFAULT_TIMEOUT)
            .await
    }

    async fn post_json_with_timeout<B: Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        body: &B,
        timeout: Duration,
    ) -> Result<T, TelegramApiError> {
        let bytes = serde_json::to_vec(body).map_err(|e| TelegramApiError {
            status_code: 0,
            description: format!("failed to serialize request JSON: {e}"),
            retry_after_sec: None,
            migrate_to_chat_id: None,
        })?;
        self.send_bytes(method, "application/json", &bytes, timeout)
            .await
    }

    fn next_boundary_bytes(&self) -> [u8; 12] {
        let mut bytes = [0u8; 12];
        if getrandom::getrandom(&mut bytes).is_ok() {
            return bytes;
        }
        let seq = self.rng_fallback_seq.get();
        self.rng_fallback_seq.set(seq.wrapping_add(1));
        let seed = Date::now().as_millis().wrapping_add(seq);
        let a = splitmix64(seed);
        let b = splitmix64(seed.wrapping_add(0x9e37_79b9_7f4a_7c15));
        bytes[..8].copy_from_slice(&a.to_le_bytes());
        bytes[8..].copy_from_slice(&b.to_le_bytes()[..4]);
        bytes
    }
}

impl TelegramApi for FetchTelegramClient {
    async fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.post_json("sendMessage", &req).await
    }

    async fn send_photo(&self, req: SendPhotoRequest) -> Result<TelegramMessage, TelegramApiError> {
        let mut form = MultipartBuilder::new(self.next_boundary_bytes(), req.photo_png.len() + 512);
        form.file("photo", &req.filename, "image/png", &req.photo_png)?;
        if let Some(chat_id) = req.chat_id {
            form.text("chat_id", &chat_id);
        }
        if let Some(caption) = req.caption {
            form.text("caption", &caption);
        }
        if let Some(parse_mode) = req.parse_mode {
            form.text("parse_mode", parse_mode);
        }
        if let Some(topic_id) = req.message_thread_id {
            form.text("message_thread_id", &topic_id.to_string());
        }
        if let Some(reply_markup) = req.reply_markup {
            let json = serde_json::to_string(&reply_markup).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize reply_markup: {e}"),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            })?;
            form.text("reply_markup", &json);
        }
        if let Some(ephemeral) = req.ephemeral {
            let json = serde_json::to_string(&ephemeral).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize ephemeral_message_parameters: {e}"),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            })?;
            form.text("ephemeral_message_parameters", &json);
        }
        let (ct, body) = form.finish();
        self.send_bytes("sendPhoto", &ct, &body, DEFAULT_TIMEOUT)
            .await
    }

    async fn send_photo_file_id(
        &self,
        req: SendPhotoFileIdRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.post_json("sendPhoto", &req).await
    }

    async fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let mut form = MultipartBuilder::new(self.next_boundary_bytes(), req.bytes.len() + 512);
        form.text("chat_id", &req.chat_id);
        form.file("document", &req.filename, &req.mime_type, &req.bytes)?;
        if let Some(caption) = req.caption {
            form.text("caption", &caption);
        }
        if let Some(parse_mode) = req.parse_mode {
            form.text("parse_mode", parse_mode);
        }
        if let Some(topic_id) = req.message_thread_id {
            form.text("message_thread_id", &topic_id.to_string());
        }
        if let Some(ephemeral) = req.ephemeral {
            let json = serde_json::to_string(&ephemeral).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize ephemeral_message_parameters: {e}"),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            })?;
            form.text("ephemeral_message_parameters", &json);
        }
        let (ct, body) = form.finish();
        self.send_bytes("sendDocument", &ct, &body, DEFAULT_TIMEOUT)
            .await
    }

    async fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.post_json("editMessageText", &req).await
    }

    async fn answer_callback_query(
        &self,
        req: AnswerCallbackQueryRequest,
    ) -> Result<(), TelegramApiError> {
        let _: bool = self.post_json("answerCallbackQuery", &req).await?;
        Ok(())
    }

    async fn delete_message(&self, chat_id: &str, message_id: i64) -> Result<(), TelegramApiError> {
        let payload = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
        });
        let _: bool = self.post_json("deleteMessage", &payload).await?;
        Ok(())
    }

    async fn raw_call(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, TelegramApiError> {
        let timeout = match method {
            "getChat" | "getChatMember" => LOOKUP_TIMEOUT,
            _ => DEFAULT_TIMEOUT,
        };
        self.post_json_with_timeout(method, payload, timeout).await
    }
}

pub(crate) fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

struct MultipartBuilder {
    boundary: String,
    body: Vec<u8>,
}

impl MultipartBuilder {
    fn new(bytes: [u8; 12], capacity_hint: usize) -> Self {
        let mut boundary = String::with_capacity(13 + 24);
        boundary.push_str("CenvyBoundary");
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(boundary, "{b:02x}");
        }
        Self {
            boundary,
            body: Vec::with_capacity(capacity_hint),
        }
    }

    fn text(&mut self, name: &str, value: &str) {
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body
            .extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        self.body.extend_from_slice(name.as_bytes());
        self.body.extend_from_slice(b"\"\r\n\r\n");
        self.body.extend_from_slice(value.as_bytes());
        self.body.extend_from_slice(b"\r\n");
    }

    fn file(
        &mut self,
        name: &str,
        filename: &str,
        content_type: &str,
        data: &[u8],
    ) -> Result<(), TelegramApiError> {
        if !content_type.contains('/')
            || content_type
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(TelegramApiError {
                status_code: 0,
                description: format!("invalid MIME type: {content_type}"),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            });
        }
        let mut safe_name: String = filename
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '"' | '\\'))
            .collect();
        if safe_name.is_empty() {
            safe_name.push_str("file");
        }
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body
            .extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        self.body.extend_from_slice(name.as_bytes());
        self.body.extend_from_slice(b"\"; filename=\"");
        self.body.extend_from_slice(safe_name.as_bytes());
        self.body.extend_from_slice(b"\"\r\nContent-Type: ");
        self.body.extend_from_slice(content_type.as_bytes());
        self.body.extend_from_slice(b"\r\n\r\n");
        self.body.extend_from_slice(data);
        self.body.extend_from_slice(b"\r\n");
        Ok(())
    }

    fn finish(mut self) -> (String, Vec<u8>) {
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body.extend_from_slice(b"--\r\n");
        let ct = format!("multipart/form-data; boundary={}", self.boundary);
        (ct, self.body)
    }
}
