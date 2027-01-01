use std::sync::atomic::{AtomicU64, Ordering};

use telegram_bot::IdGenerator;

/// Compact, URL- and callback-safe prefixed ID generator backed by an atomic counter and CSPRNG entropy.
#[derive(Debug, Default)]
pub struct SystemIdGenerator {
    counter: AtomicU64,
}

impl SystemIdGenerator {
    /// Creates a new [`SystemIdGenerator`] starting at sequence `0`.
    pub fn new() -> Self {
        Self::default()
    }
}

impl IdGenerator for SystemIdGenerator {
    fn next_id(&self, prefix: &str) -> String {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut rand_bytes = [0_u8; 4];
        let rand_u32 = match getrandom::getrandom(&mut rand_bytes) {
            Ok(()) => u32::from_be_bytes(rand_bytes),
            Err(_) => {
                // Non-panicking deterministic mix fallback if OS entropy is unavailable.
                let mixed = seq.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17) ^ (seq >> 13);
                mixed as u32
            }
        };
        format!("{prefix}_{seq:x}_{rand_u32:08x}")
    }
}
