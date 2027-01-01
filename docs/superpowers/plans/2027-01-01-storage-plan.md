# `crates/storage` Implementation Plan (Rust)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the clean-room, `#![forbid(unsafe_code)]` Rust storage crate (`storage`) with pure-Rust AES-256-GCM PayNow proxy encryption, a zero-ORM `SqlExecutor` abstraction + bundled `rusqlite` adapter, SQLite/D1 migrations, idempotent `CenvyRepository`, outbox queue, setup sessions, and PDPA `/export` & `/forget`.

**Architecture:** Five modules under `crates/storage/src/`: `error.rs`, `crypto.rs` (`ProxyCipher`), `executor.rs` (`SqlValue`, `SqlRow`, `SqlStatement`, `SqlExecutor`, plus `sqlite.rs` behind `feature = "sqlite"`), `migrations.rs` (wrapping `migrations/0001_initial.sql`), and `repository.rs` (`CenvyRepository<E>`), re-exported from `lib.rs`.

**Tech Stack:** Rust 2024, `ledger-core`, `paynow-qr`, `aes-gcm` (0.10), `base64` (0.22), `serde` + `serde_json` (1), optional `rusqlite` (0.32, `bundled`, default feature `sqlite`). All MIT/Apache-2.0.

**Spec:** [docs/superpowers/specs/2027-01-01-storage-design.md](../specs/2027-01-01-storage-design.md)

## Global Constraints

- `#![forbid(unsafe_code)]` at crate root; MIT/Apache-2.0 dependencies only (zero GPL/AGPL).
- Zero panics (`unwrap`/`expect` forbidden in library code); all SQL queries strictly parameterized (`?` placeholders — never string-formatted user input).
- PayNow proxies are never stored in plaintext and never appear in `Debug`/`Display` error messages; AES-256-GCM binds `chat:{chat_id}` as AAD with a fresh random 12-byte IV per encryption.
- Idempotency enforced by SQLite constraints (`UNIQUE(plan_id, cycle_key)`, partial unique index `idx_claims_one_pending`, `UNIQUE(dedupe_key)` on `outbox_messages`).
- Multi-row mutations (`record_cycle_with_debits`, `apply_claim_transition`, `forget_user`) execute atomically via `SqlExecutor::batch`.

## Review Focus

- **Cross-chat ciphertext transplant attack:** Decrypting an encrypted PayNow proxy from `chatA` using `chatB` as AAD must return `Err(StorageError::Crypto)` (pinned in Task 1).
- **Double-billing when a Cron tick runs twice:** Calling `record_cycle_with_debits` twice with the same `(plan_id, cycle_key)` must be idempotent (`created: false`, zero duplicate debits) (pinned in Task 3).
- **Double-tap "I Paid" race condition:** Calling `create_pending_claim` twice for the same `(plan_id, member_user_id)` must return `Ok(false)` cleanly via the partial unique index without corrupting the first claim (pinned in Task 3).
- **PDPA `/forget` while still hosting an active plan:** `forget_user` must return `ForgetResult::BlockedByActivePlans` when the user hosts an `'active'` plan, and succeed after archiving—wiping `paynow_proxy_enc`, anonymizing `users.display_name = "Former Member"`, clearing `username`, and disabling `dm_enabled` (pinned in Task 4).
- **Expired setup session resurrection:** `get_setup_session` must return `Ok(None)` when `expires_at <= now_iso` (pinned in Task 4).

---

### Task 1: Crate Scaffold, `StorageError` & Pure-Rust AES-256-GCM `ProxyCipher`

**Files:**
- Create: `crates/storage/Cargo.toml`
- Create: `crates/storage/src/error.rs`
- Create: `crates/storage/src/crypto.rs`
- Create: `crates/storage/src/lib.rs`
- Test: `crates/storage/tests/crypto_tests.rs`

