use std::error::Error;
use std::fmt;
use std::future::Future;
#[cfg(feature = "http-client")]
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Error returned by Telegram Bot API operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramApiError {
    pub status_code: u16,
    pub description: String,
    pub retry_after_sec: Option<u64>,
}

impl TelegramApiError {
    /// Returns `true` when Telegram responded with HTTP/API error 429 Too Many Requests.
    pub fn is_rate_limited(&self) -> bool {
        self.status_code == 429
    }

    /// Returns `true` when Telegram responded with HTTP/API error 403 Forbidden.
    pub fn is_forbidden(&self) -> bool {
        self.status_code == 403
    }
}

impl fmt::Display for TelegramApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.retry_after_sec {
            Some(secs) => write!(
                f,
                "telegram API error {}: {} (retry after {}s)",
                self.status_code, self.description, secs
            ),
            None => write!(
                f,
                "telegram API error {}: {}",
                self.status_code, self.description
            ),
        }
    }
}

impl Error for TelegramApiError {}

/// Incoming Telegram Bot API update payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramUpdate {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
    #[serde(default)]
    pub callback_query: Option<TelegramCallbackQuery>,
}

/// Telegram message object (Bot API 10.5 subset).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramMessage {
    #[serde(default)]
    pub message_id: i64,
    #[serde(default)]
    pub ephemeral_message_id: Option<i64>,
    #[serde(default)]
    pub from: Option<TelegramUser>,
    pub chat: TelegramChat,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub photo: Vec<TelegramPhotoSize>,
    #[serde(default)]
    pub reply_to_message: Option<Box<TelegramMessage>>,
    #[serde(default)]
    pub entities: Vec<TelegramMessageEntity>,
    #[serde(default)]
    pub users_shared: Option<UsersShared>,
}

/// Telegram message entity (e.g., `bot_command`, `mention`, `text_mention`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramMessageEntity {
    #[serde(rename = "type")]
    pub entity_type: String,
    pub offset: usize,
    pub length: usize,
    #[serde(default)]
    pub user: Option<TelegramUser>,
}

/// Payload delivered when a user selects one or more contacts via a `request_users` keyboard button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsersShared {
    pub request_id: i32,
    #[serde(default)]
    pub users: Vec<SharedUser>,
}

/// Individual user entry inside [`UsersShared`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedUser {
    pub user_id: i64,
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

impl SharedUser {
    /// Returns the user's trimmed full display name (`first_name` + optional `last_name`),
    /// falling back to `@username` or `User {user_id}`.
    pub fn display_name(&self) -> String {
        let first = self.first_name.as_deref().map(str::trim).unwrap_or("");
        match self
            .last_name
            .as_deref()
            .map(str::trim)
            .filter(|last| !last.is_empty())
        {
            Some(last) if !first.is_empty() => format!("{first} {last}"),
            Some(last) => last.to_string(),
            None if !first.is_empty() => first.to_string(),
            None => self
                .username
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(|u| format!("@{u}"))
                .unwrap_or_else(|| format!("User {}", self.user_id)),
        }
    }
}

/// Telegram chat metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramChat {
    pub id: i64,
    #[serde(rename = "type")]
    pub chat_type: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

/// Telegram user metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramUser {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    pub first_name: String,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

impl TelegramUser {
    /// Returns the user's trimmed full display name (`first_name` + optional `last_name`).
    pub fn display_name(&self) -> String {
        let first = self.first_name.trim();
        match self
            .last_name
            .as_deref()
            .map(str::trim)
            .filter(|last| !last.is_empty())
        {
            Some(last) if !first.is_empty() => format!("{first} {last}"),
            Some(last) => last.to_string(),
            None if !first.is_empty() => first.to_string(),
            None => self
                .username
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(|u| format!("@{u}"))
                .unwrap_or_else(|| format!("User {}", self.id)),
        }
    }
}

/// Telegram photo size entry attached to a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramPhotoSize {
    pub file_id: String,
    pub file_unique_id: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub file_size: Option<u64>,
}

/// Incoming callback query from an inline keyboard button tap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramCallbackQuery {
    pub id: String,
    pub from: TelegramUser,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
    #[serde(default)]
    pub data: Option<String>,
}

/// Bot API 10.2–10.5 ephemeral message delivery parameters for private-in-group responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EphemeralMessageParameters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiver_user_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_query_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace_callback_query_message: Option<bool>,
}

/// Bot API 7.11+ button payload that copies text to the user's clipboard on tap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyTextButton {
    pub text: String,
}

/// Single button in an inline keyboard row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineKeyboardButton {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy_text: Option<CopyTextButton>,
}

