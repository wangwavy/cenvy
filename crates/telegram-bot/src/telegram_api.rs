use std::error::Error;
use std::fmt;
use std::future::Future;
#[cfg(feature = "reqwest-client")]
use std::time::Duration;

use serde::{Deserialize, Serialize};
use storage::{MaybeSend, MaybeSync};

/// Error returned by Telegram Bot API operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramApiError {
    pub status_code: u16,
    pub description: String,
    pub retry_after_sec: Option<u64>,
    /// Set when the group was upgraded to a supergroup, which gives it this new chat ID.
    pub migrate_to_chat_id: Option<i64>,
}

impl TelegramApiError {
    /// Returns `true` when Telegram responded with HTTP/API error 429 Too Many Requests.
    pub fn is_rate_limited(&self) -> bool {
        self.status_code == 429
    }

    /// Returns `true` when the request was sent but no usable answer came back, so Telegram may or
    /// may not have acted on it. Gateways answer 502 and 504 when they lose track of a request.
    pub fn is_delivery_unknown(&self) -> bool {
        matches!(self.status_code, 408 | 502 | 504)
    }

    /// Returns `true` when the connection never opened, so nothing was sent.
    pub fn is_unreachable(&self) -> bool {
        self.status_code == 0
    }

    /// Returns `true` when the same request may well work later: the network, a rate limit, or
    /// Telegram itself was the problem.
    pub fn is_temporary(&self) -> bool {
        self.is_unreachable()
            || self.is_delivery_unknown()
            || self.is_rate_limited()
            || self.status_code >= 500
    }

    /// Returns `true` when Telegram responded with HTTP/API error 403 Forbidden.
    pub fn is_forbidden(&self) -> bool {
        self.status_code == 403
    }

    /// Returns `true` when a private message can't reach this person: they blocked the bot, closed
    /// their account, or never started a chat with it.
    pub fn is_person_gone(&self) -> bool {
        self.is_forbidden() || self.is_refused_for(&["chat not found"])
    }

    /// Returns `true` when the forum topic a message was meant for was deleted or closed.
    pub fn is_topic_gone(&self) -> bool {
        self.is_refused_for(&["thread not found", "topic_closed", "topic_deleted"])
    }

    /// Returns whether Telegram refused a request (400) for one of `reasons`, in lower case.
    pub(crate) fn is_refused_for(&self, reasons: &[&str]) -> bool {
        let text = self.description.to_ascii_lowercase();
        self.status_code == 400 && reasons.iter().any(|reason| text.contains(reason))
    }
}

/// The sender Telegram shows for an admin who posts as the group.
pub(crate) const ANONYMOUS_ADMIN_ID: i64 = 1_087_968_824;
/// The sender Telegram shows for someone who posts as a channel.
const CHANNEL_SENDER_ID: i64 = 136_817_688;
/// The sender Telegram shows for posts that a linked channel forwards to its group.
const LINKED_CHANNEL_ID: i64 = 777_000;

/// Returns whether a user ID only stands in for somebody Telegram doesn't name.
pub(crate) fn is_stand_in(user_id: i64) -> bool {
    [ANONYMOUS_ADMIN_ID, CHANNEL_SENDER_ID, LINKED_CHANNEL_ID].contains(&user_id)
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
    /// The bot was added to or removed from a group, or someone blocked or unblocked it.
    #[serde(default)]
    pub my_chat_member: Option<ChatMemberUpdated>,
}

/// A change in someone's place in a chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMemberUpdated {
    pub chat: TelegramChat,
    pub new_chat_member: ChatMember,
}

/// Someone's place in a chat, as `getChatMember` and [`ChatMemberUpdated`] report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMember {
    pub status: String,
    /// Only sent for the status `restricted`.
    #[serde(default)]
    pub is_member: Option<bool>,
}

impl ChatMember {
    /// Returns whether this person is in the chat. `None` for a status this program does not know.
    pub fn is_in_chat(&self) -> Option<bool> {
        match self.status.as_str() {
            "creator" | "administrator" | "member" => Some(true),
            "restricted" => self.is_member,
            "left" | "kicked" => Some(false),
            _ => None,
        }
    }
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
    /// Service message sent when this group becomes a supergroup with a new chat ID.
    #[serde(default)]
    pub migrate_to_chat_id: Option<i64>,
    /// A file sent as it is, e.g. a screenshot without compression.
    #[serde(default)]
    pub document: Option<TelegramDocument>,
    /// Somebody's contact card. Only whether there is one matters.
    #[serde(default)]
    pub contact: Option<serde_json::Value>,
    /// The forum topic this message is in, or in an ordinary group the thread of replies.
    #[serde(default)]
    pub message_thread_id: Option<i64>,
    #[serde(default)]
    pub is_topic_message: bool,
    /// Service message: these people joined or were added to the group.
    #[serde(default)]
    pub new_chat_members: Vec<TelegramUser>,
    /// Service message: this person left the group or was removed from it.
    #[serde(default)]
    pub left_chat_member: Option<TelegramUser>,
}

