# Sub-Project 3 Design Spec (Rust): `crates/storage`

**Parent Spec:** [Master Research & Architecture](2027-01-01-master-research-and-architecture.md)  
**Purpose:** Fast, zero-ORM, `#![forbid(unsafe_code)]` Rust persistence layer providing a generic `SqlExecutor` trait (monomorphized for both native bundled `rusqlite` and Cloudflare D1), SQLite schema migrations (`0001_initial.sql`), pure-Rust AES-256-GCM PayNow proxy encryption bound to `chat_id` AAD, idempotent cycle/claim/outbox persistence, ephemeral setup sessions, and PDPA `/export` & `/forget`.

---

## 1. Goals, Non-Goals & Anti-Goals
* **Goals:**
  * `#![forbid(unsafe_code)]`, Rust 2024, MIT/Apache-2.0 dependencies only (`aes-gcm`, `base64`, `serde`, `serde_json`, `ledger-core`, `paynow-qr`, plus optional `rusqlite` with `bundled` feature under `default = ["sqlite"]`).
  * Generic `CenvyRepository<E: SqlExecutor>` using native Rust 2024 RPITIT `Future` return types (zero `Box<dyn Future>` per query; compatible with both `Send` Tokio servers and `!Send` `wasm32` Cloudflare Workers).
  * Pure-Rust **AES-256-GCM** proxy cipher (`ProxyCipher`) with random 12-byte IV per encryption and `chat:{chat_id}` as Associated Authenticated Data (AAD); raw PayNow proxies are never stored in plaintext or echoed in `Debug`/`Display` errors.
  * Database-level idempotency constraints:
    * `UNIQUE(plan_id, cycle_key)` on `billing_cycles`.
    * Partial unique index `idx_claims_one_pending ON payment_claims(plan_id, member_user_id) WHERE status = 'pending'`.
    * `UNIQUE(dedupe_key)` on `outbox_messages`.
  * Atomic `batch(&[SqlStatement])` support matching Cloudflare D1 batch semantics (explicit transaction on SQLite).
  * Full **PDPA** support: `export_chat_ledger(chat_id)` (JSON-serializable struct + CSV renderer) and `forget_user(telegram_user_id, now_iso)` (blocks if user still hosts an `'active'` plan; otherwise wipes encrypted proxies on their archived plans, removes them from rosters, and anonymizes display name to `"Former Member"`).
* **Non-Goals:** Heavy ORMs (`diesel`/`sea-orm`), storing receipt image bytes (store only Telegram `file_id`), PostgreSQL dialect in v1.
* **Anti-Goals:** Plaintext mobile numbers in SQLite, SQL string interpolation, non-atomic multi-statement writes, or leaking key material/plaintext proxies in `Debug`.

## 2. Database Schema (`crates/storage/migrations/0001_initial.sql`)
9 core tables: `users`, `plans`, `plan_members`, `billing_cycles`, `ledger_entries`, `payment_claims` (+ partial unique index `idx_claims_one_pending`), `reminder_logs`, `outbox_messages`, `setup_sessions`. All monetary amounts stored as SQLite `INTEGER` cents; dates stored as `TEXT` (`YYYY-MM-DD` SGT civil dates or RFC-3339 UTC timestamps).

## 3. Public Rust API Surface (`crates/storage/src/lib.rs`)
* `StorageError` (`Display`, `Error`, `UniqueViolation` classification)
* `ProxyCipher` (`from_base64_key`, `encrypt(&str, &str)`, `decrypt(&str, &str)` — custom redacted `Debug`)
* `SqlValue`, `SqlRow`, `SqlStatement`, `SqlExecutor` trait
* `SqliteExecutor` (behind `#[cfg(feature = "sqlite")]`, `:memory:` & file-backed WAL mode with `foreign_keys = ON`)
* `INITIAL_MIGRATION_SQL`, `run_migrations(&E)`
* `CenvyRepository<E: SqlExecutor>` + typed record structs (`UserRecord`, `PlanRecord`, `BillingCycleRecord`, `OutboxMessageRecord`, `SetupSessionRecord`, `ChatLedgerExport`, `ForgetResult`, `CreatePlanInput`, `PlanPatch`, `RecordCycleInput`)
