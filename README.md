# Cenvy

> PayNow is a registered trademark of The Association of Banks in Singapore (ABS). Cenvy is an independent clean-room project, not affiliated with or endorsed by ABS or any bank.

A fast, clean-room **Rust** Telegram bot (`@CenvyBot`) for friends in Singapore who share recurring subscriptions (like Spotify Family, Netflix, or iCloud). Cenvy bills each member on schedule, delivers a private locked-amount **PayNow QR** inside the group, sends polite automated reminders until settled, and maintains an integer-cent running ledger with pay-ahead credit and arrears carry-over.

## Workspace Sub-Projects

| # | Crate | Responsibility | Status |
| :-: | :--- | :--- | :--- |
| 1 | `crates/paynow-qr` | Zero-runtime-dependency, `#![forbid(unsafe_code)]` EMVCo/SGQR PayNow TLV + ISO/IEC 18004 QR (v1–v10 ECC-M) + 1-bit PNG renderer (~220 µs in release) | Complete (34/34 tests) |
| 2 | `crates/ledger-core` | Zero-I/O SGT calendar math, integer-cent splitting, pay-ahead/arrears ledger, claim transitions, escalating reminders, AI receipt verifier | Complete (46/46 tests) |
| 3 | `crates/storage` | SQLite / Cloudflare D1 repository, AES-256-GCM proxy encryption, idempotent outbox, bounded activity logs, PDPA `/export` & `/forget` | Complete (53/53 tests) |
| 4 | `crates/telegram-bot` | Telegram Bot API 10.5 client, DM/group setup, private-in-group ephemeral replies & PayNow QRs, `copy_text`/share invite buttons, 1-tap nav, `/billnow`, 2-step settlement | Complete (117/117 tests) |
| 5 | `crates/runtime` | Dual-target runtime (`--no-default-features` WASM/Workers core + portable native Axum/SQLite binary, local `poll` mode, `cenvy` CLI, `Dockerfile`, and `wrangler.toml` template awaiting the `workers-rs` WASM shim) | Complete (35/35 tests) |

## Quick Start (Run `@CenvyBot` Locally)

1. Generate your local encryption key and webhook secret:
   ```bash
   cargo run --release -p runtime --bin cenvy -- keygen
   ```
2. Copy `.env.example` to `.env` (gitignored) and paste your `TELEGRAM_BOT_TOKEN` + generated `PROXY_ENCRYPTION_KEY_B64`.
3. Register the 12 Telegram bot commands:
   ```bash
   cargo run --release -p runtime --bin cenvy -- set-commands
   ```
4. Start local long-polling mode (no HTTPS domain or ngrok needed):
   ```bash
   cargo run --release -p runtime --bin cenvy -- poll
   ```
5. Or run the HTTP webhook server (`GET /health`, `POST /webhook`) + 15-minute scheduler:
   ```bash
   cargo run --release -p runtime --bin cenvy -- set-webhook https://your-domain.example/webhook
   cargo run --release -p runtime --bin cenvy -- serve
   ```
6. Optional — generate 4 PayNow QR test PNGs for manual verification on DBS digibank, DBS PayLah!, OCBC Digital, and UOB TMRW:
   ```bash
   cargo run --release -p runtime --bin cenvy -- generate-test-qrs --mobile +6591234567
   ```

## Running Tests

```bash
cargo test --workspace
cargo test --workspace --release
cargo test -p telegram-bot --no-default-features
cargo test -p runtime --no-default-features
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

## Architecture & Specs

See [`docs/superpowers/specs/2027-01-01-master-research-and-architecture.md`](docs/superpowers/specs/2027-01-01-master-research-and-architecture.md) and the per-sub-project specs & plans under `docs/superpowers/`.
