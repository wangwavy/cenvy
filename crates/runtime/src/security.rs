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
