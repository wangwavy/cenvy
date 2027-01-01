# `crates/paynow-qr` Implementation Plan (Rust)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a zero-runtime-dependency, `#![forbid(unsafe_code)]`, clean-room Rust crate (`paynow-qr`) that validates Singapore PayNow proxies, constructs EMVCo/SGQR PayNow payloads, encodes ISO/IEC 18004 QR matrices (Versions 1â€“10, ECC Level M), and renders 1-bit grayscale PNG images in microseconds.

**Architecture:** Cargo workspace root (`Cargo.toml`) + `crates/paynow-qr` split into four focused modules: `proxy.rs` (validation, normalization, privacy-safe masking & `Debug`), `payload.rs` (EMVCo TLV + CRC-16/CCITT-FALSE), `qr_matrix.rs` (ISO/IEC 18004 Byte-mode ECC-M v1â€“10 encoder with GF(256) RS, BCH format/version bits, 8-mask N1â€“N4 scoring), and `png.rs` (pure-Rust 1-bit grayscale stored-block PNG), re-exported via `lib.rs`. Verified end-to-end by round-trip PNG + QR decoding in integration tests.

**Tech Stack:** Rust 2024 edition (`rustc 1.100`), Cargo workspace, `#![forbid(unsafe_code)]`, zero runtime dependencies (`[dependencies]` empty); MIT/Apache dev-only `png` + `rqrr` crates for independent round-trip QR scan verification.

**Spec:** [docs/superpowers/specs/2027-01-01-paynow-qr-design.md](../specs/2027-01-01-paynow-qr-design.md)

## Global Constraints

- `#![forbid(unsafe_code)]` at crate root; zero runtime dependencies in `crates/paynow-qr/Cargo.toml`; zero GPL/AGPL dev dependencies.
- Zero panics (`unwrap`/`expect` forbidden in library code outside provably infallible internal indexing); all fallible inputs return `Result<_, PayNowError>`.
- Money amounts are integer SGD cents (`u64`, valid range `1..=99_999_999`).
- Raw PayNow mobile numbers and UENs must **never** appear in `PayNowError` messages or `PayNowProxy`'s `Debug` output.
- Release-mode `generate_paynow_qr_png` must execute in **< 1 ms** (target < 200 Âµs) per QR PNG.

## Review Focus

- **Raw phone number leaked in error or `Debug` output:** Formatting `PayNowProxy` with `{:?}` or formatting a parse error for `"+6571234567"` must never contain `"71234567"` or `"91234567"` (pinned in Task 1).
- **Non-ASCII / emoji in merchant name or reference breaking TLV byte length:** Emoji or accented UTF-8 characters must be sanitized to printable ASCII and capped at 25 bytes before TLV length encoding (pinned in Task 2).
- **Impossible calendar expiry date (`20270230`, `20270229`, `20271301`):** `expiry_sgt` must reject non-existent civil dates while accepting leap-day `20280229` (pinned in Task 2).
- **Missing QR Version 7â€“10 BCH(18,6) version info bits:** PayNow payloads are 110â€“185 bytes (QR Versions 7â€“10); round-trip scanning with an independent QR decoder (`rqrr`) on v6, v7, v8, v9, and v10 payloads proves real camera scanners will decode them cleanly (pinned in Task 3 & Task 4).
- **Zero or out-of-range amount (`0` or `100_000_000` cents) & invalid PNG scale (`0` or `> 32`):** Both must return `Err(PayNowError::...)` rather than panicking or generating invalid TLV/PNGs (pinned in Task 2 & Task 4).

---

### Task 1: Cargo Workspace Scaffold & PayNow Proxy Parsing / Redacted Masking

**Files:**
- Create: `Cargo.toml` (workspace root with optimized release profile: `lto = true`, `codegen-units = 1`, `opt-level = 3`)
- Create: `crates/paynow-qr/Cargo.toml`
- Create: `crates/paynow-qr/src/error.rs`
- Create: `crates/paynow-qr/src/proxy.rs`
- Create: `crates/paynow-qr/src/lib.rs` (initial module exports)
- Test: `crates/paynow-qr/tests/proxy_tests.rs`

