#![forbid(unsafe_code)]

mod access;
mod add_member;
mod billing;
pub mod callbacks;
pub mod callbacks_handler;
mod claims;
pub mod commands;
pub mod context;
mod credit;
mod delivery;
mod edit_answers;
pub mod edit_flow;
mod edit_menu;
pub mod formatting;
mod group_events;
mod history;
mod keyboard;
mod member_forms;
pub mod members;
mod move_plan;
mod new_plan;
mod outgoing;
mod personal_data;
mod prompts;
pub mod proof_flow;
mod qr;
mod reach;
mod remind;
mod replies;
pub mod router;
mod schedule;
pub mod scheduler;
pub mod setup_flow;
mod status;
pub mod telegram_api;

pub use callbacks::{CallbackAction, decode_callback, encode_callback};
pub use callbacks_handler::handle_callback_query;
pub use commands::{handle_command, parse_command};
pub use context::{BotContext, BotError, IdGenerator, Topic};
pub use formatting::{
    MemberBalanceDisplay, PlanStatusSummary, ReminderMember, escape_html, format_billing_card,
    format_reminder_text, format_sgd, format_sgt_timestamp_from_iso, format_status_text,
    parse_sgd_to_cents,
};
pub use keyboard::{label_width, label_width_limit};
pub use new_plan::start_new_plan_flow;
pub use qr::build_paynow_reference;
pub use router::handle_telegram_update;
pub use scheduler::{ScheduledTickOptions, TickStats, run_scheduled_tick};
pub use setup_flow::{SETUP_SESSION_TTL_SECS, handle_setup_text_reply, setup_session_key};
#[cfg(feature = "reqwest-client")]
pub use telegram_api::ReqwestTelegramClient;
pub use telegram_api::{
    AnswerCallbackQueryRequest, ChatMember, ChatMemberUpdated, CopyTextButton,
    EditMessageTextRequest, EphemeralMessageParameters, ForceReply, InlineKeyboardButton,
    InlineKeyboardMarkup, KeyboardButton, KeyboardButtonRequestUsers, LinkPreviewOptions,
    ReplyKeyboardMarkup, ReplyKeyboardRemove, ReplyMarkup, SendDocumentRequest, SendMessageRequest,
    SendPhotoFileIdRequest, SendPhotoRequest, SharedUser, TelegramApi, TelegramApiError,
    TelegramCallbackQuery, TelegramChat, TelegramMessage, TelegramMessageEntity, TelegramPhotoSize,
    TelegramUpdate, TelegramUser, UsersShared, parse_telegram_response,
    percent_encode_url_component, telegram_share_url,
};