**Interfaces:**
- Consumes: `aes-gcm`, `base64`
- Produces:
  ```rust
  #[derive(Debug)]
  pub enum StorageError {
      Crypto,
      UniqueViolation,
      NotFound,
      InvalidData(String),
      Database(String),
  }
  pub struct ProxyCipher { /* custom Debug prints "ProxyCipher(<redacted>)" */ }
  impl ProxyCipher {
      pub fn from_base64_key(key_b64: &str) -> Result<Self, StorageError>;
      pub fn from_raw_key(key: &[u8; 32]) -> Self;
      pub fn encrypt(&self, plaintext_proxy: &str, chat_id: &str) -> Result<String, StorageError>;
      pub fn decrypt(&self, encoded: &str, chat_id: &str) -> Result<String, StorageError>;
  }
  ```

- [ ] **Step 1: Create `crates/storage/Cargo.toml` and failing `crates/storage/tests/crypto_tests.rs`**
- [ ] **Step 2: Verify RED (`cargo test -p storage --test crypto_tests`)**
- [ ] **Step 3: Implement `error.rs`, `crypto.rs`, and `lib.rs`** (random 12-byte nonce via `aes_gcm::aead::OsRng`, AAD `format!("chat:{chat_id}")`, base64-encoded `nonce || ciphertext`).
- [ ] **Step 4: Verify GREEN (`cargo test -p storage && cargo clippy -p storage --all-targets -- -D warnings && cargo fmt --check`)**
- [ ] **Step 5: Commit (`feat(storage): scaffold crate with StorageError and AES-256-GCM ProxyCipher`)**

---

### Task 2: `SqlExecutor` Trait, Bundled `SqliteExecutor` & `0001_initial.sql` Migration

**Files:**
- Create: `crates/storage/migrations/0001_initial.sql`
- Create: `crates/storage/src/executor.rs`
- Create: `crates/storage/src/sqlite.rs` (feature-gated `#[cfg(feature = "sqlite")]`)
- Create: `crates/storage/src/migrations.rs`
- Modify: `crates/storage/src/lib.rs`
- Test: `crates/storage/tests/migrations_tests.rs`