impl InlineKeyboardButton {
    /// Creates a button that emits `callback_data` when tapped.
    pub fn callback(text: impl Into<String>, callback_data: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            callback_data: Some(callback_data.into()),
            url: None,
            copy_text: None,
        }
    }

    /// Creates a button that opens an HTTP/Telegram deep-link `url` when tapped.
    pub fn url(text: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            callback_data: None,
            url: Some(url.into()),
            copy_text: None,
        }
    }

    /// Creates a Bot API 7.11+ button that copies `text_to_copy` to the user's clipboard on tap.
    pub fn copy_text(label: impl Into<String>, text_to_copy: impl Into<String>) -> Self {
        Self {
            text: label.into(),
            callback_data: None,
            url: None,
            copy_text: Some(CopyTextButton {
                text: text_to_copy.into(),
            }),
        }
    }
}

/// Percent-encodes a UTF-8 string as an RFC 3986 URL query component (leaving `A-Za-z0-9-_.~` unescaped).
pub fn percent_encode_url_component(input: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Builds a native Telegram share URL (`https://t.me/share/url?url=...&text=...`).
pub fn telegram_share_url(url: &str, text: &str) -> String {
    format!(
        "https://t.me/share/url?url={}&text={}",
        percent_encode_url_component(url),
        percent_encode_url_component(text),
    )
}

/// Inline keyboard markup attached to a Telegram message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct InlineKeyboardMarkup {
    pub inline_keyboard: Vec<Vec<InlineKeyboardButton>>,
}

/// Criteria for a reply keyboard button that opens Telegram's native user picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardButtonRequestUsers {
    pub request_id: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_is_bot: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_quantity: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_name: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_username: Option<bool>,
}

/// Single button in a custom reply keyboard row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardButton {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_users: Option<KeyboardButtonRequestUsers>,
}

/// Custom reply keyboard markup attached to a Telegram message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReplyKeyboardMarkup {
    pub keyboard: Vec<Vec<KeyboardButton>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resize_keyboard: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub one_time_keyboard: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selective: Option<bool>,
}

/// Instructs Telegram clients to remove an active custom reply keyboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyKeyboardRemove {
    pub remove_keyboard: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selective: Option<bool>,
}

/// Force-reply prompt markup for Privacy-Mode-ON guided input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForceReply {
    pub force_reply: bool,
    #[serde(default)]
    pub selective: bool,
}

/// Supported Telegram `reply_markup` variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReplyMarkup {
    InlineKeyboard(InlineKeyboardMarkup),
    ReplyKeyboard(ReplyKeyboardMarkup),
    ReplyKeyboardRemove(ReplyKeyboardRemove),
    ForceReply(ForceReply),
}

/// Bot API 7.0+ link preview configuration for `sendMessage` and `editMessageText`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPreviewOptions {
    pub is_disabled: bool,
}

impl LinkPreviewOptions {
    /// Returns options that disable automatic link preview cards.
    pub const fn disabled() -> Self {
        Self { is_disabled: true }
    }
}

/// Request payload for Telegram `sendMessage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct SendMessageRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<ReplyMarkup>,
    #[serde(
        rename = "ephemeral_message_parameters",
        skip_serializing_if = "Option::is_none"
    )]
    pub ephemeral: Option<EphemeralMessageParameters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_preview_options: Option<LinkPreviewOptions>,
}

/// Request payload for Telegram `sendPhoto` (supports ephemeral Bot API 10.5 delivery).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendPhotoRequest {
    pub chat_id: Option<String>,
    pub photo_png: Vec<u8>,
    pub filename: String,
    pub caption: Option<String>,
    pub parse_mode: Option<&'static str>,
    pub reply_markup: Option<ReplyMarkup>,
    pub ephemeral: Option<EphemeralMessageParameters>,
}

/// Request payload for Telegram `sendPhoto` referencing an existing Telegram `file_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct SendPhotoFileIdRequest {
    pub chat_id: String,
    #[serde(rename = "photo")]
    pub photo_file_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<ReplyMarkup>,
}

/// Request payload for Telegram `sendDocument`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SendDocumentRequest {
    pub chat_id: String,
    pub bytes: Vec<u8>,
    pub filename: String,
    pub mime_type: String,
    pub caption: Option<String>,
    pub parse_mode: Option<&'static str>,
    pub ephemeral: Option<EphemeralMessageParameters>,
}

/// Request payload for Telegram `editMessageText`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct EditMessageTextRequest {
    pub chat_id: String,
    pub message_id: i64,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<InlineKeyboardMarkup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_preview_options: Option<LinkPreviewOptions>,
}

/// Request payload for Telegram `answerCallbackQuery`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct AnswerCallbackQueryRequest {
    pub callback_query_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_alert: Option<bool>,
}

/// Transport-agnostic Telegram Bot API 10.5 client trait.
#[cfg(not(target_arch = "wasm32"))]
pub trait TelegramApi: Send + Sync {
    /// Sends a text message.
    fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + Send;

