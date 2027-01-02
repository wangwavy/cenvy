use std::fmt;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use storage::ProxyCipher;

use crate::error::RuntimeError;

pub const DEFAULT_CRON_BATCH_LIMIT: usize = 20;
pub const MAX_CRON_BATCH_LIMIT: usize = 25;
pub const DEFAULT_BILLING_HOUR_SGT: u8 = 9;
pub const MAX_WEBHOOK_BODY_BYTES: usize = 1_048_576;

pub const DEFAULT_DB_PATH: &str = "cenvy.db";
/// Only this computer can reach the server unless it is told otherwise.
pub(crate) const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8080";
const DEFAULT_TELEGRAM_API_URL: &str = "https://api.telegram.org";
/// How the values to fill in start in `.env.example`.
const PLACEHOLDER_PREFIX: &str = "REPLACE_WITH_";
pub(crate) const MAX_BILLING_HOUR_SGT: u8 = 23;
const SECRET_BYTES_LEN: usize = 32;

/// Validated runtime configuration loaded from environment variables or a custom lookup closure.
#[derive(Clone)]
pub struct RuntimeConfig {
    pub bot_token: String,
    pub webhook_secret: String,
    pub proxy_encryption_key_b64: String,
    /// Only needed to start while Telegram cannot be reached. Otherwise Telegram's answer counts.
    pub bot_username: Option<String>,
    pub cron_batch_limit: usize,
    pub billing_hour_sgt: u8,
    pub db_path: String,
    pub bind_addr: String,
    pub telegram_api_url: String,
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
            .field("telegram_api_url", &self.telegram_api_url)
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
        let bot_token = require_secret(&lookup, "TELEGRAM_BOT_TOKEN")?;
        let webhook_secret = require_secret(&lookup, "TELEGRAM_WEBHOOK_SECRET")?;
        let proxy_encryption_key_b64 = require_secret(&lookup, "PROXY_ENCRYPTION_KEY_B64")?;

        ProxyCipher::from_base64_key(&proxy_encryption_key_b64).map_err(|_| {
            RuntimeError::Config(
                "invalid PROXY_ENCRYPTION_KEY_B64: expected standard base64-encoded 32-byte key"
                    .to_owned(),
            )
        })?;

        let bot_username = optional_trimmed(&lookup, "BOT_USERNAME")
            .map(|name| name.trim_start_matches('@').trim().to_owned())
            .filter(|name| !name.is_empty());
        if let Some(name) = &bot_username
            && !crate::telegram_setup::is_valid_bot_username(name)
        {
            return Err(RuntimeError::Config(
                "invalid BOT_USERNAME: expected 1..=64 ASCII letters, digits, or underscores"
                    .to_owned(),
            ));
        }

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
                .parse::<u8>()
                .ok()
                .filter(|&hour| hour <= MAX_BILLING_HOUR_SGT)
                .ok_or_else(|| {
                    RuntimeError::Config(format!(
                        "invalid BILLING_HOUR_SGT: expected 0 to {MAX_BILLING_HOUR_SGT}"
                    ))
                })?,
            None => DEFAULT_BILLING_HOUR_SGT,
        };

        let db_path = optional_trimmed(&lookup, "CENVY_DB_PATH")
            .unwrap_or_else(|| DEFAULT_DB_PATH.to_owned());
        let bind_addr = optional_trimmed(&lookup, "CENVY_BIND_ADDR")
            .unwrap_or_else(|| DEFAULT_BIND_ADDR.to_owned());
        let telegram_api_url = telegram_api_url(&lookup);
        validate_telegram_api_url(&telegram_api_url)?;

        Ok(Self {
            bot_token,
            webhook_secret,
            proxy_encryption_key_b64,
            bot_username,
            cron_batch_limit,
            billing_hour_sgt,
            db_path,
            bind_addr,
            telegram_api_url,
        })
    }
}

/// Freshly generated cryptographic secrets for `.env`.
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

/// Returns where the Bot API is, which is Telegram itself unless someone runs their own server.
pub fn telegram_api_url(lookup: impl Fn(&str) -> Option<String>) -> String {
    optional_trimmed(&lookup, "TELEGRAM_API_URL")
        .unwrap_or_else(|| DEFAULT_TELEGRAM_API_URL.to_owned())
}

pub(crate) fn validate_url_authority(authority: &str) -> Result<&str, &'static str> {
    if authority.is_empty() || authority.contains('@') {
        return Err("expected a host without userinfo");
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = bracketed.split_once(']') else {
            return Err("malformed IPv6 host");
        };
        if ipv6.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("invalid IPv6 address");
        }
        if tail.is_empty() {
            (ipv6, None)
        } else if let Some(port_str) = tail.strip_prefix(':') {
            (ipv6, Some(port_str))
        } else {
            return Err("malformed host port");
        }
    } else {
        let (h, port) = match authority.split_once(':') {
            Some((h, port_str)) => (h, Some(port_str)),
            None => (authority, None),
        };
        if h.is_empty() || h.contains(['[', ']', ':']) {
            return Err("invalid host");
        }
        (h, port)
    };
    if let Some(port_str) = port {
        let valid_port = !port_str.is_empty()
            && port_str.bytes().all(|b| b.is_ascii_digit())
            && port_str.parse::<u16>().is_ok_and(|p| p >= 1);
        if !valid_port {
            return Err("invalid port");
        }
    }
    Ok(host)
}

pub fn validate_telegram_api_url(url: &str) -> Result<(), RuntimeError> {
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '\\'))
    {
        return Err(RuntimeError::Config(
            "invalid TELEGRAM_API_URL: must not contain whitespace, control chars, '\\', '?' or '#'"
                .to_owned(),
        ));
    }
    let (is_http, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (false, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (true, rest)
    } else {
        return Err(RuntimeError::Config(
            "invalid TELEGRAM_API_URL: must start with https:// (or http:// for localhost only)"
                .to_owned(),
        ));
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = validate_url_authority(authority)
        .map_err(|reason| RuntimeError::Config(format!("invalid TELEGRAM_API_URL: {reason}")))?;
    if is_http && !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return Err(RuntimeError::Config(
            "invalid TELEGRAM_API_URL: plaintext http:// is only allowed for loopback hosts (127.0.0.1, localhost, [::1])".to_owned(),
        ));
    }
    Ok(())
}

/// Returns a secret that has to be set, and refuses one still left as in `.env.example`.
pub fn require_secret<F>(lookup: &F, key: &str) -> Result<String, RuntimeError>
where
    F: Fn(&str) -> Option<String>,
{
    optional_trimmed(lookup, key)
        .filter(|value| !value.starts_with(PLACEHOLDER_PREFIX))
        .ok_or_else(|| RuntimeError::Config(format!("{key} is not set")))
}

fn optional_trimmed<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}
