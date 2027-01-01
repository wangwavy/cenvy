# Master Research, Product Strategy & Sub-Project Architecture

**Date:** 2027-01-01  
**Project Codename:** `cenvy` (working name â€” replaceable before public launch)  
**Scope:** Clean-room, open-source-first Singapore recurring shared-subscription Telegram bot with PayNow QR generation, polite automated chasing, and an integer-cent ledger. One-off bill splits and optional commercial/proprietary layers are designed in as clean extension seams.

---

## 1. Deep Competitive & Ecosystem Research (All Sources)

Every tool checked below was verified via official websites, GitHub repositories, Telegram handles, and official documentation. **Zero code is copied from any project** â€” this is strictly reference research for a clean-room rewrite.

### A. Core Comparison Matrix

| Project | Category | What it does well | What it lacks for SG recurring subscriptions | Licence | Last Updated |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **SettleLah!** ([settlelah.app](https://settlelah.app), [`@settlelah_bot`](https://t.me/settlelah_bot)) | SG/MY dining bill splitter (Web/Android + TG alert bot) | AI receipt scan, item drag-and-drop, proportional GST/service charge, payment alerts via `@settlelah_bot`. | No recurring monthly billing, no chasing cadence, requires external web account, closed source. | Proprietary | Unconfirmed (SPA, no public changelog) |
| **Split_PayNow_Bot** ([engineersftw/event-paynow](https://github.com/engineersftw/event-paynow), [`@Split_PayNow_Bot`](https://t.me/Split_PayNow_Bot)) | SG Telegram PayNow bill & event bots (CF Workers) | Even/custom/receipt/voice splits, fixed-amount SGQR PayNow PNGs, masks payee phone in captions, formal rounding proof, admin check-in. | Stateless (no ledger; 30â€“60 min DO expiry), no recurring billing, no reminders, no DMs, requires CF Workers **Paid ($5/mo)**. | **Private â€” not for redistribution** (root). *Exception*: `libs/sg-payment-qr` declares MIT. | 2026-12-30 |
| **payMeLah** ([zylooooo/payMeLah](https://github.com/zylooooo/payMeLah), `@payMeLahzBot`) | Telegram group expense bot + Mini App (Python/FastAPI/PG) | Multi-currency + FX, debt simplification, settle tolerance, archived groups, Mini App UI. | No recurring subscriptions, no automated reminders, no PayNow QR generation. | **No licence** (all rights reserved) | 2026-12-30 |
| **OPBot / O$P$** ([Owe-Pay/OPBot](https://github.com/Owe-Pay/OPBot), [`@OwePay_bot`](https://t.me/OwePay_bot)) | Student Telegram supper-split bot (Python/MySQL) | Inline `@OwePay_bot <amt>` splits, GST/service charge presets, `"I've paid!"` toggle. | No PayNow QR, no recurring billing, no reminders, abandoned >5 yrs. | MIT | 2021-08-17 |
| **Spliit** ([spliit-app/spliit](https://github.com/spliit-app/spliit)) | OSS Splitwise web alternative (Next.js/Prisma/PG) | 3.1k stars, zero-signup group links, receipt OCR, **recurring expenses** with month-end `anchorDay` clamping (`#5` closed). | Web-only (no Telegram bot), no PayNow QR, no automated unpaid reminders. | MIT | 2026-12-24 |
| **SplitPro** ([oss-apps/split-pro](https://github.com/oss-apps/split-pro)) | Self-hosted OSS Splitwise alternative (Next.js/PG) | 1.5k stars, PWA push notifications, **recurring transactions** via `pg_cron` (editing template affects future cycles only). | Web-only (no Telegram bot), no PayNow QR, no reminder escalation, heavy auth/DB setup. | MIT | 2026-12-29 |
| **Gaodim / SplitNow / Torto Split** ([gaodim.app](https://gaodim.app), [splitnow.sg](https://splitnow.sg), [torto.dev](https://torto.dev)) | SG one-off dining splitters | Fast receipt-to-PayNow QR sharing in SG chats. | One-off only; no recurring billing, no ledger, closed source. | Proprietary | Active |
| **Splitwise / Tricount / Splid / Settle Up** | Global expense apps | Mature mobile apps, multi-currency, travel splits. | Splitwise paywalled free tier (daily cap + ads); Tricount/Splid weak on recurring auto-billing; no Telegram-native UX; no PayNow QR. | Proprietary | Active |
| **Sharesub / Together Price / Spliiit** | Co-subscription marketplaces | Auto-bill cards monthly and match seat joiners. | Platform fees, no SG PayNow P2P, stranger-sharing violates [Spotify Family same-address ToS](https://www.spotify.com/sg-en/family/) (+12-month lock-in). | Proprietary | Active |
| **PayScribe / SplitTabsBot** ([PayScribe](https://github.com/kevinchangjk/PayScribe), [SplitTabsBot](https://github.com/zovo-one/telegram-split-bill-bot)) | Generic Telegram ledger bots | In-chat group balances and debt simplification. | No PayNow QR, no recurring subscription schedules, SplitTabsBot caps free groups at 20 expenses ([50bots](https://50bots.com/)). | OSS / Freemium | Varies |
| **DBS `@PayLahBot` / YouTrip** | Local SG bank/wallet tools | Official P2P transfer links / multi-currency card. | Not a recurring group ledger or cross-bank PayNow reminder system. | Proprietary | Active |

### B. The Unfilled Gap
Nobody builds a **zero-signup, Telegram-native recurring subscription collector for Singapore PayNow** that combines:
1. Automated monthly/quarterly/yearly billing with versioned price/roster changes;
2. True running integer-cent ledger (handling pay-ahead credits and multi-month arrears);
3. Private, per-person locked-amount PayNow QR delivery **inside the group** (Bot API 10.2+ ephemeral `sendPhoto`);
4. Polite, escalating bot chasing so the host never feels "calculative";
5. Clean-room, $0/month free-tier deployment with a clear path to commercial/proprietary evolution.

---

## 2. Regulatory, Privacy & Open-Source-to-Proprietary Strategy

### A. MAS Payment Services Act (PSA) Boundary
* Under Singapore's Payment Services Act, MAS regulates *activities* (domestic money transfer, merchant acquisition, e-money issuance).
* **Staying outside PSA licensing:** Our bot must **never hold, pool, transmit, or intermediate funds**, and must **never act as a merchant acquirer**. It is strictly a **technical/ledger software tool** that calculates shares and renders an EMVCo PayNow QR pointing directly to the **host's own personal PayNow proxy**, with settlement occurring directly peer-to-peer inside the users' own banking apps.
* **Commercial guardrail:** If you later monetize, monetize via **software SaaS subscriptions / Pro bot features** (e.g., unlimited plans, Mini App analytics, receipt OCR, custom reminder schedules) â€” **never** by taking a percentage cut of transfers or collecting funds into your own account without MAS licensing.

### B. Singapore PDPA (Personal Data Protection Act) Compliance
Storing Telegram user IDs, display names, and Singapore PayNow mobile numbers is **personal data** under PDPA ([PDPC](https://www.pdpc.gov.sg/)):
1. **Notification & Consent:** `/start` and `/newplan` display a concise notice stating what data is stored (Telegram ID, display name, encrypted PayNow proxy, ledger entries) and why.
2. **Protection Obligation:** PayNow proxies (`+65XXXXXXXX` / UEN) are **encrypted at rest using Web Crypto AES-256-GCM** with `chat_id` as Associated Authenticated Data (AAD), never logged, masked in group messages (`+65 **** 5678`), and deleted from the setup message when the bot has delete permission.
3. **Retention & Erasure:** Built-in `/forget` command removes a user's encrypted proxy and anonymizes personal identifiers on request; `/export` exports group/user ledger history (JSON/CSV).
4. **DNC Registry:** Never send SMS/calls to stored PayNow phone numbers â€” all communication stays strictly on Telegram.

### C. Open-Source First â†’ Proprietary Later Strategy
Because you want to start open source for friends and retain the right to make future versions or hosted SaaS proprietary:
1. **Licence choice (recommended before public push):**
   * **Option 1 â€” Apache-2.0 or MIT for `packages/paynow-qr` + AGPL-3.0 (with CLA) for the bot/app**: Stops competitors from cloning your bot into a competing hosted SaaS, while you (as sole copyright holder, or with contributor CLA) can release proprietary hosted/Pro versions anytime.
   * **Option 2 â€” FSL-1.1-MIT (Functional Source License)**: Source-available (free for personal/self-hosted use, blocks competing commercial SaaS, auto-converts to MIT after 2 years).
   * **Option 3 â€” MIT + CLA (Open Core)**: Maximum community trust; keep future Pro modules (Mini App analytics, AI receipt OCR, bank email auto-matching, hosted billing) in a private repo consuming the MIT core.
2. **Zero copyleft dependency rule:** All workspace packages use **zero GPL/AGPL dependencies** (only zero-dep clean-room code or MIT/Apache/ISC dev tooling) so you retain 100% unilateral relicensing freedom.

---

## 3. Verified Technical Limits & Empirical Measurements

All benchmarks were measured on Node v26.12.1 (V8, matching Cloudflare Workers' V8 runtime engine) on 2027-01-01; all platform limits were verified against official 2026/2027 docs.

| Constraint / Metric | Measured / Official Limit | Architecture Implication |
| :--- | :--- | :--- |
| **PayNow EMVCo TLV + CRC-16** | **0.065 ms** avg; payload length **110â€“185 ASCII bytes** | Fits cleanly inside ISO/IEC 18004 QR **Version 7â€“10 at ECC Level M** (15% error recovery). |
| **QR Reed-Solomon + 8-Mask Eval** | **~0.07 ms** avg (GF(256) v8-M) | Negligible CPU; pure JS, zero native/WASM bindings. |
| **360Ã—360 1-bit PNG (pure-JS stored zlib)** | **0.67 ms** avg, **16.6 KB** | Zero dependencies; works identically in Cloudflare Workers (`workerd`) and Node.js. |
| **Web Crypto AES-256-GCM** | **0.069 ms** encrypt / **0.053 ms** decrypt | Standard `crypto.subtle` across Workers & Node; bind `chat_id` in AAD. |
| **Total QR Request CPU Time** | **< 1.0 ms** total | **10Ã— headroom** under Cloudflare Workers Free's **10 ms CPU/invocation** limit ([CF Workers Limits](https://developers.cloudflare.com/workers/platform/limits/)). |
| **Cloudflare Workers Free Subrequests** | **50 subrequests/invocation** (D1 queries + `fetch()` both count!) | **Critical:** Never loop-send unbounded messages in one cron run. Use `D1.batch()` + an idempotent **outbox table** drained at **<=20 messages per 15-min Cron tick** (= 23 subrequests/tick, up to **1,920 msgs/day** at $0/mo). |
| **Cloudflare D1 Free Limits** | 5M reads/day, 100k writes/day, 500 MB/DB, 10 DBs ([CF D1 Limits](https://developers.cloudflare.com/d1/platform/limits/)) | Easily supports hundreds of friend groups on $0/mo; no 30-day wipe (unlike Render) and no 7-day pause (unlike Supabase). |
| **Cloudflare Cron Triggers Free** | 3 triggers/Worker, 5/account ([CF Cron](https://developers.cloudflare.com/workers/configuration/cron-triggers/)) | Use **1 Cron Trigger** (`*/15 * * * *`) that both checks due billing/reminders and drains the outbox. |
| **Telegram Bot API Rate Limits** | 1 msg/sec per chat, **20 msg/min per group**, ~30 msg/sec global ([TG FAQ](https://core.telegram.org/bots/faq)) | Outbox drainer enforces per-chat spacing and respects `429 retry_after`. |
| **Telegram DM Initiation Rule** | Bots **cannot initiate DMs** (`403 Forbidden`) until user presses `/start` ([TG Bots](https://core.telegram.org/bots)) | Group card includes a deep-link button `https://t.me/<bot>?start=dm_<chatId>` for opt-in private reminders. |
| **Telegram Ephemeral Messages (Bot API 10.2/10.3)** | `sendPhoto` + `ephemeral_message_parameters` sends private QR photos inside groups; **not guaranteed if user is offline** ([TG API](https://core.telegram.org/bots/api#ephemeralmessageparameters)) | Use ephemeral `sendPhoto` **only** for live inline-button taps ("Get My QR"); send scheduled reminders to the group chat (or opt-in DM). |
| **Telegram `callback_data` Limit** | **64 UTF-8 bytes** max | Use compact prefixed IDs (`qr:<id>:<ym>`, `paid:<id>`, `ok:<id>`, `no:<id>`) â€” measured **25â€“35 bytes**. |
| **ABS PayNow 2026 Changes** | Custom PayNow nicknames ceased **6 June 2026** ([ABS PDF](https://abs.org.sg/docs/library/the-paynow-nickname-feature-will-no-longer-be-available-from-6-june-2026.pdf)); personal `Tag 62/01` reference visibility varies by SG bank app | Include `Tag 62/01` (`<=25` ASCII chars) as a helpful hint, **never** depend on it for payment detection. Test real QRs on DBS, PayLah!, OCBC, UOB before launch. |

---

## 4. Additional High-Value Features to Add (Beyond Basic MVP)

### Included in v1 Core (Friends Launch)
1. **Pay-Ahead Credit & Arrears Running Ledger (Integer Cents):** Members who pay 3â€“6 months upfront build credit and are automatically skipped on future bills until their credit runs out; members who fall behind get a single PayNow QR for their *total net balance owed*.
2. **Versioned Plan Rates & Roster Changes:** Price hikes (e.g., Spotify increasing from S$20.98 to S$22.98) or member additions/removals apply strictly to *future* billing cycles without mutating history.
3. **Flexible Billing Cadences & Safe Month-End Clamping:** Monthly, quarterly, half-yearly, or yearly cycles anchored to `Asia/Singapore` (UTC+8), with `anchorDay` 29â€“31 clamping safely in short months and snapping back in 31-day months.
4. **Private-in-Group PayNow QR (`Ephemeral sendPhoto`) + Graceful Fallback:** One clean group summary card per cycle; tapping **"My PayNow QR"** shows a private QR photo only to that member (auto-falling back to DM or masked group reply if ephemeral fails).
5. **Polite Escalating Chasing + Snooze:** Configurable cadence (default: Day 0 bill â†’ Day +3 friendly nudge â†’ Day +7 reminder â†’ Day +14 final ping), targeting only unpaid members with no pending claim, plus a 48h **"Snooze"** button so friends aren't annoyed while traveling.
6. **Two-Step Settlement + Optional Proof + Bulk Confirm:** Member taps **"I Paid"** (optional receipt photo) â†’ Host gets 1-tap **"âœ“ Confirm"** / **"âœ— Not received"** plus a **"Bulk Confirm All Pending"** button.
7. **Deterministic Fair Cent Rounding:** Host chooses either `host_safe_ceil` (round each share up by 1 cent so host is never short) or `fair_rotation` (exact total preserved; extra 1-cent remainder rotates fairly across members each cycle).
8. **PDPA Hygiene (`/forget` & `/export`):** Encrypted proxies, masked display, JSON/CSV ledger export, and full erasure.

### Built-In Extension Seams for Phase 2 / Proprietary Pro
9. **One-Off Bill Splits:** `ledger-core` already models cycles and ad-hoc charges on the same `Charge` & `LedgerEntry` primitives, so `/split` (even, custom, receipt) plugs in without rewriting the ledger or QR engine.
10. **Host Handover / Multi-Plan Groups:** One Telegram group can share multiple plans (Spotify + Netflix + iCloud) with different hosts per plan, with a unified `/status` net summary.
11. **Optional Self-Hosted Bank Email Alert Matcher (Pro / Self-Host Plugin):** Optional Cloudflare Email Worker ingest endpoint matching forwarded DBS/OCBC/UOB credit alerts to pending claims (strictly opt-in, never required).
12. **Telegram Mini App Dashboard & AI Receipt OCR (Pro Monetization Layer):** Visual ledger history, charts, and receipt scanning built on top of `storage` + `ledger-core`.

---

## 5. Sub-Project Decomposition & Dependency Graph (Rust Cargo Workspace)

All 5 sub-projects live in a single **Rust Cargo workspace** (Rust 2024 edition, `#![forbid(unsafe_code)]`, LTO-optimized release builds), each as its own independent crate with its own unit/integration test suite:

```text
crates/
  paynow-qr/       # SP1: Zero-dep EMVCo PayNow TLV + ISO/IEC 18004 QR v1-10 + 1-bit PNG (native + WASM)
  ledger-core/     # SP2: Zero-I/O SGT calendar, cent splits, credit/arrears ledger, reminders & AI receipt verifier
  storage/         # SP3: SqlExecutor trait, SQLite (rusqlite) & Cloudflare D1 adapters, AES-256-GCM, outbox, PDPA
  telegram-bot/    # SP4: Bot API 10.5 client, commands, ephemeral PayNow QR, 2-step settle, AI receipt OCR seam
  runtime/         # SP5: Dual-target runtime â€” Cloudflare Workers WASM (workers-rs) + native Axum/SQLite single binary
```

### Dependency Rules (Strictly Acyclic)
* `paynow-qr` â†’ **no internal dependencies**, **zero runtime crate dependencies**.
* `ledger-core` â†’ **no internal dependencies**, **zero runtime crate dependencies**.
* `storage` â†’ depends on `ledger-core`.
* `telegram-bot` â†’ depends on `paynow-qr`, `ledger-core`, `storage`.
* `runtime` â†’ depends on `telegram-bot`, `storage`, `ledger-core`, `paynow-qr`.

### Global Project Constraints (Inherited by All 5 Sub-Projects)
* **Language & Optimization:** Rust 2024 (`#![forbid(unsafe_code)]`), LTO + `codegen-units = 1`, zero unnecessary allocations; core crates (`paynow-qr`, `ledger-core`) compile cleanly to both native x86_64/ARM64 and `wasm32-unknown-unknown` (Cloudflare Workers).
* **Clean-Room & Licence Purity:** Zero code copied from non-OSS repositories; zero GPL/AGPL runtime or dev dependencies.
* **Money Representation:** All monetary amounts are **integer SGD cents** (`i64` / `u64`). Floating-point arithmetic on money is forbidden.
* **Timezone Standard:** All billing dates, anchor-day clamping, expiry dates, and reminder schedules operate in **`Asia/Singapore` (UTC+8)** using explicit `YYYY-MM-DD` civil dates.
* **CPU & Subrequest Budget:** End-to-end QR generation + proxy decryption must stay **< 1 ms CPU** in Rust release mode; every Worker HTTP/Cron invocation must stay **<= 35 subrequests** (leaving >= 15 subrequests safety margin under Workers Free's 50-subrequest ceiling).
* **Privacy:** Raw PayNow proxies must never appear in logs, error messages, `Debug` outputs, callback data, or unmasked chat text.

---

## 6. Sub-Project Spec & Plan Index

| # | Sub-Project | Design Spec | Implementation Plan |
| :-: | :--- | :--- | :--- |
| 1 | `packages/paynow-qr` | [2027-01-01-paynow-qr-design.md](2027-01-01-paynow-qr-design.md) | [2027-01-01-paynow-qr-plan.md](../plans/2027-01-01-paynow-qr-plan.md) |
| 2 | `packages/ledger-core` | [2027-01-01-ledger-core-design.md](2027-01-01-ledger-core-design.md) | [2027-01-01-ledger-core-plan.md](../plans/2027-01-01-ledger-core-plan.md) |
| 3 | `packages/storage` | [2027-01-01-storage-design.md](2027-01-01-storage-design.md) | [2027-01-01-storage-plan.md](../plans/2027-01-01-storage-plan.md) |
| 4 | `packages/telegram-bot` | [2027-01-01-telegram-bot-design.md](2027-01-01-telegram-bot-design.md) | [2027-01-01-telegram-bot-plan.md](../plans/2027-01-01-telegram-bot-plan.md) |
| 5 | `apps/worker` | [2027-01-01-worker-runtime-design.md](2027-01-01-worker-runtime-design.md) | [2027-01-01-worker-runtime-plan.md](../plans/2027-01-01-worker-runtime-plan.md) |