    /// Sends a PNG photo (optionally as an ephemeral private message).
    fn send_photo(
        &self,
        req: SendPhotoRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + Send;

    /// Sends a photo referencing an existing Telegram `file_id`.
    fn send_photo_file_id(
        &self,
        req: SendPhotoFileIdRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + Send;

    /// Sends an arbitrary document file (e.g., CSV ledger export).
    fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + Send;

    /// Edits the text and optional inline keyboard of an existing message.
    fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + Send;

    /// Acknowledges an inline button callback query.
    fn answer_callback_query(
        &self,
        req: AnswerCallbackQueryRequest,
    ) -> impl Future<Output = Result<(), TelegramApiError>> + Send;

    /// Deletes a message in a chat (best-effort privacy hygiene for entered proxies).
    fn delete_message(
        &self,
        chat_id: &str,
        message_id: i64,
    ) -> impl Future<Output = Result<(), TelegramApiError>> + Send;

    /// Calls an arbitrary Telegram Bot API JSON method with a raw JSON payload.
    fn raw_call(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> impl Future<Output = Result<serde_json::Value, TelegramApiError>> + Send;
}

/// Transport-agnostic Telegram Bot API 10.5 client trait (`wasm32` single-threaded variant).
#[cfg(target_arch = "wasm32")]
pub trait TelegramApi {
    /// Sends a text message.
    fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>>;

    /// Sends a PNG photo (optionally as an ephemeral private message).
    fn send_photo(
        &self,
        req: SendPhotoRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>>;

    /// Sends a photo referencing an existing Telegram `file_id`.
    fn send_photo_file_id(
        &self,
        req: SendPhotoFileIdRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>>;

    /// Sends an arbitrary document file (e.g., CSV ledger export).
    fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>>;

    /// Edits the text and optional inline keyboard of an existing message.
    fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>>;

    /// Acknowledges an inline button callback query.
    fn answer_callback_query(
        &self,
        req: AnswerCallbackQueryRequest,
    ) -> impl Future<Output = Result<(), TelegramApiError>>;

    /// Deletes a message in a chat (best-effort privacy hygiene for entered proxies).
    fn delete_message(
        &self,
        chat_id: &str,
        message_id: i64,
    ) -> impl Future<Output = Result<(), TelegramApiError>>;

    /// Calls an arbitrary Telegram Bot API JSON method with a raw JSON payload.
    fn raw_call(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> impl Future<Output = Result<serde_json::Value, TelegramApiError>>;
}

/// `reqwest`-backed Telegram Bot API 10.5 HTTP client.
#[cfg(feature = "http-client")]
#[derive(Clone)]
pub struct ReqwestTelegramClient {
    client: reqwest::Client,
    bot_token: String,
    base_url: String,
}

#[cfg(feature = "http-client")]
impl fmt::Debug for ReqwestTelegramClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReqwestTelegramClient")
            .field("base_url", &self.base_url)
            .field("bot_token", &"[REDACTED]")
            .finish()
    }
}

#[cfg(feature = "http-client")]
#[derive(Debug, Deserialize)]
struct TelegramEnvelope<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<u16>,
    description: Option<String>,
    parameters: Option<TelegramResponseParameters>,
}

#[cfg(feature = "http-client")]
#[derive(Debug, Deserialize)]
struct TelegramResponseParameters {
    retry_after: Option<u64>,
}

#[cfg(feature = "http-client")]
impl ReqwestTelegramClient {
    /// Creates a client pointing at `https://api.telegram.org`.
    pub fn new(bot_token: impl Into<String>) -> Self {
        Self::with_base_url(bot_token, "https://api.telegram.org")
    }

    /// Creates a client pointing at a custom Bot API base URL (useful for local testing).
    pub fn with_base_url(bot_token: impl Into<String>, base_url: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            client,
            bot_token: bot_token.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }

    fn endpoint(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.base_url, self.bot_token, method)
    }

    fn redact(&self, text: &str) -> String {
        if self.bot_token.is_empty() {
            text.to_string()
        } else {
            text.replace(&self.bot_token, "[REDACTED]")
        }
    }

    fn map_reqwest_err(&self, err: reqwest::Error) -> TelegramApiError {
        let status = err.status().map(|s| s.as_u16()).unwrap_or(0);
        let msg = self.redact(&err.without_url().to_string());
        TelegramApiError {
            status_code: status,
            description: msg,
            retry_after_sec: None,
        }
    }

    async fn parse_response<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, TelegramApiError> {
        let http_status = response.status().as_u16();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| self.map_reqwest_err(e))?;

        let env: TelegramEnvelope<T> =
            serde_json::from_slice(&bytes).map_err(|e| TelegramApiError {
                status_code: http_status,
                description: format!("invalid Telegram JSON response: {e}"),
                retry_after_sec: None,
            })?;

        if env.ok {
            env.result.ok_or_else(|| TelegramApiError {
                status_code: http_status,
                description: "Telegram response ok=true without result".to_string(),
                retry_after_sec: None,
            })
        } else {
            Err(TelegramApiError {
                status_code: env.error_code.unwrap_or(http_status),
                description: env
                    .description
                    .map(|d| self.redact(&d))
                    .unwrap_or_else(|| format!("Telegram API error (HTTP {http_status})")),
                retry_after_sec: env.parameters.and_then(|p| p.retry_after),
            })
        }
    }

    async fn post_json<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        body: &B,
    ) -> Result<T, TelegramApiError> {
        self.post_json_with_timeout(method, body, None).await
    }