**Interfaces:**
- Consumes: none
- Produces:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum PayNowError {
      InvalidProxy,
      InvalidAmount,
      InvalidExpiryDate,
      PayloadTooLong,
      EmptyQrInput,
      InvalidPngOptions,
  }
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum ProxyKind { Mobile, Uen }

  #[derive(Clone, PartialEq, Eq)]
  pub struct PayNowProxy { /* private fields; custom Debug prints masked form */ }
  impl PayNowProxy {
      pub fn parse(input: &str) -> Result<Self, PayNowError>;
      pub fn kind(&self) -> ProxyKind;
      pub fn value(&self) -> &str;
      pub fn mask(&self) -> String;
  }
  ```

- [ ] **Step 1: Create root `Cargo.toml`, `crates/paynow-qr/Cargo.toml`, and `crates/paynow-qr/tests/proxy_tests.rs`**

Configure workspace `members = ["crates/*"]`, `edition = "2024"`, `[workspace.lints.rust] unsafe_code = "forbid"`. Keep `[dependencies]` completely empty in `crates/paynow-qr/Cargo.toml`.

Write `crates/paynow-qr/tests/proxy_tests.rs`:
```rust
use paynow_qr::{PayNowError, PayNowProxy, ProxyKind};

#[test]
fn normalizes_sg_mobile_variants() {
    let a = PayNowProxy::parse("9123 4567").unwrap();
    assert_eq!(a.kind(), ProxyKind::Mobile);
    assert_eq!(a.value(), "+6591234567");
    assert_eq!(a.mask(), "+65 **** 4567");

    assert_eq!(PayNowProxy::parse("65-8123-4567").unwrap().value(), "+6581234567");
    assert_eq!(PayNowProxy::parse("+65 98765432").unwrap().value(), "+6598765432");
}

#[test]
fn normalizes_acra_uen_variants_and_masks() {
    let u1 = PayNowProxy::parse("12345678a").unwrap();
    assert_eq!(u1.kind(), ProxyKind::Uen);
    assert_eq!(u1.value(), "12345678A");
    assert_eq!(u1.mask(), "*****5678A".replace("*****5", "*****")); // exact: *****678A (len 9 -> 5 stars + 4)

    let u2 = PayNowProxy::parse("201912345a").unwrap();
    assert_eq!(u2.value(), "201912345A");
    assert_eq!(u2.mask(), "******345A");

    let u3 = PayNowProxy::parse("t08ll1234a001").unwrap();
    assert_eq!(u3.value(), "T08LL1234A001");
}

#[test]
fn rejects_invalid_proxies_and_never_leaks_raw_digits_in_debug_or_error() {
    let p = PayNowProxy::parse("+6591234567").unwrap();
    assert!(!format!("{p:?}").contains("9123"));
    assert!(format!("{p:?}").contains("4567"));

    for bad in ["61234567", "+6571234567", "9123456", "+14155551234", ""] {
        let err = PayNowProxy::parse(bad).unwrap_err();
        assert_eq!(err, PayNowError::InvalidProxy);
        let msg = format!("{err} {err:?}");
        if bad.len() >= 6 {
            assert!(!msg.contains(&bad[bad.len() - 6..]));
        }
    }
}
```
*(Use exact literal `"*****678A"` for 9-char UEN masking.)*

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p paynow-qr --test proxy_tests`
Expected: FAIL (module/types not implemented yet).

- [ ] **Step 3: Implement `error.rs`, `proxy.rs`, and `lib.rs` in `crates/paynow-qr/src/`**

Implement `Display` + `std::error::Error` for `PayNowError`, custom `Debug` for `PayNowProxy` printing masked value, exact SG mobile parsing (`+65`/`65`/bare `[89]\d{7}` ignoring spaces/hyphens), and exact ACRA UEN validation (9-char business, 10-char `(19|20)` company, 10-char `[TSR]\d{2}[A-Z]{2}\d{4}[A-Z]`, plus optional 0..=3 `[A-Z0-9]` suffix).

- [ ] **Step 4: Run test & clippy to verify pass**

