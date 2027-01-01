# Cenvy

> PayNow is a registered trademark of The Association of Banks in Singapore (ABS). Cenvy is an independent clean-room project, not affiliated with or endorsed by ABS or any bank.

A fast, clean-room **Rust** Telegram bot for friends in Singapore who share recurring subscriptions (like Spotify Family, Netflix, or iCloud). Cenvy bills each member on schedule, delivers a private locked-amount **PayNow QR** inside the group, sends polite automated reminders until settled, and maintains an integer-cent running ledger with pay-ahead credit and arrears carry-over.

## Workspace Sub-Projects

| # | Crate | Responsibility | Status |
| :-: | :--- | :--- | :--- |
| 1 | `crates/paynow-qr` | Zero-runtime-dependency, `#![forbid(unsafe_code)]` EMVCo/SGQR PayNow TLV + ISO/IEC 18004 QR (v1–v10 ECC-M) + 1-bit PNG renderer (~220 µs in release) | Complete (33/33 tests) |
| 2 | `crates/ledger-core` | Zero-I/O SGT calendar math, integer-cent splitting, pay-ahead/arrears ledger, claim transitions, escalating reminders, AI receipt verifier | Complete (39/39 tests) |
| 3 | `crates/storage` | SQLite / Cloudflare D1 repository, AES-256-GCM proxy encryption, idempotent outbox, PDPA `/export` & `/forget` | Complete (28/28 tests) |
| 4 | `crates/telegram-bot` | Telegram Bot API 10.5 client, Privacy-Mode-ON setup, ephemeral PayNow QR photos, 2-step settlement, outbox scheduler, AI receipt seam | Complete (49/49 tests) |
| 5 | `crates/runtime` | Dual-target runtime: $0/mo Cloudflare Workers WASM + portable native Axum/SQLite single binary | Planned |

## Running Tests

```bash
cargo test --workspace
cargo test --workspace --release -- --nocapture
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

## Architecture & Specs

See [`docs/superpowers/specs/2027-01-01-master-research-and-architecture.md`](docs/superpowers/specs/2027-01-01-master-research-and-architecture.md) and the per-sub-project specs & plans under `docs/superpowers/`.
