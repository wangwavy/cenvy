#![forbid(unsafe_code)]

pub mod callbacks;
pub mod callbacks_handler;
pub mod commands;
pub mod context;
pub mod edit_flow;
pub mod formatting;
pub mod members;
pub mod proof_flow;
pub mod router;
pub mod scheduler;
pub mod setup_flow;
pub mod telegram_api;
pub mod vision;

pub use callbacks::{CallbackAction, decode_callback, encode_callback};
pub use callbacks_handler::{build_paynow_reference, handle_callback_query};
pub use commands::{handle_command, parse_command};
pub use context::{BotContext, BotError, IdGenerator};
pub use formatting::{
    MemberBalanceDisplay, PlanStatusSummary, ReminderMember, escape_html, format_billing_card,
    format_reminder_text, format_sgd, format_sgt_timestamp_from_iso, format_status_text,
    parse_sgd_to_cents,
};
pub use router::handle_telegram_update;
pub use scheduler::{ScheduledTickOptions, TickStats, run_scheduled_tick};
pub use setup_flow::{
    SETUP_SESSION_TTL_SECS, handle_edit_callback, handle_setup_callback, handle_setup_text_reply,
    setup_session_key, start_new_plan_flow,
};
#[cfg(feature = "http-client")]
pub use telegram_api::ReqwestTelegramClient;
pub use telegram_api::{
    AnswerCallbackQueryRequest, CopyTextButton, EditMessageTextRequest, EphemeralMessageParameters,
    ForceReply, InlineKeyboardButton, InlineKeyboardMarkup, KeyboardButton,
    KeyboardButtonRequestUsers, LinkPreviewOptions, ReplyKeyboardMarkup, ReplyKeyboardRemove,
    ReplyMarkup, SendDocumentRequest, SendMessageRequest, SendPhotoFileIdRequest, SendPhotoRequest,
    SharedUser, TelegramApi, TelegramApiError, TelegramCallbackQuery, TelegramChat,
    TelegramMessage, TelegramMessageEntity, TelegramPhotoSize, TelegramUpdate, TelegramUser,
    UsersShared, percent_encode_url_component, telegram_share_url,
};
pub use vision::{ReceiptVisionProvider, VisionError};
