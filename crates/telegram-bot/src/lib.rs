#![forbid(unsafe_code)]

pub mod callbacks;
pub mod formatting;
pub mod telegram_api;
pub mod vision;

pub use callbacks::{CallbackAction, decode_callback, encode_callback};
pub use formatting::{
    MemberBalanceDisplay, PlanStatusSummary, ReminderMember, escape_html, format_billing_card,
    format_reminder_text, format_sgd, format_status_text, parse_sgd_to_cents,
};
#[cfg(feature = "http-client")]
pub use telegram_api::ReqwestTelegramClient;
pub use telegram_api::{
    AnswerCallbackQueryRequest, EditMessageTextRequest, EphemeralMessageParameters, ForceReply,
    InlineKeyboardButton, InlineKeyboardMarkup, ReplyMarkup, SendDocumentRequest,
    SendMessageRequest, SendPhotoRequest, TelegramApi, TelegramApiError, TelegramCallbackQuery,
    TelegramChat, TelegramMessage, TelegramPhotoSize, TelegramUpdate, TelegramUser,
};
pub use vision::{ReceiptVisionProvider, VisionError};