impl TelegramMessage {
    /// Returns the forum topic this message is in.
    pub fn topic_id(&self) -> Option<i64> {
        self.message_thread_id.filter(|_| self.is_topic_message)
    }

    /// Returns who wrote the message this one replies to, if Telegram says who that is.
    ///
    /// In a forum topic, Telegram marks a message that replies to nobody as a reply to the message
    /// that opened the topic, whose ID is the topic's own. That one is ignored.
    pub fn replied_user(&self) -> Option<&TelegramUser> {
        self.reply_to_message
            .as_deref()
            .filter(|replied| Some(replied.message_id) != self.message_thread_id)
            .and_then(|replied| replied.from.as_ref())
            .filter(|user| !is_stand_in(user.id))
    }
}

/// A file attached to a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramDocument {
    pub file_id: String,
    #[serde(default)]
    pub mime_type: Option<String>,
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
    /// The forum topic to post in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_thread_id: Option<i64>,
}

impl SendMessageRequest {
    /// An HTML message without a link preview.
    pub fn html(chat_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            chat_id: Some(chat_id.into()),
            text: text.into(),
            parse_mode: Some("HTML"),
            link_preview_options: Some(LinkPreviewOptions::disabled()),
            ..Self::default()
        }
    }
}

/// Request payload for Telegram `sendPhoto` (supports ephemeral Bot API 10.5 delivery).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SendPhotoRequest {
    pub chat_id: Option<String>,
    pub photo_png: Vec<u8>,
    pub filename: String,
    pub caption: Option<String>,
    pub parse_mode: Option<&'static str>,
    pub reply_markup: Option<ReplyMarkup>,
    pub ephemeral: Option<EphemeralMessageParameters>,
    pub message_thread_id: Option<i64>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_thread_id: Option<i64>,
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
    pub message_thread_id: Option<i64>,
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

/// What the bot asks of Telegram, so that tests can answer instead.
pub trait TelegramApi: MaybeSend + MaybeSync {
    /// Sends a text message.
    fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + MaybeSend;

    /// Sends a PNG photo (optionally as an ephemeral private message).
    fn send_photo(
        &self,
        req: SendPhotoRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + MaybeSend;

    /// Sends a photo referencing an existing Telegram `file_id`.
    fn send_photo_file_id(
        &self,
        req: SendPhotoFileIdRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + MaybeSend;

    /// Sends an arbitrary document file (e.g., CSV ledger export).
    fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + MaybeSend;

    /// Edits the text and optional inline keyboard of an existing message.
    fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> impl Future<Output = Result<TelegramMessage, TelegramApiError>> + MaybeSend;

    /// Acknowledges an inline button callback query.
    fn answer_callback_query(
        &self,
        req: AnswerCallbackQueryRequest,
    ) -> impl Future<Output = Result<(), TelegramApiError>> + MaybeSend;

    /// Deletes a message in a chat (best-effort privacy hygiene for entered proxies).
    fn delete_message(
        &self,
        chat_id: &str,
        message_id: i64,
    ) -> impl Future<Output = Result<(), TelegramApiError>> + MaybeSend;

    /// Calls an arbitrary Telegram Bot API JSON method with a raw JSON payload.
    fn raw_call(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> impl Future<Output = Result<serde_json::Value, TelegramApiError>> + MaybeSend;
}

#[derive(Debug, Deserialize)]
struct TelegramEnvelope<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<u16>,
    description: Option<String>,
    parameters: Option<TelegramResponseParameters>,
}

#[derive(Debug, Deserialize)]
struct TelegramResponseParameters {
    retry_after: Option<u64>,
    migrate_to_chat_id: Option<i64>,
}

fn redact_token(text: String, bot_token: &str) -> String {
    if bot_token.is_empty() || !text.contains(bot_token) {
        text
    } else {
        text.replace(bot_token, "[REDACTED]")
    }
}

/// Parses a Telegram Bot API HTTP response body into `T`, redacting `bot_token` from errors.
pub fn parse_telegram_response<T: serde::de::DeserializeOwned>(
    http_status: u16,
    bytes: &[u8],
    bot_token: &str,
) -> Result<T, TelegramApiError> {
    let response_ok = (200..300).contains(&http_status);
    let env: TelegramEnvelope<T> = serde_json::from_slice(bytes).map_err(|e| TelegramApiError {
        // It went through, but the answer is unreadable.
        status_code: if response_ok { 408 } else { http_status },
        description: redact_token(format!("invalid Telegram JSON response: {e}"), bot_token),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    })?;

    if env.ok {
        env.result.ok_or_else(|| TelegramApiError {
            status_code: 408,
            description: "Telegram response ok=true without result".to_string(),
            retry_after_sec: None,
            migrate_to_chat_id: None,
        })
    } else {
        let description = env
            .description
            .map(|d| redact_token(d, bot_token))
            .unwrap_or_else(|| format!("Telegram API error (HTTP {http_status})"));
        Err(TelegramApiError {
            status_code: env.error_code.unwrap_or(http_status),
            description,
            retry_after_sec: env.parameters.as_ref().and_then(|p| p.retry_after),
            migrate_to_chat_id: env.parameters.and_then(|p| p.migrate_to_chat_id),
        })
    }
}

/// `reqwest`-backed Telegram Bot API 10.5 HTTP client.
#[cfg(feature = "reqwest-client")]
#[derive(Clone)]
pub struct ReqwestTelegramClient {
    client: reqwest::Client,
    bot_token: String,
    base_url: String,
}

#[cfg(feature = "reqwest-client")]
impl fmt::Debug for ReqwestTelegramClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReqwestTelegramClient")
            .field("base_url", &self.base_url)
            .field("bot_token", &"[REDACTED]")
            .finish()
    }
}