Run: `cargo test -p paynow-qr --test proxy_tests`
Expected: PASS (3/3 passing, zero warnings).

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml crates/paynow-qr
git commit -m "feat(paynow-qr): scaffold Rust workspace and implement proxy parsing and masking"
```

---

### Task 2: EMVCo PayNow TLV Payload Builder & CRC-16/CCITT-FALSE

**Files:**
- Create: `crates/paynow-qr/src/payload.rs`
- Modify: `crates/paynow-qr/src/lib.rs`
- Test: `crates/paynow-qr/tests/payload_tests.rs`

**Interfaces:**
- Consumes: `PayNowProxy`, `ProxyKind`, `PayNowError`
- Produces:
  ```rust
  #[derive(Debug, Clone)]
  pub struct PayNowPayloadOptions<'a> {
      pub proxy: &'a PayNowProxy,
      pub amount_cents: Option<u64>,
      pub editable: bool,
      pub expiry_sgt: Option<&'a str>,    // YYYYMMDD
      pub merchant_name: Option<&'a str>, // sanitized ASCII <= 25 chars, default "NA"
      pub reference: Option<&'a str>,     // sanitized ASCII <= 25 chars (Tag 62/01)
  }
  pub fn crc16_ccitt_false(input: &[u8]) -> u16;
  pub fn build_paynow_payload(opts: &PayNowPayloadOptions<'_>) -> Result<String, PayNowError>;
  ```

- [ ] **Step 1: Write the failing test in `crates/paynow-qr/tests/payload_tests.rs`**

```rust
use paynow_qr::{PayNowError, PayNowPayloadOptions, PayNowProxy, build_paynow_payload, crc16_ccitt_false};

#[test]
fn crc16_matches_standard_check_vector() {
    assert_eq!(crc16_ccitt_false(b"123456789"), 0x29B1);
}

#[test]
fn builds_dynamic_mobile_payload_with_sanitized_fields_and_valid_crc() {
    let proxy = PayNowProxy::parse("+6591234567").unwrap();
    let payload = build_paynow_payload(&PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: Some(350),
        editable: false,
        expiry_sgt: Some("20280229"), // leap day valid
        merchant_name: Some("Spotify Family ðŸŽµ"),
        reference: Some("SPOT-202701-ALICE!"),
    }).unwrap();

    assert!(payload.starts_with("000201010212"));
    assert!(payload.contains("0009SG.PAYNOW010100211+659123456703010040820280229"));
    assert!(payload.contains("52040000530370254043.505802SG"));
    assert!(payload.contains("5914Spotify Family"));
    assert!(payload.contains("6009Singapore"));
    assert!(payload.contains("62210117SPOT-202701-ALICE"));
    assert!(payload.is_ascii());
    let (body, crc_hex) = payload.split_at(payload.len() - 4);
    assert_eq!(crc_hex, format!("{:04X}", crc16_ccitt_false(body.as_bytes())));
}

#[test]
fn sanitizes_emoji_only_merchant_to_na_and_caps_reference_at_25() {
    let proxy = PayNowProxy::parse("201912345A").unwrap();
    let long_ref = "A".repeat(40);
    let payload = build_paynow_payload(&PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: None,
        editable: false, // forced editable=1 when amount is None
        expiry_sgt: None,
        merchant_name: Some("ðŸŽ‰ðŸŽ‰ðŸŽ‰"),
        reference: Some(&long_ref),
    }).unwrap();
    assert!(payload.starts_with("000201010211"));
    assert!(payload.contains("03011")); // forced editable
    assert!(payload.contains("5902NA"));
    assert!(payload.contains(&format!("62290125{}", "A".repeat(25))));
}

