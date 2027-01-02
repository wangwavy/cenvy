use crate::error::RuntimeError;

/// Shortest webhook secret that is accepted. `cenvy keygen` makes one of 64.
const MIN_WEBHOOK_SECRET_CHARS: usize = 32;

/// Checks that a webhook secret is long enough to keep strangers out, and that Telegram takes it.
pub fn check_webhook_secret(secret: &str) -> Result<(), RuntimeError> {
    let is_allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    if (MIN_WEBHOOK_SECRET_CHARS..=256).contains(&secret.len()) && secret.bytes().all(is_allowed) {
        return Ok(());
    }
    Err(RuntimeError::Config(format!(
        "TELEGRAM_WEBHOOK_SECRET must be {MIN_WEBHOOK_SECRET_CHARS} to 256 letters, digits, _ or -. Run `cenvy keygen` for a new one."
    )))
}

/// Compares two byte slices in constant time without early exit.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: usize = a.len() ^ b.len();
    for i in 0..max_len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(av ^ bv);
    }
    core::hint::black_box(diff) == 0
}

/// Verifies the Telegram `X-Telegram-Bot-Api-Secret-Token` header value in constant time.
///
/// Always returns `false` if `expected_secret` is empty or `header_value` is missing.
pub fn verify_webhook_secret(header_value: Option<&str>, expected_secret: &str) -> bool {
    if expected_secret.is_empty() {
        return false;
    }
    let Some(provided) = header_value else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected_secret.as_bytes())
}
