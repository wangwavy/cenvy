#![forbid(unsafe_code)]

pub mod app;
pub mod config;
#[cfg(feature = "native-server")]
pub mod env_file;
pub mod error;
pub mod id_gen;
#[cfg(feature = "native-server")]
pub mod polling;
pub mod security;
#[cfg(feature = "native-server")]
pub mod server;
#[cfg(feature = "native-server")]
pub mod test_qrs;

pub use app::{HttpResponse, RuntimeApp};
pub use config::{
    DEFAULT_BILLING_HOUR_SGT, DEFAULT_BOT_USERNAME, DEFAULT_CRON_BATCH_LIMIT, GeneratedSecrets,
    MAX_CRON_BATCH_LIMIT, MAX_WEBHOOK_BODY_BYTES, RuntimeConfig, generate_random_secrets,
};
#[cfg(feature = "native-server")]
pub use env_file::{load_env_file_if_present, parse_env_str};
pub use error::RuntimeError;
pub use id_gen::SystemIdGenerator;
#[cfg(feature = "native-server")]
pub use polling::{
    PollBatchStats, default_bot_commands, poll_updates_once, register_bot_commands,
    register_webhook, run_polling_loop,
};
pub use security::{constant_time_eq, verify_webhook_secret};
#[cfg(feature = "native-server")]
pub use server::{
    NativeServerHandle, NativeServerOptions, build_native_app, build_router, start_native_server,
    start_server_with_app,
};
#[cfg(feature = "native-server")]
pub use test_qrs::{TestQrArtifact, TestQrReport, generate_bank_test_qrs};
