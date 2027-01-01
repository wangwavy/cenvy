use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use telegram_bot::IdGenerator;

/// Compact, URL- and callback-safe prefixed ID generator backed by 96-bit OS-CSPRNG entropy.
#[derive(Debug, Default)]
pub struct SystemIdGenerator {
    counter: AtomicU64,
}

impl SystemIdGenerator {
    /// Creates a new [`SystemIdGenerator`].
    pub fn new() -> Self {
        Self::default()
    }
}

impl IdGenerator for SystemIdGenerator {
    fn next_id(&self, prefix: &str) -> String {
        let mut bytes = [0_u8; 12];
        if getrandom::getrandom(&mut bytes).is_err() {
            bytes = fallback_entropy_bytes(&self.counter);
        }
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        format!("{prefix}_{encoded}")
    }
}

fn fallback_entropy_bytes(counter: &AtomicU64) -> [u8; 12] {
    let seq = counter.fetch_add(1, Ordering::Relaxed);
    let ptr_entropy = std::ptr::from_ref(counter) as usize as u64;
    #[cfg(not(target_arch = "wasm32"))]
    let time_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(target_arch = "wasm32")]
    let time_nanos = 0_u128;

    let time_lo = time_nanos as u64;
    let time_hi = (time_nanos >> 64) as u64;
    let mut state = seq
        ^ time_lo.rotate_left(17)
        ^ time_hi.rotate_left(41)
        ^ ptr_entropy.wrapping_mul(0x9E37_79B9_7F4A_7C15);

    let word0 = splitmix64_next(&mut state);
    let word1 = splitmix64_next(&mut state);
    let b0 = word0.to_be_bytes();
    let b1 = word1.to_be_bytes();
    let mut out = [0_u8; 12];
    out[..8].copy_from_slice(&b0);
    out[8..].copy_from_slice(&b1[..4]);
    out
}

fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}
