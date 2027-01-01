# Sub-Project 1 Design Spec (Rust): `crates/paynow-qr`

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Standalone, zero-runtime-dependency, `#![forbid(unsafe_code)]`, `no_std`+`alloc`-ready Rust crate that validates Singapore PayNow proxies, builds EMVCo/SGQR PayNow payload strings, encodes ISO/IEC 18004 QR matrices (Versions 1â€“10, ECC Level M), and renders crisp 1-bit grayscale PNG images (`Vec<u8>`) in microseconds across native targets and `wasm32-unknown-unknown` (Cloudflare Workers).

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * `#![forbid(unsafe_code)]`, zero runtime crate dependencies (`[dependencies]` empty), Rust 2024 edition (`rustc 1.100+`), compiling cleanly for native x86_64/ARM64 and `wasm32-unknown-unknown`.
  * Validate & normalize Singapore personal mobile numbers (`+65` + 8 digits starting with `8` or `9`) and ACRA UENs (9-char business, 10-char local company, 10-char other entity + optional 3-char suffix).
  * Build EMVCo MPM / SGQR PayNow TLV payloads (`Tag 00` through `Tag 63` CRC-16/CCITT-FALSE) with zero unnecessary heap allocations (`String::with_capacity`).
  * Generate ISO/IEC 18004 QR matrices (Byte mode, ECC Level M, Versions 1â€“10 covering up to 213 ASCII bytes â€” PayNow payloads are 110â€“185 bytes) with full GF(256) Reed-Solomon, BCH(15,5) format info, BCH(18,6) version info (v7â€“v10), and 8-mask N1â€“N4 penalty scoring.
  * Render scannable 1-bit grayscale PNGs using pure-Rust stored-block zlib + Adler-32 + IEEE CRC-32 (zero native/C deps).
  * Provide a privacy-safe proxy masking helper (`+65 **** 5678`, `******345A`) and redact raw proxies from all `Display`/`Debug` error messages.
* **Non-Goals:** Multi-scheme SGQR stickers (NETS/GrabPay), embedded center logos, runtime QR decoding (verified in integration tests using independent MIT/Apache dev-only PNG + QR decoder crates `png` and `rqrr`, or a strict independent structural + bit-level verifier if offline).
* **Anti-Goals:** Shipping a QR missing v7â€“v10 version info bits, panicking on malformed input, or leaking raw mobile numbers in error strings or `Debug` logs.

## 2. Exact Protocol & Data Specifications

### A. Proxy Validation & Normalization (`src/proxy.rs`)
* **Mobile (`PayNowProxy::Mobile(String)` or struct `{ kind: ProxyKind, value: String }`):** Strip ASCII whitespace and `-`. Accept `8`/`9` + 7 digits, `65` + `8`/`9` + 7 digits, or `+65` + `8`/`9` + 7 digits. Reject landlines (`6xxxxxxx`), non-SG prefixes, or wrong lengths. Normalize strictly to `+65XXXXXXXX` (11 ASCII bytes).
* **UEN (`ProxyKind::Uen`):** Trim & ASCII-uppercase. Accept official ACRA 9/10-char UEN formats with optional 0..=3 alphanumeric suffix:
  * 9-char business: `8 digits + 1 ASCII uppercase letter` (+ 0..=3 `[A-Z0-9]`)
  * 10-char local company: `(19|20) + 7 digits + 1 ASCII uppercase letter` (+ 0..=3 `[A-Z0-9]`)
  * 10-char other entity: `[TSR] + 2 digits + 2 ASCII uppercase letters + 4 digits + 1 ASCII uppercase letter` (+ 0..=3 `[A-Z0-9]`)
* **Masking:** Mobile `+6591234567` â†’ `+65 **** 4567`; UEN `201912345A` â†’ `******345A` (all leading chars replaced by `*`, preserving last 4 chars).
* **Privacy:** Custom `Debug` on `PayNowProxy` prints the masked form (never raw digits). Error type `PayNowError` never stores or formats raw proxy input.

### B. EMVCo / PayNow TLV Payload (`src/payload.rs`)
Every field uses `ID(2 digits) + LEN(2 digits, zero-padded byte length) + VALUE(ASCII)`:
* `00`: `01`
* `01`: `12` when `amount_cents.is_some()`, `11` when `None`
* `26` (PayNow MAI):
  * `00`: `SG.PAYNOW`
  * `01`: `0` (mobile) or `2` (UEN)
  * `02`: normalized proxy value
  * `03`: `0` (fixed) or `1` (editable; forced `1` when `amount_cents.is_none()`)
  * `04` (optional): `YYYYMMDD` (8 ASCII digits, real calendar-validated civil date including leap years)
* `52`: `0000`
* `53`: `702` (SGD)
* `54` (optional): integer `amount_cents` (`1..=99_999_999`) formatted as `dollars.cents` (e.g. `3.50`, `120.00`)
* `58`: `SG`
* `59`: `merchant_name` â€” sanitized printable ASCII `[A-Za-z0-9 ._-]`, trimmed, max 25 bytes, defaults to `"NA"` if empty
* `60`: `Singapore`
* `62` (optional, omitted if `reference` is empty after sanitization):
  * `01`: `reference` â€” sanitized ASCII `[A-Za-z0-9._-]`, max 25 bytes
* `63`: `04` + 4 uppercase hex digits of **CRC-16/CCITT-FALSE** (`poly=0x1021`, `init=0xFFFF`, no reflection, `xorout=0x0000`) computed over payload up to and including `"6304"`.

### C. QR Matrix & 1-Bit PNG Renderer (`src/qr_matrix.rs`, `src/png.rs`)
* **QR Encoding:** ISO/IEC 18004 Byte mode, ECC Level **M**, auto-select smallest Version `1..=10` fitting UTF-8/ASCII byte length (`<= 213` bytes). Must place finder patterns, separators, timing patterns, alignment patterns (v2â€“v10), dark module `(4*v+9, 8)`, BCH(15,5) format bits XOR `0x5412`, **BCH(18,6) version info blocks for v7â€“v10**, GF(256) `0x11D` Reed-Solomon interleaved blocks, pad bytes `0xEC`/`0x11`, and full 8-mask penalty scoring (rules N1â€“N4).
* **PNG Output:** Quiet zone default `4` modules (`0..=16`), default `scale = 8` px/module (`1..=32`), 1-bit grayscale PNG (`bit_depth=1, color_type=0`, white=`1`, black=`0`), pure-Rust stored-block zlib (Adler-32 + 65,535-byte stored blocks) + IEEE CRC-32 (`IHDR`, `IDAT`, `IEND`).

## 3. Public Rust API Surface (`crates/paynow-qr/src/lib.rs`)
* `ProxyKind`, `PayNowProxy`, `PayNowError`
* `PayNowProxy::parse(input: &str) -> Result<Self, PayNowError>`
* `PayNowProxy::mask(&self) -> String`
* `crc16_ccitt_false(input: &[u8]) -> u16` / `format_crc16(crc: u16) -> String`
* `PayNowPayloadOptions<'a>`, `build_paynow_payload(opts: &PayNowPayloadOptions<'_>) -> Result<String, PayNowError>`
* `QrMatrix`, `encode_qr_matrix(data: &[u8]) -> Result<QrMatrix, PayNowError>`
* `PngOptions`, `render_qr_png(matrix: &QrMatrix, opts: PngOptions) -> Result<Vec<u8>, PayNowError>`
* `GeneratedPayNowQr`, `generate_paynow_qr_png(opts: &PayNowPayloadOptions<'_>, png_opts: PngOptions) -> Result<GeneratedPayNowQr, PayNowError>`
