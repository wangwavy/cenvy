# Sub-Project 5 Design Spec: `apps/worker`

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Deployable $0/month Cloudflare Workers + D1 + Cron Trigger runtime wiring all 4 library sub-projects together, plus a lightweight Node.js local/self-host server adapter and deployment/verification tooling.

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * Run 100% on **Cloudflare Workers Free + D1 Free + 1 Cron Trigger** (`*/15 * * * *`) with zero paid Cloudflare features (no Durable Objects, no Queues, no Workflows).
  * Expose `POST /webhook` with constant-time validation of Telegram's `X-Telegram-Bot-Api-Secret-Token` header; return `401` on invalid secret and `200 OK` quickly on valid updates.
  * Expose `GET /health` returning `{ ok: true, service: 'cenvy', db: 'ok' }` (verifying D1 connectivity with `SELECT 1`).
  * Execute `scheduled()` Cron handler every 15 minutes:
    * Runs billing generation when SGT clock >= `09:00` (idempotent per `YYYY-MM` cycle key, so running every 15 min is safe and catches missed ticks!).
    * Drains up to **20** due `outbox_messages` per tick (<= 25 total subrequests â€” safely half of Workers Free's 50-subrequest limit).
    * Handles Telegram `429 Too Many Requests` by backing off `next_attempt_at` using `parameters.retry_after`, and marks permanent `403` DM blocks by flipping `dm_enabled = 0` and falling back to group delivery!
  * Provide a thin **Node.js HTTP + polling/cron adapter** (`apps/worker/src/node-server.ts`) so contributors (or a future proprietary VPS/Docker deployment) can run the exact same bot locally or on Oracle Always Free / Fly.io with zero vendor lock-in!
  * Include a **live bank-testing CLI script** (`scripts/generate-test-qrs.ts`) that renders real test PayNow QRs (mobile with/without `Tag 62/01` reference, fixed vs editable, with/without expiry) for manual verification on DBS digibank, PayLah!, OCBC Digital, and UOB TMRW before inviting friends.
* **Non-Goals:** Admin web dashboard / Mini App UI (Phase 2), GitHub Actions paid deployment secrets, Cloudflare Email Worker auto-matching (Phase 2).
* **Anti-Goals:** Leaking bot tokens or encryption keys in logs or `wrangler.toml`, using non-constant-time secret comparison, or exceeding Workers Free's 50 subrequest / 10 ms CPU budgets.

## 2. Approaches Considered
1. **Cloudflare Workers + Durable Objects + Queues** (like `event-paynow`) â€” Requires Workers Paid ($5/mo).
2. **Cloudflare Workers Free + D1 + 15-min Cron Outbox + Portable Node Adapter** *(Recommended & Selected)* â€” Strictly **$0/month** on Cloudflare Free, zero vendor lock-in (portable to Docker/VPS in minutes via the Node adapter), and handles up to ~1,920 notifications/day before ever needing a paid tier.

## 3. Environment & Security Configuration
* Secrets (via `wrangler secret put` / `.env` locally, never committed):
  * `TELEGRAM_BOT_TOKEN`
  * `TELEGRAM_WEBHOOK_SECRET` (32+ hex chars)
  * `PROXY_ENCRYPTION_KEY_B64` (32-byte random base64 AES-256-GCM key)
* Non-secret config (`wrangler.toml` vars):
  * `BOT_USERNAME` (for deep-link URLs)
  * `CRON_BATCH_LIMIT` (default `"20"`, clamped `1..25`)
  * `BILLING_HOUR_SGT` (default `"9"`)
* Constant-time secret check using Web Crypto HMAC or fixed-length XOR comparison on `Uint8Array`.

## 4. Public / HTTP Surface
* `POST /webhook` â€” Telegram webhook receiver (`X-Telegram-Bot-Api-Secret-Token` required).
* `GET /health` â€” Health check (`200` when D1 responds, `503` on DB failure).
* `scheduled(controller, env, ctx)` â€” Cron entrypoint calling `runScheduledTick`.
* `createNodeServer(config)` â€” Portable Node HTTP + `node:sqlite` + interval runner.
* `scripts/generate-test-qrs.ts` â€” Generates 4 bank-compatibility test PNGs into `./tmp-test-qrs/` for manual DBS/OCBC/UOB/PayLah! verification.
