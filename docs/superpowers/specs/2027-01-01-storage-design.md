# Sub-Project 3 Design Spec: `packages/storage`

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Database repository interfaces, SQLite / Cloudflare D1 migrations & implementation, Web Crypto AES-256-GCM encryption for PayNow proxies, an idempotent outbox queue for subrequest-safe Cron delivery, and PDPA erasure/export operations.

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * Run cleanly on **Cloudflare D1** (SQLite dialect) in production AND on **in-memory / file SQLite** (Node 22+ built-in `node:sqlite` or standard SQLite driver adapter) in unit/integration tests with identical SQL migrations.
  * Encrypt every stored PayNow proxy (`+65XXXXXXXX` / UEN) with **Web Crypto AES-256-GCM** using a 256-bit master key + per-record random 96-bit IV + `chat_id` Associated Authenticated Data (AAD) so ciphertext cannot be swapped across chats.
  * Enforce **idempotency at the database constraint level**:
    * `UNIQUE(plan_id, cycle_key)` on `billing_cycles` (prevents double-billing on Cron retries).
    * `UNIQUE(plan_id, member_user_id)` partial index on `payment_claims WHERE status = 'pending'` (prevents double-tap duplicate claims).
    * `UNIQUE(dedupe_key)` on `outbox_messages` (prevents duplicate billing/reminder pings).
  * Support **batched D1 queries** (`batch()`) so Cron ticks stay well below Cloudflare Workers Free's 50-subrequest limit.
  * Implement **PDPA `/forget`** (deletes user's encrypted proxies, removes from active rosters or anonymizes historical display names to `Former Member`) and **`/export`** (complete JSON + CSV ledger dump).
* **Non-Goals:** PostgreSQL/ORM bloat (raw parameterized SQL keeps Workers bundle tiny and subrequests explicit), storing bank credentials or receipt image binaries (store only Telegram `file_id` if a receipt photo is attached).
* **Anti-Goals:** Storing plaintext phone numbers in SQLite, string-interpolated SQL, or silent non-atomic multi-row writes.

## 2. Approaches Considered
1. **Drizzle ORM + D1** â€” Nice ergonomics, adds bundle/abstraction layer and obscures exact query counts against the 50-subrequest ceiling.
2. **Thin `SqlExecutor` interface + raw parameterized SQL migrations + `D1` & `node:sqlite` adapters** *(Recommended & Selected)* â€” Zero runtime ORM dependencies, exact control over every query and `batch()` call, zero-config fast tests using Node 26's built-in `node:sqlite` (`DatabaseSync`), and clean migration path to Postgres later if ever needed.

## 3. Database Schema (Migration `0001_initial.sql`)
Tables:
1. `users`: `telegram_user_id TEXT PRIMARY KEY`, `display_name TEXT NOT NULL`, `username TEXT`, `dm_enabled INTEGER NOT NULL DEFAULT 0`, `privacy_accepted_at TEXT`, `created_at TEXT NOT NULL`, `updated_at TEXT NOT NULL`.
2. `plans`: `id TEXT PRIMARY KEY`, `chat_id TEXT NOT NULL`, `name TEXT NOT NULL`, `host_user_id TEXT NOT NULL`, `paynow_proxy_type TEXT NOT NULL CHECK(paynow_proxy_type IN ('mobile','uen'))`, `paynow_proxy_enc TEXT NOT NULL` (base64 `iv || ciphertext`), `paynow_proxy_mask TEXT NOT NULL`, `total_cents INTEGER NOT NULL CHECK(total_cents > 0)`, `cadence TEXT NOT NULL`, `anchor_day INTEGER NOT NULL CHECK(anchor_day BETWEEN 1 AND 31)`, `rounding_mode TEXT NOT NULL`, `host_participates INTEGER NOT NULL DEFAULT 1`, `reminder_days_json TEXT NOT NULL`, `next_bill_date TEXT NOT NULL`, `cycle_count INTEGER NOT NULL DEFAULT 0`, `status TEXT NOT NULL DEFAULT 'active'`, `created_at TEXT NOT NULL`, `updated_at TEXT NOT NULL`.
3. `plan_members`: `plan_id TEXT NOT NULL`, `user_id TEXT NOT NULL`, `status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','paused','removed'))`, `snoozed_until TEXT`, `joined_at TEXT NOT NULL`, `updated_at TEXT NOT NULL`, `PRIMARY KEY (plan_id, user_id)`.
4. `billing_cycles`: `id TEXT PRIMARY KEY`, `plan_id TEXT NOT NULL`, `cycle_key TEXT NOT NULL`, `due_date TEXT NOT NULL`, `total_cents INTEGER NOT NULL`, `cycle_index INTEGER NOT NULL`, `summary_message_id INTEGER`, `created_at TEXT NOT NULL`, `UNIQUE(plan_id, cycle_key)`.
5. `ledger_entries`: `id TEXT PRIMARY KEY`, `plan_id TEXT NOT NULL`, `cycle_id TEXT`, `member_user_id TEXT NOT NULL`, `kind TEXT NOT NULL CHECK(kind IN ('debit','payment_confirmed','credit_prepay','adjustment','one_off_debit'))`, `amount_cents INTEGER NOT NULL`, `note TEXT`, `actor_user_id TEXT NOT NULL`, `created_at TEXT NOT NULL`.
6. `payment_claims`: `id TEXT PRIMARY KEY`, `plan_id TEXT NOT NULL`, `member_user_id TEXT NOT NULL`, `amount_cents INTEGER NOT NULL CHECK(amount_cents > 0)`, `proof_file_id TEXT`, `status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','confirmed','rejected','cancelled'))`, `reviewed_by TEXT`, `created_at TEXT NOT NULL`, `reviewed_at TEXT`. Partial unique index `idx_claims_one_pending ON payment_claims(plan_id, member_user_id) WHERE status = 'pending'`.
7. `reminder_logs`: `plan_id TEXT NOT NULL`, `cycle_id TEXT NOT NULL`, `member_user_id TEXT NOT NULL`, `offset_days INTEGER NOT NULL`, `sent_at TEXT NOT NULL`, `PRIMARY KEY (cycle_id, member_user_id, offset_days)`.
8. `outbox_messages`: `id TEXT PRIMARY KEY`, `dedupe_key TEXT NOT NULL UNIQUE`, `chat_id TEXT NOT NULL`, `method TEXT NOT NULL`, `payload_json TEXT NOT NULL`, `status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','sent','failed'))`, `attempts INTEGER NOT NULL DEFAULT 0`, `next_attempt_at TEXT NOT NULL`, `last_error TEXT`, `created_at TEXT NOT NULL`, `sent_at TEXT`.
9. `setup_sessions`: `key TEXT PRIMARY KEY` (`<chatId>:<userId>`), `flow TEXT NOT NULL`, `state_json TEXT NOT NULL`, `expires_at TEXT NOT NULL` â€” replaces Cloudflare Durable Objects so **Workers Free ($0/mo)** works with zero paid add-ons!

## 4. Public API Surface
* `ProxyCipher` (`encryptProxy(proxy, chatId): Promise<string>`, `decryptProxy(enc, chatId): Promise<string>`)
* `SqlExecutor` interface (`all`, `first`, `run`, `batch`) + `createD1Executor(db: D1Database)` + `createNodeSqliteExecutor(db)`
* `runMigrations(exec: SqlExecutor): Promise<void>`
* `CenvyRepository` (clean methods for Users, Plans, Members, Cycles, Ledger, Claims, Reminders, Outbox, SetupSessions, `exportChatLedger(chatId)`, `forgetUser(userId)`)