    async fn post_json_with_timeout<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        body: &B,
        timeout: Option<Duration>,
    ) -> Result<T, TelegramApiError> {
        let mut req = self.client.post(self.endpoint(method)).json(body);
        if let Some(duration) = timeout {
            req = req.timeout(duration);
        }
        let response = req.send().await.map_err(|e| self.map_reqwest_err(e))?;
        self.parse_response(response).await
    }
}

#[cfg(feature = "http-client")]
fn raw_call_timeout(method: &str, payload: &serde_json::Value) -> Option<Duration> {
    if method == "getUpdates" {
        payload
            .get("timeout")
            .and_then(serde_json::Value::as_u64)
            .map(|t| Duration::from_secs(t.saturating_add(15).clamp(15, 120)))
    } else {
        None
    }
}

#[cfg(feature = "http-client")]
impl TelegramApi for ReqwestTelegramClient {
    async fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.post_json("sendMessage", &req).await
    }

    async fn send_photo(&self, req: SendPhotoRequest) -> Result<TelegramMessage, TelegramApiError> {
        let part = reqwest::multipart::Part::bytes(req.photo_png)
            .file_name(req.filename)
            .mime_str("image/png")
            .map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("invalid PNG mime type: {e}"),
                retry_after_sec: None,
            })?;

        let mut form = reqwest::multipart::Form::new().part("photo", part);
        if let Some(chat_id) = req.chat_id {
            form = form.text("chat_id", chat_id);
        }
        if let Some(caption) = req.caption {
            form = form.text("caption", caption);
        }
        if let Some(parse_mode) = req.parse_mode {
            form = form.text("parse_mode", parse_mode);
        }
        if let Some(reply_markup) = req.reply_markup {
            let json = serde_json::to_string(&reply_markup).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize reply_markup: {e}"),
                retry_after_sec: None,
            })?;
            form = form.text("reply_markup", json);
        }
        if let Some(ephemeral) = req.ephemeral {
            let json = serde_json::to_string(&ephemeral).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize ephemeral_message_parameters: {e}"),
                retry_after_sec: None,
            })?;
            form = form.text("ephemeral_message_parameters", json);
        }

        let response = self
            .client
            .post(self.endpoint("sendPhoto"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| self.map_reqwest_err(e))?;
        self.parse_response(response).await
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
        let part = reqwest::multipart::Part::bytes(req.bytes)
            .file_name(req.filename)
            .mime_str(&req.mime_type)
            .map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("invalid document mime type: {e}"),
                retry_after_sec: None,
            })?;

        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", req.chat_id)
            .part("document", part);

        if let Some(caption) = req.caption {
            form = form.text("caption", caption);
        }
        if let Some(parse_mode) = req.parse_mode {
            form = form.text("parse_mode", parse_mode);
        }
        if let Some(ephemeral) = req.ephemeral {
            let json = serde_json::to_string(&ephemeral).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize ephemeral_message_parameters: {e}"),
                retry_after_sec: None,
            })?;
            form = form.text("ephemeral_message_parameters", json);
        }

        let response = self
            .client
            .post(self.endpoint("sendDocument"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| self.map_reqwest_err(e))?;
        self.parse_response(response).await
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
        let timeout = raw_call_timeout(method, payload);
        self.post_json_with_timeout(method, payload, timeout).await
    }
}

#[cfg(all(test, feature = "http-client"))]
mod tests {
    use super::*;

    #[test]
    fn raw_call_timeout_extends_get_updates_and_clamps() {
        assert_eq!(
            raw_call_timeout("getUpdates", &serde_json::json!({ "timeout": 30 })),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            raw_call_timeout("getUpdates", &serde_json::json!({ "timeout": 0 })),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            raw_call_timeout("getUpdates", &serde_json::json!({ "timeout": 500 })),
            Some(Duration::from_secs(120))
        );
        assert_eq!(raw_call_timeout("getUpdates", &serde_json::json!({})), None);
        assert_eq!(
            raw_call_timeout("sendMessage", &serde_json::json!({ "timeout": 30 })),
            None
        );
    }
}
