use std::fmt;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use storage::ProxyCipher;

use crate::error::RuntimeError;

pub const DEFAULT_BOT_USERNAME: &str = "CenvyBot";
pub const DEFAULT_CRON_BATCH_LIMIT: usize = 20;
pub const MAX_CRON_BATCH_LIMIT: usize = 25;
pub const DEFAULT_BILLING_HOUR_SGT: u8 = 9;
pub const MAX_WEBHOOK_BODY_BYTES: usize = 1_048_576;

const DEFAULT_DB_PATH: &str = "cenvy.db";
const DEFAULT_BIND_ADDR: &str = "0.0.0.0:8080";
pub(crate) const MAX_BILLING_HOUR_SGT: u8 = 23;
const SECRET_BYTES_LEN: usize = 32;

/// Validated runtime configuration loaded from environment variables or a custom lookup closure.
#[derive(Clone)]
pub struct RuntimeConfig {
    pub bot_token: String,
    pub webhook_secret: String,
    pub proxy_encryption_key_b64: String,
    pub bot_username: String,
    pub cron_batch_limit: usize,
    pub billing_hour_sgt: u8,
    pub db_path: String,
    pub bind_addr: String,
}

impl fmt::Debug for RuntimeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeConfig")
            .field("bot_token", &"[REDACTED]")
            .field("webhook_secret", &"[REDACTED]")
            .field("proxy_encryption_key_b64", &"[REDACTED]")
            .field("bot_username", &self.bot_username)
            .field("cron_batch_limit", &self.cron_batch_limit)
            .field("billing_hour_sgt", &self.billing_hour_sgt)
            .field("db_path", &self.db_path)
            .field("bind_addr", &self.bind_addr)
            .finish()
    }
}

impl RuntimeConfig {
    /// Loads and validates runtime configuration using an arbitrary key lookup closure.
    ///
    /// Fails fast if required secrets are missing/empty or if `PROXY_ENCRYPTION_KEY_B64` is not a
    /// valid standard base64-encoded 32-byte key.
    pub fn from_lookup<F>(lookup: F) -> Result<Self, RuntimeError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let bot_token = require_non_empty(&lookup, "TELEGRAM_BOT_TOKEN")?;
        let webhook_secret = require_non_empty(&lookup, "TELEGRAM_WEBHOOK_SECRET")?;
        let proxy_encryption_key_b64 = require_non_empty(&lookup, "PROXY_ENCRYPTION_KEY_B64")?;

        ProxyCipher::from_base64_key(&proxy_encryption_key_b64).map_err(|_| {
            RuntimeError::Config(
                "invalid PROXY_ENCRYPTION_KEY_B64: expected standard base64-encoded 32-byte key"
                    .to_owned(),
            )
        })?;

        let bot_username = normalize_bot_username(lookup("BOT_USERNAME").as_deref());

        let cron_batch_limit = match optional_trimmed(&lookup, "CRON_BATCH_LIMIT") {
            Some(raw) => raw
                .parse::<usize>()
                .map_err(|_| {
                    RuntimeError::Config(
                        "invalid CRON_BATCH_LIMIT: expected non-negative integer".to_owned(),
                    )
                })?
                .clamp(1, MAX_CRON_BATCH_LIMIT),
            None => DEFAULT_CRON_BATCH_LIMIT,
        };

        let billing_hour_sgt = match optional_trimmed(&lookup, "BILLING_HOUR_SGT") {
            Some(raw) => raw
                .parse::<usize>()
                .map_err(|_| {
                    RuntimeError::Config(
                        "invalid BILLING_HOUR_SGT: expected non-negative integer".to_owned(),
                    )
                })?
                .min(usize::from(MAX_BILLING_HOUR_SGT)) as u8,
            None => DEFAULT_BILLING_HOUR_SGT,
        };

        let db_path = optional_trimmed(&lookup, "CENVY_DB_PATH")
            .unwrap_or_else(|| DEFAULT_DB_PATH.to_owned());
        let bind_addr = optional_trimmed(&lookup, "CENVY_BIND_ADDR")
            .unwrap_or_else(|| DEFAULT_BIND_ADDR.to_owned());

        Ok(Self {
            bot_token,
            webhook_secret,
            proxy_encryption_key_b64,
            bot_username,
            cron_batch_limit,
            billing_hour_sgt,
            db_path,
            bind_addr,
        })
    }

    /// Loads and validates runtime configuration from the process environment.
    pub fn from_env() -> Result<Self, RuntimeError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }
}

/// Freshly generated cryptographic secrets suitable for `.env` or Worker secret setup.
#[derive(Clone)]
pub struct GeneratedSecrets {
    pub proxy_encryption_key_b64: String,
    pub webhook_secret_hex: String,
}

impl fmt::Debug for GeneratedSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeneratedSecrets")
            .field("proxy_encryption_key_b64", &"[REDACTED]")
            .field("webhook_secret_hex", &"[REDACTED]")
            .finish()
    }
}

/// Generates a 32-byte AES-256-GCM proxy key (standard base64) and a 32-byte webhook secret (64 lowercase hex chars).
pub fn generate_random_secrets() -> Result<GeneratedSecrets, RuntimeError> {
    let mut key_bytes = [0_u8; SECRET_BYTES_LEN];
    let mut secret_bytes = [0_u8; SECRET_BYTES_LEN];

    getrandom::getrandom(&mut key_bytes).map_err(|err| {
        RuntimeError::Random(format!("failed to generate proxy encryption key: {err}"))
    })?;
    getrandom::getrandom(&mut secret_bytes)
        .map_err(|err| RuntimeError::Random(format!("failed to generate webhook secret: {err}")))?;

    let proxy_encryption_key_b64 = STANDARD.encode(key_bytes);
    let mut webhook_secret_hex = String::with_capacity(SECRET_BYTES_LEN * 2);
    for byte in secret_bytes {
        let _ = write!(&mut webhook_secret_hex, "{byte:02x}");
    }

    Ok(GeneratedSecrets {
        proxy_encryption_key_b64,
        webhook_secret_hex,
    })
}

pub(crate) fn normalize_bot_username(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().trim_start_matches('@').trim()) {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => DEFAULT_BOT_USERNAME.to_owned(),
    }
}

fn require_non_empty<F>(lookup: &F, key: &str) -> Result<String, RuntimeError>
where
    F: Fn(&str) -> Option<String>,
{
    optional_trimmed(lookup, key)
        .ok_or_else(|| RuntimeError::Config(format!("missing or empty required env var {key}")))
}

fn optional_trimmed<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}