/// How long to wait when asking Telegram about a person.
#[cfg(feature = "reqwest-client")]
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(feature = "reqwest-client")]
impl ReqwestTelegramClient {
    /// Creates a client pointing at `https://api.telegram.org`.
    pub fn new(bot_token: impl Into<String>) -> Self {
        Self::with_base_url(bot_token, "https://api.telegram.org")
    }

    /// Creates a client pointing at a custom Bot API base URL (useful for local testing).
    pub fn with_base_url(bot_token: impl Into<String>, base_url: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            // The token is part of every address, so it must not travel on to another one.
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("a client with no certificates or proxies of its own always builds");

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
        redact_token(text.to_owned(), &self.bot_token)
    }

    fn map_reqwest_err(&self, err: reqwest::Error) -> TelegramApiError {
        // A connection that never opened is a plain failure (0). Anything later is 408, because the
        // request may have been acted on before the answer was lost.
        let fallback = if err.is_connect() { 0 } else { 408 };
        let status = err.status().map_or(fallback, |s| s.as_u16());
        let msg = self.redact(&err.without_url().to_string());
        TelegramApiError {
            status_code: status,
            description: msg,
            retry_after_sec: None,
            migrate_to_chat_id: None,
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
        parse_telegram_response(http_status, &bytes, &self.bot_token)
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

#[cfg(feature = "reqwest-client")]
fn raw_call_timeout(method: &str, payload: &serde_json::Value) -> Option<Duration> {
    match method {
        "getUpdates" => payload
            .get("timeout")
            .and_then(serde_json::Value::as_u64)
            .map(|t| Duration::from_secs(t.saturating_add(15).clamp(15, 120))),
        // Somebody is waiting for the screen that needs this, and it can do without.
        "getChat" | "getChatMember" => Some(LOOKUP_TIMEOUT),
        _ => None,
    }
}

#[cfg(feature = "reqwest-client")]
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
                migrate_to_chat_id: None,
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
        if let Some(topic_id) = req.message_thread_id {
            form = form.text("message_thread_id", topic_id.to_string());
        }
        if let Some(reply_markup) = req.reply_markup {
            let json = serde_json::to_string(&reply_markup).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize reply_markup: {e}"),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            })?;
            form = form.text("reply_markup", json);
        }
        if let Some(ephemeral) = req.ephemeral {
            let json = serde_json::to_string(&ephemeral).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize ephemeral_message_parameters: {e}"),
                retry_after_sec: None,
                migrate_to_chat_id: None,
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
                migrate_to_chat_id: None,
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
        if let Some(topic_id) = req.message_thread_id {
            form = form.text("message_thread_id", topic_id.to_string());
        }
        if let Some(ephemeral) = req.ephemeral {
            let json = serde_json::to_string(&ephemeral).map_err(|e| TelegramApiError {
                status_code: 0,
                description: format!("failed to serialize ephemeral_message_parameters: {e}"),
                retry_after_sec: None,
                migrate_to_chat_id: None,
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

#[cfg(test)]
mod parse_response_tests {
    use super::*;

    #[test]
    fn redacts_bot_token_in_api_and_json_parse_errors() {
        let secret = "123456:SUPER-SECRET";
        let api_err = parse_telegram_response::<bool>(
            400,
            br#"{"ok":false,"error_code":400,"description":"bad https://api.telegram.org/bot123456:SUPER-SECRET/x"}"#,
            secret,
        )
        .expect_err("api error");
        assert_eq!(api_err.status_code, 400);
        assert!(!api_err.description.contains(secret));
        assert!(api_err.description.contains("[REDACTED]"));

        // serde_json embeds the offending string value when a type mismatches.
        let json_err = parse_telegram_response::<bool>(
            200,
            br#"{"ok":true,"result":"leaked-123456:SUPER-SECRET-value"}"#,
            secret,
        )
        .expect_err("json parse error");
        assert_eq!(json_err.status_code, 408);
        assert!(!json_err.description.contains(secret));
        assert!(json_err.description.contains("[REDACTED]"));
    }

    #[test]
    fn handles_missing_result_parameters_empty_token_and_non_2xx_invalid_json() {
        let missing = parse_telegram_response::<bool>(200, br#"{"ok":true}"#, "")
            .expect_err("missing result");
        assert_eq!(missing.status_code, 408);

        let limited = parse_telegram_response::<bool>(
            429,
            br#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":12,"migrate_to_chat_id":-10099}}"#,
            "",
        )
        .expect_err("rate limit");
        assert_eq!(limited.status_code, 429);
        assert_eq!(limited.retry_after_sec, Some(12));
        assert_eq!(limited.migrate_to_chat_id, Some(-10099));

        let bad_gw = parse_telegram_response::<bool>(502, b"<html>bad gateway</html>", "tok")
            .expect_err("502");
        assert_eq!(bad_gw.status_code, 502);
        assert!(bad_gw.is_delivery_unknown());
    }
}

#[cfg(all(test, feature = "reqwest-client"))]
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
            raw_call_timeout("getChatMember", &serde_json::json!({})),
            Some(LOOKUP_TIMEOUT)
        );
        assert_eq!(
            raw_call_timeout("sendMessage", &serde_json::json!({ "timeout": 30 })),
            None
        );
    }

    #[tokio::test]
    async fn a_lost_answer_is_told_apart_from_a_failed_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            use std::io::Read as _;
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.read(&mut [0_u8; 1_024]);
            // Dropping the stream closes the connection without an answer.
        });
        let client = ReqwestTelegramClient::with_base_url("t", format!("http://{addr}"));
        let lost = client.raw_call("sendMessage", &serde_json::json!({})).await;
        assert!(lost.expect_err("no answer").is_delivery_unknown());
        server.join().expect("server");

        // Nothing listens on the port any more.
        let refused = client.raw_call("sendMessage", &serde_json::json!({})).await;
        assert!(!refused.expect_err("refused").is_delivery_unknown());
    }

    /// Answers one request with `response` and returns what was asked.
    fn answer_once(response: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0_u8; 4_096];
            let len = stream.read(&mut buf).expect("request");
            let _ = stream.write_all(response.as_bytes());
            String::from_utf8_lossy(&buf[..len]).into_owned()
        });
        (url, server)
    }

    #[tokio::test]
    async fn an_unusable_answer_counts_as_maybe_delivered() {
        for (response, is_unknown) in [
            (
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 4\r\n\r\noops",
                true,
            ),
            (
                "HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n",
                true,
            ),
            ("HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n<html>", true),
            (
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                false,
            ),
            (
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 50\r\n\r\n{\"ok\":false,\"error_code\":400,\"description\":\"nope\"}",
                false,
            ),
        ] {
            let (url, server) = answer_once(response);
            let client = ReqwestTelegramClient::with_base_url("t", url);
            let err = client
                .raw_call("sendMessage", &serde_json::json!({}))
                .await
                .expect_err(response);
            assert_eq!(err.is_delivery_unknown(), is_unknown, "{response}: {err}");
            server.join().expect("server");
        }
    }

    #[tokio::test]
    async fn the_token_never_follows_a_redirect() {
        let (elsewhere, _) = answer_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: {elsewhere}/botSECRET/x\r\nContent-Length: 0\r\n\r\n"
        );
        let (url, server) = answer_once(Box::leak(redirect.into_boxed_str()));
        let client = ReqwestTelegramClient::with_base_url("SECRET", url);
        let err = client
            .raw_call("sendMessage", &serde_json::json!({}))
            .await
            .expect_err("not followed");
        assert_eq!(err.status_code, 302);
        assert!(!err.to_string().contains("SECRET"));
        server.join().expect("server");
    }
}
