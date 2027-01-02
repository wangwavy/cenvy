#![forbid(unsafe_code)]

pub mod app;
pub mod config;
pub mod env_file;
pub mod error;
pub mod id_gen;
pub mod logging;
pub mod polling;
pub mod security;
pub mod server;
pub mod setup;
pub mod telegram_setup;
pub mod test_qrs;

pub use app::{HttpResponse, RuntimeApp};
pub use config::{
    DEFAULT_BILLING_HOUR_SGT, DEFAULT_CRON_BATCH_LIMIT, DEFAULT_DB_PATH, GeneratedSecrets,
    MAX_CRON_BATCH_LIMIT, MAX_WEBHOOK_BODY_BYTES, RuntimeConfig, generate_random_secrets,
    require_secret, telegram_api_url, validate_telegram_api_url,
};
pub use env_file::{load_env_file_if_present, parse_env_str};
pub use error::RuntimeError;
pub use id_gen::SystemIdGenerator;
pub use logging::log;
pub use polling::{PollBatchStats, poll_updates_once, run_polling_loop, wait_for_bot_username};
pub use security::{check_webhook_secret, constant_time_eq, verify_webhook_secret};
pub use server::{
    NativeServerHandle, NativeServerOptions, build_native_app, build_native_app_with_client,
    build_router, start_native_server, start_native_server_with_client, start_server_with_app,
};
pub use setup::run_setup;
pub use telegram_setup::{
    default_bot_commands, register_bot_commands, register_webhook, resolve_bot_username,
};
pub use test_qrs::{TestQrArtifact, TestQrReport, generate_bank_test_qrs};