**Interfaces:**
- Consumes: `StorageError`, `rusqlite` (optional feature `sqlite`)
- Produces:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum SqlValue { Null, Int(i64), Text(String) }
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct SqlRow(Vec<SqlValue>);
  impl SqlRow {
      pub fn new(cols: Vec<SqlValue>) -> Self;
      pub fn get_str(&self, idx: usize) -> Result<&str, StorageError>;
      pub fn get_opt_str(&self, idx: usize) -> Result<Option<&str>, StorageError>;
      pub fn get_i64(&self, idx: usize) -> Result<i64, StorageError>;
      pub fn get_opt_i64(&self, idx: usize) -> Result<Option<i64>, StorageError>;
  }
  #[derive(Debug, Clone)]
  pub struct SqlStatement { pub sql: &'static str, pub params: Vec<SqlValue> }
  pub trait SqlExecutor {
      fn query_all(&self, sql: &str, params: &[SqlValue]) -> impl Future<Output = Result<Vec<SqlRow>, StorageError>>;
      fn query_one(&self, sql: &str, params: &[SqlValue]) -> impl Future<Output = Result<Option<SqlRow>, StorageError>>;
      fn execute(&self, sql: &str, params: &[SqlValue]) -> impl Future<Output = Result<u64, StorageError>>;
      fn batch(&self, statements: &[SqlStatement]) -> impl Future<Output = Result<(), StorageError>>;
  }
  pub struct SqliteExecutor { /* Mutex<rusqlite::Connection> */ }
  impl SqliteExecutor {
      pub fn open_in_memory() -> Result<Self, StorageError>;
      pub fn open_file(path: impl AsRef<std::path::Path>) -> Result<Self, StorageError>;
  }
  pub const INITIAL_MIGRATION_STATEMENTS: &[&str];
  pub async fn run_migrations<E: SqlExecutor>(exec: &E) -> Result<(), StorageError>;
  ```

- [ ] **Step 1: Write `migrations/0001_initial.sql` (all 9 tables + `idx_claims_one_pending`) and failing `tests/migrations_tests.rs`**
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement `executor.rs`, `sqlite.rs` (mapping SQLite `UNIQUE` constraint errors to `StorageError::UniqueViolation`, wrapping `batch` in `BEGIN IMMEDIATE` / `COMMIT` / `ROLLBACK`), and `migrations.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test -p storage`, `cargo check -p storage --no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(storage): add SqlExecutor trait, bundled SqliteExecutor, and initial SQL migration`)**

---

### Task 3: `CenvyRepository` Core — Users, Encrypted Plans, Idempotent Cycles, Ledger & Claims

**Files:**
- Create: `crates/storage/src/repository.rs`
- Modify: `crates/storage/src/lib.rs`
- Test: `crates/storage/tests/repository_tests.rs`

**Interfaces:**
- Consumes: `SqlExecutor`, `ProxyCipher`, `ledger_core::*`, `paynow_qr::{PayNowProxy, ProxyKind}`
- Produces: `CenvyRepository<E: SqlExecutor>` with methods:
  `upsert_user`, `set_user_dm_enabled`, `get_user`, `create_plan`, `get_plan`, `get_decrypted_plan_proxy`, `list_plans_by_chat`, `list_active_plans_all`, `list_due_active_plans`, `update_plan`, `upsert_plan_member`, `set_member_snooze`, `list_plan_members`, `record_cycle_with_debits`, `get_latest_cycle`, `set_cycle_summary_message_id`, `append_ledger_entry`, `list_ledger_entries`, `create_pending_claim`, `get_claim`, `list_pending_claims`, `apply_claim_transition`.

- [ ] **Step 1: Write failing `tests/repository_tests.rs`** verifying encrypted proxy storage (plaintext absent from DB, round-trip decrypts), idempotent `record_cycle_with_debits`, pending-unique `create_pending_claim`, atomic `apply_claim_transition`, `set_user_dm_enabled`, `list_due_active_plans`, and `update_plan` (including proxy re-encryption).
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement `repository.rs` and export from `lib.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test -p storage`, `cargo check -p storage --no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(storage): implement CenvyRepository with encrypted proxies and idempotent writes`)**

---

### Task 4: Outbox Queue, Reminder Logs, Setup Sessions & PDPA `/export` + `/forget`

**Files:**
- Modify: `crates/storage/src/repository.rs`
- Modify: `crates/storage/src/lib.rs`
- Test: `crates/storage/tests/outbox_and_pdpa_tests.rs`

**Interfaces:**
- Produces additional methods on `CenvyRepository<E>`:
  `enqueue_outbox`, `claim_due_outbox`, `mark_outbox_sent`, `reschedule_outbox`, `record_reminder_sent`, `list_sent_reminder_offsets`, `save_setup_session`, `get_setup_session`, `delete_setup_session`, `export_chat_ledger`, `forget_user`, plus `ChatLedgerExport::to_csv()`.

- [ ] **Step 1: Write failing `tests/outbox_and_pdpa_tests.rs`** verifying outbox dedupe + backoff + max-attempt failure, reminder logs, setup session TTL expiry (`expires_at <= now_iso` returns `None`), `export_chat_ledger` JSON & CSV (never including encrypted/raw proxies!), and `forget_user` active-host guard + full erasure after archiving.
- [ ] **Step 2: Verify RED**
- [ ] **Step 3: Implement methods in `repository.rs` and export from `lib.rs`**
- [ ] **Step 4: Verify GREEN (`cargo test --workspace`, `cargo check -p storage --no-default-features`, clippy, fmt)**
- [ ] **Step 5: Commit (`feat(storage): add idempotent outbox, setup sessions, and PDPA export/forget`)**