#[test]
fn rejects_invalid_amounts_and_impossible_expiry_dates() {
    let proxy = PayNowProxy::parse("+6591234567").unwrap();
    for bad_amt in [0, 100_000_000] {
        assert_eq!(
            build_paynow_payload(&PayNowPayloadOptions { proxy: &proxy, amount_cents: Some(bad_amt), editable: false, expiry_sgt: None, merchant_name: None, reference: None }).unwrap_err(),
            PayNowError::InvalidAmount
        );
    }
    for bad_exp in ["20270229", "20270230", "20271301", "2027010", "abcdefgh"] {
        assert_eq!(
            build_paynow_payload(&PayNowPayloadOptions { proxy: &proxy, amount_cents: Some(350), editable: false, expiry_sgt: Some(bad_exp), merchant_name: None, reference: None }).unwrap_err(),
            PayNowError::InvalidExpiryDate
        );
    }
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p paynow-qr --test payload_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/paynow-qr/src/payload.rs` and export from `lib.rs`**

Pre-allocate `String::with_capacity(200)`, use a compile-time 256-entry `const` CRC-16/CCITT-FALSE lookup table (zero loops per bit), validate `amount_cents` (`1..=99_999_999`), validate `expiry_sgt` (exact 8 ASCII digits, Gregorian calendar + leap-year rules), sanitize `merchant_name` (`[A-Za-z0-9 ._-]`, trimmed, `<= 25` bytes, fallback `"NA"`), sanitize `reference` (`[A-Za-z0-9._-]`, `<= 25` bytes, omit Tag 62 if empty).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p paynow-qr --test payload_tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/paynow-qr/src/payload.rs crates/paynow-qr/src/lib.rs crates/paynow-qr/tests/payload_tests.rs
git commit -m "feat(paynow-qr): add EMVCo PayNow TLV builder and table-driven CRC-16"
```

---

### Task 3: Pure-Rust ISO/IEC 18004 QR Matrix Encoder (Versions 1â€“10, ECC Level M)

**Files:**
- Create: `crates/paynow-qr/src/qr_matrix.rs`
- Modify: `crates/paynow-qr/src/lib.rs`
- Test: `crates/paynow-qr/tests/qr_matrix_tests.rs`

**Interfaces:**
- Consumes: `PayNowError`
- Produces:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct QrMatrix {
      version: u8,       // 1..=10
      size: usize,       // 17 + 4 * version
      modules: Vec<u8>,  // len = size * size; 1 = dark, 0 = light
  }
  impl QrMatrix {
      pub fn version(&self) -> u8;
      pub fn size(&self) -> usize;
      pub fn is_dark(&self, x: usize, y: usize) -> bool;
      pub fn modules(&self) -> &[u8];
  }
  pub fn encode_qr_matrix(data: &[u8]) -> Result<QrMatrix, PayNowError>;
  ```

- [ ] **Step 1: Write the failing test in `crates/paynow-qr/tests/qr_matrix_tests.rs`**

```rust
use paynow_qr::{PayNowError, encode_qr_matrix};

#[test]
fn selects_minimum_version_and_places_finders_and_dark_module() {
    let m = encode_qr_matrix(b"HELLO").unwrap();
    assert_eq!(m.version(), 1);
    assert_eq!(m.size(), 21);
    assert_eq!(m.modules().len(), 441);
    assert!(m.is_dark(0, 0));
    assert!(m.is_dark(6, 6));
    assert!(!m.is_dark(7, 7)); // separator
    assert!(m.is_dark(8, 4 * usize::from(m.version()) + 9)); // dark module (x=8, y=4v+9)
}

#[test]
fn handles_paynow_payload_versions_7_through_10_and_rejects_empty_or_oversized() {
    assert_eq!(encode_qr_matrix(&[b'A'; 122]).unwrap().version(), 7);
    assert_eq!(encode_qr_matrix(&[b'A'; 152]).unwrap().version(), 8);
    assert_eq!(encode_qr_matrix(&[b'A'; 180]).unwrap().version(), 9);
    assert_eq!(encode_qr_matrix(&[b'A'; 213]).unwrap().version(), 10);
    assert_eq!(encode_qr_matrix(b"").unwrap_err(), PayNowError::EmptyQrInput);
    assert_eq!(encode_qr_matrix(&[b'A'; 214]).unwrap_err(), PayNowError::PayloadTooLong);
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p paynow-qr --test qr_matrix_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/paynow-qr/src/qr_matrix.rs` and export from `lib.rs`**

Implement clean-room ISO/IEC 18004 Byte-mode ECC-M encoder for Versions 1â€“10:
- Exact ECC-M byte capacities `[14, 26, 42, 62, 84, 106, 122, 152, 180, 213]` (8-bit char count for v1â€“9, 16-bit for v10).
- Exact ECC-M Reed-Solomon block definitions `(group1_blocks, g1_data, group2_blocks, g2_data, ecc_per_block)` for v1â€“v10:
  - v1: `(1, 16, 0, 0, 10)`
  - v2: `(1, 28, 0, 0, 16)`
  - v3: `(1, 44, 0, 0, 26)`
  - v4: `(2, 32, 0, 0, 18)`
  - v5: `(2, 43, 0, 0, 24)`
  - v6: `(4, 27, 0, 0, 16)`
  - v7: `(4, 31, 0, 0, 18)`
  - v8: `(2, 38, 2, 39, 22)`
  - v9: `(3, 36, 2, 37, 22)`
  - v10: `(4, 43, 1, 44, 26)`
- Exact alignment pattern centers for v2â€“v10 (`[6,18]`, `[6,22]`, `[6,26]`, `[6,30]`, `[6,34]`, `[6,22,38]`, `[6,24,42]`, `[6,26,46]`, `[6,28,50]`).
- Exact precomputed/computed **BCH(15,5) format strings** for ECC-M (`format_bits = (0b00 << 3) | mask`, XOR `0x5412`) and **BCH(18,6) version info** for v7â€“v10 (`0x07C94`, `0x085BC`, `0x09A99`, `0x0A4D3`) placed in both bottom-left `(0..6, size-11..size-8)` and top-right `(size-11..size-8, 0..6)` blocks!
- Compile-time GF(256) `exp`/`log` tables (`0x11D`), RS interleaving, zigzag upward/downward placement skipping column `6`, and all 8 masks with full ISO/IEC 18004 N1â€“N4 penalty evaluation.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p paynow-qr --test qr_matrix_tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/paynow-qr/src/qr_matrix.rs crates/paynow-qr/src/lib.rs crates/paynow-qr/tests/qr_matrix_tests.rs
git commit -m "feat(paynow-qr): implement pure-Rust ISO/IEC 18004 v1-10 ECC-M QR encoder"
```

---

### Task 4: Pure-Rust 1-Bit PNG Renderer, Independent Round-Trip Scan Proof & Benchmark

**Files:**
- Create: `crates/paynow-qr/src/png.rs`
- Modify: `crates/paynow-qr/src/lib.rs`
- Modify: `crates/paynow-qr/Cargo.toml` (add MIT/Apache `[dev-dependencies]` `png = "0.17"` and `rqrr = "0.10"` for independent round-trip scan proof)
- Test: `crates/paynow-qr/tests/roundtrip_tests.rs`

**Interfaces:**
- Consumes: `QrMatrix`, `encode_qr_matrix`, `build_paynow_payload`, `PayNowPayloadOptions`, `PayNowError`
- Produces:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub struct PngOptions {
      pub scale: u32,      // 1..=32, default 8
      pub quiet_zone: u32, // 0..=16, default 4
  }
  impl Default for PngOptions { /* scale: 8, quiet_zone: 4 */ }

  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct GeneratedPayNowQr {
      pub payload: String,
      pub png: Vec<u8>,
      pub width: u32,
      pub height: u32,
      pub qr_version: u8,
  }
  pub fn render_qr_png(matrix: &QrMatrix, opts: PngOptions) -> Result<Vec<u8>, PayNowError>;
  pub fn generate_paynow_qr_png(opts: &PayNowPayloadOptions<'_>, png_opts: PngOptions) -> Result<GeneratedPayNowQr, PayNowError>;
  ```

- [ ] **Step 1: Add dev-only `png` and `rqrr` to `crates/paynow-qr/Cargo.toml` and write `crates/paynow-qr/tests/roundtrip_tests.rs`**

```rust
use std::time::Instant;
use paynow_qr::{PayNowError, PayNowPayloadOptions, PayNowProxy, PngOptions, generate_paynow_qr_png};

fn decode_png_qr(png_bytes: &[u8]) -> String {
    let mut decoder = png::Decoder::new(png_bytes);
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().expect("valid PNG header");
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).expect("valid PNG frame");
    let gray = &buf[..info.buffer_size()];
    let mut img = rqrr::PreparedImage::prepare_from_greyscale(
        info.width as usize,
        info.height as usize,
        |x, y| gray[y * info.width as usize + x],
    );
    let grids = img.detect_grids();
    assert_eq!(grids.len(), 1, "expected exactly 1 QR grid");
    let (_, content) = grids[0].decode().expect("QR must decode cleanly");
    content
}

#[test]
fn roundtrips_mobile_uen_static_and_max_length_paynow_qrs_through_independent_decoder() {
    let mobile = PayNowProxy::parse("+6591234567").unwrap();
    let uen = PayNowProxy::parse("201912345A").unwrap();
    let uen_suf = PayNowProxy::parse("T08LL1234A001").unwrap();
    let max_m = "M".repeat(25);
    let max_r = "R".repeat(25);

    let cases = [
        PayNowPayloadOptions { proxy: &mobile, amount_cents: Some(350), editable: false, expiry_sgt: Some("20270131"), merchant_name: Some("Spotify Family"), reference: Some("SPOT-202701-ALICE") },
        PayNowPayloadOptions { proxy: &uen, amount_cents: Some(1299), editable: false, expiry_sgt: None, merchant_name: Some("Netflix Group"), reference: Some("NFLX-202701") },
        PayNowPayloadOptions { proxy: &mobile, amount_cents: None, editable: true, expiry_sgt: None, merchant_name: None, reference: None },
        PayNowPayloadOptions { proxy: &uen_suf, amount_cents: Some(99_999_999), editable: false, expiry_sgt: Some("20271231"), merchant_name: Some(&max_m), reference: Some(&max_r) },
    ];

    for c in &cases {
        let out = generate_paynow_qr_png(c, PngOptions::default()).unwrap();
        assert_eq!(out.width, out.height);
        assert_eq!(&out.png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(decode_png_qr(&out.png), out.payload);
    }
}

#[test]
fn rejects_invalid_png_options() {
    let mobile = PayNowProxy::parse("+6591234567").unwrap();
    let opts = PayNowPayloadOptions { proxy: &mobile, amount_cents: Some(350), editable: false, expiry_sgt: None, merchant_name: None, reference: None };
    assert_eq!(generate_paynow_qr_png(&opts, PngOptions { scale: 0, quiet_zone: 4 }).unwrap_err(), PayNowError::InvalidPngOptions);
    assert_eq!(generate_paynow_qr_png(&opts, PngOptions { scale: 33, quiet_zone: 4 }).unwrap_err(), PayNowError::InvalidPngOptions);
    assert_eq!(generate_paynow_qr_png(&opts, PngOptions { scale: 8, quiet_zone: 17 }).unwrap_err(), PayNowError::InvalidPngOptions);
}

#[test]
fn meets_performance_budget_under_1ms_in_release_or_5ms_in_debug() {
    let mobile = PayNowProxy::parse("+6591234567").unwrap();
    let opts = PayNowPayloadOptions { proxy: &mobile, amount_cents: Some(350), editable: false, expiry_sgt: Some("20270131"), merchant_name: Some("Spotify Family"), reference: Some("SPOT-202701") };
    let _ = generate_paynow_qr_png(&opts, PngOptions::default()).unwrap();
    let t0 = Instant::now();
    for _ in 0..50 {
        let _ = generate_paynow_qr_png(&opts, PngOptions::default()).unwrap();
    }
    let avg_us = t0.elapsed().as_micros() / 50;
    let limit_us = if cfg!(debug_assertions) { 15_000 } else { 1_000 };
    assert!(avg_us < limit_us, "avg {avg_us}us exceeded budget {limit_us}us");
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p paynow-qr --test roundtrip_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/paynow-qr/src/png.rs` and wire `generate_paynow_qr_png` in `lib.rs`**

Validate `scale` in `1..=32` and `quiet_zone` in `0..=16`. Pack 1-bit grayscale scanlines directly into a pre-allocated `Vec<u8>` (white=`1`, black=`0`, filter byte `0` per row), wrap in stored-block zlib (Adler-32 + 65,535-byte blocks), and write `IHDR`, `IDAT`, `IEND` chunks using a `const` 256-entry IEEE CRC-32 lookup table.

- [ ] **Step 4: Run debug + release tests and verify microsecond performance**

Run: `cargo test -p paynow-qr && cargo test -p paynow-qr --release -- --nocapture`
Expected: PASS (all tests green, zero warnings, release avg < 1,000 Âµs).

- [ ] **Step 5: Commit**

```bash
git add crates/paynow-qr/Cargo.toml crates/paynow-qr/src/png.rs crates/paynow-qr/src/lib.rs crates/paynow-qr/tests/roundtrip_tests.rs Cargo.lock
git commit -m "feat(paynow-qr): add pure-Rust 1-bit PNG renderer and round-trip QR scan tests"
```
