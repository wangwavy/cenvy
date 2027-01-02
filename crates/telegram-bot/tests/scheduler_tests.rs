use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use ledger_core::{
    Cadence, CivilDate, ClaimStatus, LedgerEntry, LedgerEntryKind, MemberStatus, PaymentClaim,
    RoundingMode,
};
use paynow_qr::PayNowProxy;
use storage::{
    CenvyRepository, CreatePlanInput, OutboxMessageRecord, ProxyCipher, SqlExecutor, SqlRow,
    SqlStatement, SqlValue, SqliteExecutor, StorageError, run_migrations,
};
use telegram_bot::{
    AnswerCallbackQueryRequest, BotContext, CallbackAction, EditMessageTextRequest, IdGenerator,
    ScheduledTickOptions, SendDocumentRequest, SendMessageRequest, SendPhotoFileIdRequest,
    SendPhotoRequest, TelegramApi, TelegramApiError, TelegramMessage, TickStats, encode_callback,
    run_scheduled_tick,
};

const RAW_MOBILE: &str = "+6591234567";
const RAW_MOBILE_DIGITS: &str = "91234567";
const MASKED_MOBILE: &str = "+65 **** 4567";
const GROUP_CHAT_ID: &str = "-1001234567890";

/// `2026-04-01T00:45:00Z` = `2026-04-01T08:45:00+08:00` (before 09:00 SGT billing hour).
const T_0845_SGT_UNIX: i64 = 1_775_004_300;
const T_0845_SGT_ISO: &str = "2026-04-01T00:45:00Z";
/// `2026-04-01T01:00:00Z` = `2026-04-01T09:00:00+08:00`.
const T_0900_SGT_UNIX: i64 = 1_775_005_200;
const T_0900_SGT_ISO: &str = "2026-04-01T01:00:00Z";
/// `2026-04-01T01:00:11Z`
const T_0900_11_UNIX: i64 = 1_775_005_211;
const T_0900_11_ISO: &str = "2026-04-01T01:00:11Z";
/// `2026-04-01T01:00:12Z`
const T_0900_12_UNIX: i64 = 1_775_005_212;
const T_0900_12_ISO: &str = "2026-04-01T01:00:12Z";
/// `2026-04-01T01:01:00Z`
const T_0901_SGT_UNIX: i64 = 1_775_005_260;
const T_0901_SGT_ISO: &str = "2026-04-01T01:01:00Z";
/// `2026-04-01T01:15:00Z` = `2026-04-01T09:15:00+08:00`.
const T_0915_SGT_UNIX: i64 = 1_775_006_100;
const T_0915_SGT_ISO: &str = "2026-04-01T01:15:00Z";
/// `2026-04-04T01:00:00Z` = `2026-04-04T09:00:00+08:00` (Day +3).
const T_DAY3_0900_UNIX: i64 = 1_775_264_400;
const T_DAY3_0900_ISO: &str = "2026-04-04T01:00:00Z";
/// `2026-04-04T01:15:00Z`
const T_DAY3_0915_UNIX: i64 = 1_775_265_300;
const T_DAY3_0915_ISO: &str = "2026-04-04T01:15:00Z";
/// `2026-04-05T01:00:00Z` = `2026-04-05T09:00:00+08:00` (Day +4, still offset 3).
const T_DAY4_0900_UNIX: i64 = 1_775_350_800;
const T_DAY4_0900_ISO: &str = "2026-04-05T01:00:00Z";
/// `2026-04-05T01:15:00Z`
const T_DAY4_0915_UNIX: i64 = 1_775_351_700;
const T_DAY4_0915_ISO: &str = "2026-04-05T01:15:00Z";

struct SeqIdGen {
    counter: AtomicU64,
}

impl SeqIdGen {
    fn new() -> Self {
        Self {
            counter: AtomicU64::new(1),
        }
    }
}

impl IdGenerator for SeqIdGen {
    fn next_id(&self, prefix: &str) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{n}")
    }
}

struct CountingExecutor {
    inner: SqliteExecutor,
    batch_calls: AtomicUsize,
    dm_disable_calls: AtomicUsize,
}

impl CountingExecutor {
    fn open_in_memory() -> Self {
        Self {
            inner: SqliteExecutor::open_in_memory().expect("open sqlite"),
            batch_calls: AtomicUsize::new(0),
            dm_disable_calls: AtomicUsize::new(0),
        }
    }

    fn reset_batch_calls(&self) {
        self.batch_calls.store(0, Ordering::Relaxed);
    }

    fn batch_calls(&self) -> usize {
        self.batch_calls.load(Ordering::Relaxed)
    }

    fn reset_dm_disable_calls(&self) {
        self.dm_disable_calls.store(0, Ordering::Relaxed);
    }

    fn dm_disable_calls(&self) -> usize {
        self.dm_disable_calls.load(Ordering::Relaxed)
    }
}

impl SqlExecutor for CountingExecutor {
    async fn execute(&self, sql: &str, params: &[SqlValue]) -> Result<u64, StorageError> {
        if sql.contains("UPDATE users SET dm_enabled") {
            self.dm_disable_calls.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.execute(sql, params).await
    }

    async fn query_one(
        &self,
        sql: &str,
        params: &[SqlValue],
    ) -> Result<Option<SqlRow>, StorageError> {
        self.inner.query_one(sql, params).await
    }

    async fn query_all(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<SqlRow>, StorageError> {
        self.inner.query_all(sql, params).await
    }

    async fn batch(&self, statements: &[SqlStatement]) -> Result<Vec<u64>, StorageError> {
        self.batch_calls.fetch_add(1, Ordering::Relaxed);
        let dm_updates = statements
            .iter()
            .filter(|stmt| stmt.sql.contains("UPDATE users SET dm_enabled"))
            .count();
        if dm_updates > 0 {
            self.dm_disable_calls
                .fetch_add(dm_updates, Ordering::Relaxed);
        }
        self.inner.batch(statements).await
    }
}

#[derive(Default)]
struct MockRawApi {
    calls: Mutex<Vec<(String, serde_json::Value)>>,
    responses: Mutex<VecDeque<Result<serde_json::Value, TelegramApiError>>>,
}

impl MockRawApi {
    fn new() -> Self {
        Self::default()
    }

    fn push_error(&self, err: TelegramApiError) {
        self.responses.lock().expect("lock").push_back(Err(err));
    }

    fn take_calls(&self) -> Vec<(String, serde_json::Value)> {
        std::mem::take(&mut *self.calls.lock().expect("lock"))
    }
}

impl TelegramApi for MockRawApi {
    async fn send_message(
        &self,
        _req: SendMessageRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        panic!("scheduler must deliver via raw_call outbox");
    }

    async fn send_photo(
        &self,
        _req: SendPhotoRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        panic!("unexpected send_photo");
    }

    async fn send_photo_file_id(
        &self,
        _req: SendPhotoFileIdRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        panic!("unexpected send_photo_file_id");
    }

    async fn send_document(
        &self,
        _req: SendDocumentRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        panic!("unexpected send_document");
    }

    async fn edit_message_text(
        &self,
        _req: EditMessageTextRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        panic!("unexpected edit_message_text");
    }

    async fn answer_callback_query(
        &self,
        _req: AnswerCallbackQueryRequest,
    ) -> Result<(), TelegramApiError> {
        panic!("unexpected answer_callback_query");
    }

    async fn delete_message(
        &self,
        _chat_id: &str,
        _message_id: i64,
    ) -> Result<(), TelegramApiError> {
        panic!("unexpected delete_message");
    }

    async fn raw_call(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, TelegramApiError> {
        // Everyone is in the group here, and the lookup is not a message, so it is not recorded.
        if method == "getChatMember" {
            return Ok(serde_json::json!({ "status": "member" }));
        }
        self.calls
            .lock()
            .expect("lock")
            .push((method.to_string(), payload.clone()));
        if let Some(resp) = self.responses.lock().expect("lock").pop_front() {
            return resp;
        }
        Ok(serde_json::json!({ "ok": true, "message_id": 1 }))
    }
}

async fn setup_repo() -> CenvyRepository<CountingExecutor> {
    let exec = CountingExecutor::open_in_memory();
    run_migrations(&exec).await.expect("migrations");
    let cipher = ProxyCipher::from_raw_key(&[0x42u8; 32]);
    CenvyRepository::new(exec, cipher)
}

fn make_ctx<'a>(
    repo: &'a CenvyRepository<CountingExecutor>,
    api: &'a MockRawApi,
    ids: &'a SeqIdGen,
    now_unix_secs: i64,
    now_iso: &'a str,
) -> BotContext<'a, CountingExecutor, MockRawApi, SeqIdGen> {
    BotContext {
        topic: None,
        repo,
        api,
        ids,
        bot_username: "CenvyBot",
        now_unix_secs,
        now_iso,
    }
}

async fn seed_plan_with_members(
    repo: &CenvyRepository<CountingExecutor>,
    plan_id: &str,
    members: &[(&str, &str, bool)],
) {
    repo.upsert_user(
        "1001",
        "Host",
        Some("host"),
        Some(true),
        None,
        T_0845_SGT_ISO,
    )
    .await
    .expect("seed host");
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("valid proxy");
    repo.create_plan(&CreatePlanInput {
        id: plan_id.to_string(),
        chat_id: GROUP_CHAT_ID.to_string(),
        chat_title: None,
        name: "Spotify Family".to_string(),
        host_user_id: "1001".to_string(),
        proxy,
        total_cents: 2400,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 10],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: "2026-03-01T01:00:00Z".to_string(),
    })
    .await
    .expect("create plan");

    repo.upsert_plan_member(plan_id, "1001", MemberStatus::Active, T_0845_SGT_ISO)
        .await
        .expect("host member");

    for &(uid, name, dm_enabled) in members {
        repo.upsert_user(uid, name, None, Some(dm_enabled), None, T_0845_SGT_ISO)
            .await
            .expect("seed member user");
        repo.upsert_plan_member(plan_id, uid, MemberStatus::Active, T_0845_SGT_ISO)
            .await
            .expect("add member");
    }
}

async fn fetch_outbox_row(
    repo: &CenvyRepository<CountingExecutor>,
    id: &str,
) -> OutboxMessageRecord {
    let row = repo
        .executor()
        .query_one(
            "SELECT id, dedupe_key, chat_id, method, payload_json, status, attempts, next_attempt_at, last_error, created_at
             FROM outbox_messages WHERE id = ?",
            &[SqlValue::Text(id.to_string())],
        )
        .await
        .expect("query outbox")
        .expect("outbox row exists");

    OutboxMessageRecord {
        id: row.get_str(0).expect("id").to_string(),
        dedupe_key: row.get_str(1).expect("dedupe").to_string(),
        chat_id: row.get_str(2).expect("chat_id").to_string(),
        method: row.get_str(3).expect("method").to_string(),
        payload_json: row.get_str(4).expect("payload").to_string(),
        status: row.get_str(5).expect("status").to_string(),
        attempts: row.get_i64(6).expect("attempts") as u32,
        next_attempt_at: row.get_str(7).expect("next").to_string(),
        last_error: row.get_opt_str(8).expect("err").map(str::to_string),
        created_at: row.get_str(9).expect("created").to_string(),
        unsure: 0,
    }
}

fn button_data_and_urls(payload: &serde_json::Value) -> (Vec<String>, Vec<String>) {
    let mut callbacks = Vec::new();
    let mut urls = Vec::new();
    if let Some(rows) = payload
        .pointer("/reply_markup/inline_keyboard")
        .and_then(|v| v.as_array())
    {
        for row in rows {
            if let Some(buttons) = row.as_array() {
                for btn in buttons {
                    if let Some(cb) = btn.get("callback_data").and_then(|v| v.as_str()) {
                        callbacks.push(cb.to_string());
                    }
                    if let Some(url) = btn.get("url").and_then(|v| v.as_str()) {
                        urls.push(url.to_string());
                    }
                }
            }
        }
    }
    (callbacks, urls)
}

#[tokio::test]
async fn billing_skips_before_0900_sgt_and_bills_at_0900_sgt() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    seed_plan_with_members(
        &repo,
        "pln-1",
        &[("2001", "Alice", true), ("2002", "Bob", false)],
    )
    .await;

    // 08:45 SGT -> must NOT bill.
    let ctx_early = make_ctx(&repo, &api, &ids, T_0845_SGT_UNIX, T_0845_SGT_ISO);
    let stats_early = run_scheduled_tick(&ctx_early, ScheduledTickOptions::default())
        .await
        .expect("early tick");
    assert_eq!(stats_early, TickStats::default());
    assert!(api.take_calls().is_empty());
    let plan_before = repo.get_plan("pln-1").await.expect("get").expect("exists");
    assert_eq!(
        plan_before.plan.next_bill_date,
        CivilDate::new(2026, 4, 1).expect("date")
    );
    assert_eq!(plan_before.plan.cycle_count, 0);

    // 09:00 SGT -> bills due plan, advances next_bill_date, drains 1 group card + 1 DM card (Alice only).
    let ctx_due = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats_due = run_scheduled_tick(&ctx_due, ScheduledTickOptions::default())
        .await
        .expect("billing tick");
    assert_eq!(
        stats_due,
        TickStats {
            cycles_created: 1,
            reminders_enqueued: 0,
            outbox_sent: 2,
            outbox_retried: 0,
            outbox_failed: 0,
        }
    );

    let plan_after = repo.get_plan("pln-1").await.expect("get").expect("exists");
    assert_eq!(
        plan_after.plan.next_bill_date,
        CivilDate::new(2026, 5, 1).expect("date")
    );
    assert_eq!(plan_after.plan.cycle_count, 1);

    let calls = api.take_calls();
    assert_eq!(calls.len(), 2);
    let group_call = calls
        .iter()
        .find(|(_, p)| p.get("chat_id").and_then(|v| v.as_str()) == Some(GROUP_CHAT_ID))
        .expect("group billing card");
    assert_eq!(group_call.0, "sendMessage");
    let payload = &group_call.1;
    assert_eq!(payload["link_preview_options"]["is_disabled"], true);
    let text = payload.get("text").and_then(|v| v.as_str()).expect("text");
    assert!(text.contains("Spotify Family"));
    assert!(text.contains("Apr 2026"));
    assert!(text.contains(MASKED_MOBILE));
    assert!(text.contains("S$8.00"));
    assert!(!text.contains(RAW_MOBILE));
    assert!(!text.contains(RAW_MOBILE_DIGITS));

    let (callbacks, urls) = button_data_and_urls(payload);
    assert!(
        callbacks.contains(
            &encode_callback(&CallbackAction::Qr {
                plan_id: "pln-1".to_string()
            })
            .expect("qr cb")
        )
    );
    assert!(
        callbacks.contains(
            &encode_callback(&CallbackAction::Paid {
                plan_id: "pln-1".to_string()
            })
            .expect("paid cb")
        )
    );
    assert_eq!(
        urls,
        vec![format!("https://t.me/CenvyBot?start=dm_{GROUP_CHAT_ID}")]
    );

    // Alice (dm_enabled=true) also received her individual DM billing card; Bob (dm_enabled=false) did not.
    let dm_call = calls
        .iter()
        .find(|(_, p)| p.get("chat_id").and_then(|v| v.as_str()) == Some("2001"))
        .expect("alice dm billing card");
    let dm_text = dm_call
        .1
        .get("text")
        .and_then(|v| v.as_str())
        .expect("dm text");
    assert!(dm_text.contains("Spotify Family"));
    assert!(dm_text.contains("Apr 2026"));
    assert!(dm_text.contains("S$8.00"));
    assert!(dm_text.contains(MASKED_MOBILE));
    assert!(!dm_text.contains(RAW_MOBILE_DIGITS));
    assert!(
        !calls
            .iter()
            .any(|(_, p)| p.get("chat_id").and_then(|v| v.as_str()) == Some("2002"))
    );
}

#[tokio::test]
async fn second_tick_15_min_later_is_total_noop() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    seed_plan_with_members(&repo, "pln-1", &[("2001", "Alice", true)]).await;

    let ctx1 = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats1 = run_scheduled_tick(&ctx1, ScheduledTickOptions::default())
        .await
        .expect("tick 1");
    assert_eq!(stats1.cycles_created, 1);
    assert_eq!(stats1.outbox_sent, 2);
    assert_eq!(api.take_calls().len(), 2);

    let ctx2 = make_ctx(&repo, &api, &ids, T_0915_SGT_UNIX, T_0915_SGT_ISO);
    let stats2 = run_scheduled_tick(&ctx2, ScheduledTickOptions::default())
        .await
        .expect("tick 2");
    assert_eq!(stats2, TickStats::default());
    assert!(api.take_calls().is_empty());

    let plan = repo.get_plan("pln-1").await.expect("get").expect("exists");
    assert_eq!(plan.plan.cycle_count, 1);
}

#[tokio::test]
async fn day_plus_3_reminder_pings_only_eligible_members_with_opt_in_dm() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    seed_plan_with_members(
        &repo,
        "pln-1",
        &[
            ("2001", "Alice", true),
            ("2002", "Bob", false),
            ("2003", "Carol", true),
            ("2004", "Dave", true),
            ("2005", "Eve", true),
        ],
    )
    .await;

    // Bill on 2026-04-01. Total 2400 across 6 slots (Host + 5 members) = 400 cents each.
    // 1 group card + 4 DM cards (Alice, Carol, Dave, Eve; Bob has dm_enabled=false).
    let ctx_bill = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats_bill = run_scheduled_tick(&ctx_bill, ScheduledTickOptions::default())
        .await
        .expect("bill tick");
    assert_eq!(stats_bill.cycles_created, 1);
    assert_eq!(stats_bill.outbox_sent, 5);
    api.take_calls();

    // Carol (2003) has a pending payment claim.
    repo.create_pending_claim(&PaymentClaim {
        id: "clm-carol".to_string(),
        plan_id: "pln-1".to_string(),
        member_user_id: "2003".to_string(),
        amount_cents: 400,
        proof_file_id: None,
        status: ClaimStatus::Pending,
        reviewed_by: None,
        created_at: T_0915_SGT_ISO.to_string(),
        reviewed_at: None,
    })
    .await
    .expect("pending claim");

    // Dave (2004) snoozed until 2026-04-05.
    repo.set_member_snooze(
        "pln-1",
        "2004",
        CivilDate::new(2026, 4, 5).expect("date"),
        T_0915_SGT_ISO,
    )
    .await
    .expect("snooze dave");

    // Eve (2005) paid in full.
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-eve-pay".to_string(),
        plan_id: "pln-1".to_string(),
        cycle_id: None,
        member_user_id: "2005".to_string(),
        kind: LedgerEntryKind::PaymentConfirmed,
        amount_cents: 400,
        note: Some("paid".to_string()),
        actor_user_id: "1001".to_string(),
        created_at: T_0915_SGT_ISO.to_string(),
    })
    .await
    .expect("eve payment");

    // Day +3 (2026-04-04 09:00 SGT).
    let ctx_rem = make_ctx(&repo, &api, &ids, T_DAY3_0900_UNIX, T_DAY3_0900_ISO);
    let stats_rem = run_scheduled_tick(&ctx_rem, ScheduledTickOptions::default())
        .await
        .expect("reminder tick");
    assert_eq!(
        stats_rem,
        TickStats {
            cycles_created: 0,
            reminders_enqueued: 2,
            outbox_sent: 2,
            outbox_retried: 0,
            outbox_failed: 0,
        }
    );

    let calls = api.take_calls();
    assert_eq!(calls.len(), 2);

    let group_call = calls
        .iter()
        .find(|(_, p)| p.get("chat_id").and_then(|v| v.as_str()) == Some(GROUP_CHAT_ID))
        .expect("group reminder call");
    let group_text = group_call
        .1
        .get("text")
        .and_then(|v| v.as_str())
        .expect("text");
    assert!(group_text.contains("Alice"));
    assert!(group_text.contains("Bob"));
    assert!(!group_text.contains("Carol"));
    assert!(!group_text.contains("Dave"));
    assert!(!group_text.contains("Eve"));
    assert!(group_text.contains(MASKED_MOBILE));
    assert!(!group_text.contains(RAW_MOBILE));
    assert!(!group_text.contains(RAW_MOBILE_DIGITS));

    let (group_cbs, _) = button_data_and_urls(&group_call.1);
    assert!(
        group_cbs.contains(
            &encode_callback(&CallbackAction::Qr {
                plan_id: "pln-1".to_string()
            })
            .expect("qr")
        )
    );
    assert!(
        group_cbs.contains(
            &encode_callback(&CallbackAction::Paid {
                plan_id: "pln-1".to_string()
            })
            .expect("paid")
        )
    );
    assert!(
        group_cbs.contains(
            &encode_callback(&CallbackAction::Snooze {
                plan_id: "pln-1".to_string()
            })
            .expect("snooze")
        )
    );

    let dm_call = calls
        .iter()
        .find(|(_, p)| p.get("chat_id").and_then(|v| v.as_str()) == Some("2001"))
        .expect("alice dm call");
    let dm_text = dm_call
        .1
        .get("text")
        .and_then(|v| v.as_str())
        .expect("text");
    assert!(dm_text.contains("Alice"));
    assert!(!dm_text.contains("Bob"));
    assert!(dm_text.contains("S$4.00"));

    // Second tick on Day +3 09:15 SGT must not re-remind.
    let ctx_rem2 = make_ctx(&repo, &api, &ids, T_DAY3_0915_UNIX, T_DAY3_0915_ISO);
    let stats_rem2 = run_scheduled_tick(&ctx_rem2, ScheduledTickOptions::default())
        .await
        .expect("reminder repeat tick");
    assert_eq!(stats_rem2, TickStats::default());
    assert!(api.take_calls().is_empty());
}

#[tokio::test]
async fn max_batch_bounds_drain_clamps_range_and_saves_after_every_send() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    for i in 1..=30 {
        let payload = serde_json::json!({
            "chat_id": GROUP_CHAT_ID,
            "text": format!("msg {i}")
        });
        repo.enqueue_outbox(
            &format!("obx-{i:02}"),
            &format!("key-{i:02}"),
            GROUP_CHAT_ID,
            "sendMessage",
            &payload.to_string(),
            T_0845_SGT_ISO,
        )
        .await
        .expect("enqueue");
    }

    // max_batch = 2 drains strictly 2 messages using 3 batch() calls: 1 lease + 1 outcome write per send.
    repo.executor().reset_batch_calls();
    let ctx = make_ctx(&repo, &api, &ids, T_0845_SGT_UNIX, T_0845_SGT_ISO);
    let stats_2 = run_scheduled_tick(
        &ctx,
        ScheduledTickOptions {
            billing_hour_sgt: 9,
            max_batch: 2,
            max_attempts: 5,
        },
    )
    .await
    .expect("tick max_batch=2");
    assert_eq!(stats_2.outbox_sent, 2);
    assert_eq!(api.take_calls().len(), 2);
    assert_eq!(repo.executor().batch_calls(), 3);

    // max_batch = 0 clamps to 1 (27 pending remain).
    repo.executor().reset_batch_calls();
    let stats_1 = run_scheduled_tick(
        &ctx,
        ScheduledTickOptions {
            billing_hour_sgt: 9,
            max_batch: 0,
            max_attempts: 5,
        },
    )
    .await
    .expect("tick max_batch=0");
    assert_eq!(stats_1.outbox_sent, 1);
    assert_eq!(api.take_calls().len(), 1);
    assert_eq!(repo.executor().batch_calls(), 2);

    // max_batch = 100 clamps to 25 even though 27 messages are due (leaves 2 pending).
    repo.executor().reset_batch_calls();
    let stats_25 = run_scheduled_tick(
        &ctx,
        ScheduledTickOptions {
            billing_hour_sgt: 9,
            max_batch: 100,
            max_attempts: 5,
        },
    )
    .await
    .expect("tick max_batch=100");
    assert_eq!(stats_25.outbox_sent, 25);
    assert_eq!(api.take_calls().len(), 25);
    assert_eq!(repo.executor().batch_calls(), 1 + 25);

    let pending_left = repo
        .claim_due_outbox(T_0845_SGT_ISO, 50)
        .await
        .expect("query pending");
    assert_eq!(pending_left.len(), 2);

    // Subsequent tick drains the remaining 2 messages.
    repo.executor().reset_batch_calls();
    let stats_rem = run_scheduled_tick(&ctx, ScheduledTickOptions::default())
        .await
        .expect("tick remaining 2");
    assert_eq!(stats_rem.outbox_sent, 2);
    assert_eq!(api.take_calls().len(), 2);
    assert_eq!(repo.executor().batch_calls(), 3);
}

#[tokio::test]
async fn rate_limit_429_reschedules_with_retry_after_sec() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    let payload = serde_json::json!({ "chat_id": GROUP_CHAT_ID, "text": "hi" });
    repo.enqueue_outbox(
        "obx-429",
        "key-429",
        GROUP_CHAT_ID,
        "sendMessage",
        &payload.to_string(),
        T_0900_SGT_ISO,
    )
    .await
    .expect("enqueue");

    api.push_error(TelegramApiError {
        status_code: 429,
        description: "Too Many Requests: retry after 12".to_string(),
        retry_after_sec: Some(12),
        migrate_to_chat_id: None,
    });

    let ctx = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats = run_scheduled_tick(&ctx, ScheduledTickOptions::default())
        .await
        .expect("tick 429");
    assert_eq!(
        stats,
        TickStats {
            cycles_created: 0,
            reminders_enqueued: 0,
            outbox_sent: 0,
            outbox_retried: 1,
            outbox_failed: 0,
        }
    );
    api.take_calls();

    let row = fetch_outbox_row(&repo, "obx-429").await;
    assert_eq!(row.status, "pending");
    assert_eq!(row.attempts, 1);
    assert_eq!(row.next_attempt_at, "2026-04-01T01:00:12Z");
    assert!(row.last_error.as_deref().unwrap_or("").contains("429"));

    // 1 second early -> skipped.
    let ctx_early = make_ctx(&repo, &api, &ids, T_0900_11_UNIX, T_0900_11_ISO);
    let stats_early = run_scheduled_tick(&ctx_early, ScheduledTickOptions::default())
        .await
        .expect("early retry tick");
    assert_eq!(stats_early, TickStats::default());
    assert!(api.take_calls().is_empty());

    // Exactly at next_attempt_at -> delivered.
    let ctx_ready = make_ctx(&repo, &api, &ids, T_0900_12_UNIX, T_0900_12_ISO);
    let stats_ready = run_scheduled_tick(&ctx_ready, ScheduledTickOptions::default())
        .await
        .expect("ready retry tick");
    assert_eq!(stats_ready.outbox_sent, 1);
    assert_eq!(fetch_outbox_row(&repo, "obx-429").await.status, "sent");
}

#[tokio::test]
async fn forbidden_403_on_dm_disables_dm_and_marks_failed_without_retry() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    repo.upsert_user(
        "2001",
        "Alice",
        Some("alice"),
        Some(true),
        None,
        T_0900_SGT_ISO,
    )
    .await
    .expect("seed user");

    let dm_payload = serde_json::json!({ "chat_id": "2001", "text": "gentle nudge" });
    repo.enqueue_outbox(
        "obx-dm-403",
        "key-dm-403",
        "2001",
        "sendMessage",
        &dm_payload.to_string(),
        T_0900_SGT_ISO,
    )
    .await
    .expect("enqueue dm");

    // Also test a 403 on a group chat: must retry/backoff normally, NOT call set_user_dm_enabled.
    let grp_payload = serde_json::json!({ "chat_id": GROUP_CHAT_ID, "text": "group nudge" });
    repo.enqueue_outbox(
        "obx-grp-403",
        "key-grp-403",
        GROUP_CHAT_ID,
        "sendMessage",
        &grp_payload.to_string(),
        T_0900_SGT_ISO,
    )
    .await
    .expect("enqueue group");

    api.push_error(TelegramApiError {
        status_code: 403,
        description: "Forbidden: bot was blocked by the user".to_string(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    });
    api.push_error(TelegramApiError {
        status_code: 403,
        description: "Forbidden: bot is not a member of the supergroup".to_string(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    });

    let ctx = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats = run_scheduled_tick(&ctx, ScheduledTickOptions::default())
        .await
        .expect("tick 403");
    assert_eq!(stats.outbox_sent, 0);
    assert_eq!(stats.outbox_failed, 1);
    assert_eq!(stats.outbox_retried, 1);
    api.take_calls();

    let alice = repo
        .get_user("2001")
        .await
        .expect("get user")
        .expect("exists");
    assert!(!alice.dm_enabled);

    let dm_row = fetch_outbox_row(&repo, "obx-dm-403").await;
    assert_eq!(dm_row.status, "failed");
    assert_eq!(dm_row.attempts, 1);
    assert!(dm_row.last_error.as_deref().unwrap_or("").contains("403"));

    let grp_row = fetch_outbox_row(&repo, "obx-grp-403").await;
    assert_eq!(grp_row.status, "pending");
    assert_eq!(grp_row.attempts, 1);
    assert_eq!(grp_row.next_attempt_at, "2026-04-01T01:01:00Z");

    // Subsequent tick must never retry the failed DM.
    let ctx2 = make_ctx(&repo, &api, &ids, T_0915_SGT_UNIX, T_0915_SGT_ISO);
    let stats2 = run_scheduled_tick(&ctx2, ScheduledTickOptions::default())
        .await
        .expect("later tick");
    assert_eq!(stats2.outbox_sent, 1);
    let calls = api.take_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1.get("chat_id").and_then(|v| v.as_str()),
        Some(GROUP_CHAT_ID)
    );
}

#[tokio::test]
async fn rejected_messages_back_off_and_fail_at_max_attempts() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    let payload = serde_json::json!({ "chat_id": GROUP_CHAT_ID, "text": "retry me" });
    repo.enqueue_outbox(
        "obx-400",
        "key-400",
        GROUP_CHAT_ID,
        "sendMessage",
        &payload.to_string(),
        T_0900_SGT_ISO,
    )
    .await
    .expect("enqueue");

    let opts = ScheduledTickOptions {
        billing_hour_sgt: 9,
        max_batch: 20,
        max_attempts: 2,
    };

    api.push_error(TelegramApiError {
        status_code: 400,
        description: "Bad Request: can't parse entities".to_string(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    });
    let ctx1 = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats1 = run_scheduled_tick(&ctx1, opts).await.expect("tick 1");
    assert_eq!(stats1.outbox_retried, 1);
    assert_eq!(stats1.outbox_failed, 0);
    let row1 = fetch_outbox_row(&repo, "obx-400").await;
    assert_eq!(row1.status, "pending");
    assert_eq!(row1.attempts, 1);
    assert_eq!(row1.next_attempt_at, "2026-04-01T01:01:00Z");

    api.push_error(TelegramApiError {
        status_code: 400,
        description: "Bad Request: can't parse entities".to_string(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    });
    let ctx2 = make_ctx(&repo, &api, &ids, T_0901_SGT_UNIX, T_0901_SGT_ISO);
    let stats2 = run_scheduled_tick(&ctx2, opts).await.expect("tick 2");
    assert_eq!(stats2.outbox_retried, 0);
    assert_eq!(stats2.outbox_failed, 1);
    let row2 = fetch_outbox_row(&repo, "obx-400").await;
    assert_eq!(row2.status, "failed");
    assert_eq!(row2.attempts, 2);
}

#[tokio::test]
async fn outbox_outcomes_and_dm_disable_persist_atomically_and_deduplicate_user_updates() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    repo.upsert_user(
        "2001",
        "Alice",
        Some("alice"),
        Some(true),
        None,
        T_0900_SGT_ISO,
    )
    .await
    .expect("seed user");

    let ok_payload = serde_json::json!({ "chat_id": GROUP_CHAT_ID, "text": "already delivered" });
    let dm_payload = serde_json::json!({ "chat_id": "2001", "text": "dm blocked" });
    repo.enqueue_outbox(
        "obx-1-ok",
        "key-1-ok",
        GROUP_CHAT_ID,
        "sendMessage",
        &ok_payload.to_string(),
        T_0900_SGT_ISO,
    )
    .await
    .expect("enqueue ok");
    repo.enqueue_outbox(
        "obx-2-dm",
        "key-2-dm",
        "2001",
        "sendMessage",
        &dm_payload.to_string(),
        T_0900_SGT_ISO,
    )
    .await
    .expect("enqueue dm 1");
    repo.enqueue_outbox(
        "obx-3-dm",
        "key-3-dm",
        "2001",
        "sendMessage",
        &dm_payload.to_string(),
        T_0900_SGT_ISO,
    )
    .await
    .expect("enqueue dm 2");

    // 1st call succeeds; 2nd & 3rd calls return 403 Forbidden for the same DM user.
    api.responses
        .lock()
        .expect("lock")
        .push_back(Ok(serde_json::json!({ "ok": true, "message_id": 1 })));
    api.push_error(TelegramApiError {
        status_code: 403,
        description: "Forbidden: bot was blocked by the user".to_string(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    });
    api.push_error(TelegramApiError {
        status_code: 403,
        description: "Forbidden: bot was blocked by the user".to_string(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    });

    repo.executor().reset_batch_calls();
    repo.executor().reset_dm_disable_calls();
    let ctx = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats = run_scheduled_tick(&ctx, ScheduledTickOptions::default())
        .await
        .expect("atomic batch tick");
    assert_eq!(stats.outbox_sent, 1);
    assert_eq!(stats.outbox_failed, 2);
    // Expired-row cleanup + lease + one write per message.
    assert_eq!(repo.executor().batch_calls(), 5);
    assert_eq!(
        repo.executor().dm_disable_calls(),
        1,
        "dm_disable_ids must be deduplicated across multiple 403s for the same user"
    );
    api.take_calls();

    assert_eq!(fetch_outbox_row(&repo, "obx-1-ok").await.status, "sent");
    assert_eq!(fetch_outbox_row(&repo, "obx-2-dm").await.status, "failed");
    assert_eq!(fetch_outbox_row(&repo, "obx-3-dm").await.status, "failed");
    let alice = repo
        .get_user("2001")
        .await
        .expect("get user")
        .expect("exists");
    assert!(!alice.dm_enabled);

    // Re-running must NOT re-send any of the already-persisted rows.
    let ctx2 = make_ctx(&repo, &api, &ids, T_0915_SGT_UNIX, T_0915_SGT_ISO);
    let stats2 = run_scheduled_tick(&ctx2, ScheduledTickOptions::default())
        .await
        .expect("follow-up tick");
    assert_eq!(stats2, TickStats::default());
    assert!(api.take_calls().is_empty());
}

#[tokio::test]
async fn group_reminder_after_snooze_expiry_same_offset_not_dropped() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    seed_plan_with_members(
        &repo,
        "pln-1",
        &[("2001", "Alice", false), ("2002", "Bob", false)],
    )
    .await;

    // Bill on 2026-04-01.
    let ctx_bill = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats_bill = run_scheduled_tick(&ctx_bill, ScheduledTickOptions::default())
        .await
        .expect("bill tick");
    assert_eq!(stats_bill.cycles_created, 1);
    assert_eq!(stats_bill.outbox_sent, 1);
    api.take_calls();

    // Snooze Bob until 2026-04-05 (active on Day +3, expired on Day +4).
    repo.set_member_snooze(
        "pln-1",
        "2002",
        CivilDate::new(2026, 4, 5).expect("date"),
        T_0915_SGT_ISO,
    )
    .await
    .expect("snooze bob");

    // Day +3 (2026-04-04): only Alice is reminded at offset = 3.
    let ctx_d3 = make_ctx(&repo, &api, &ids, T_DAY3_0900_UNIX, T_DAY3_0900_ISO);
    let stats_d3 = run_scheduled_tick(&ctx_d3, ScheduledTickOptions::default())
        .await
        .expect("day 3 tick");
    assert_eq!(stats_d3.reminders_enqueued, 1);
    assert_eq!(stats_d3.outbox_sent, 1);
    let calls_d3 = api.take_calls();
    assert_eq!(calls_d3.len(), 1);
    let text_d3 = calls_d3[0]
        .1
        .get("text")
        .and_then(|v| v.as_str())
        .expect("text");
    assert!(text_d3.contains("Alice"));
    assert!(!text_d3.contains("Bob"));

    // Day +4 (2026-04-05): Bob's snooze expires; offset is still 3.
    // Must enqueue a distinct group reminder for Bob and NOT re-remind Alice.
    let ctx_d4 = make_ctx(&repo, &api, &ids, T_DAY4_0900_UNIX, T_DAY4_0900_ISO);
    let stats_d4 = run_scheduled_tick(&ctx_d4, ScheduledTickOptions::default())
        .await
        .expect("day 4 tick");
    assert_eq!(stats_d4.reminders_enqueued, 1);
    assert_eq!(stats_d4.outbox_sent, 1);
    let calls_d4 = api.take_calls();
    assert_eq!(calls_d4.len(), 1);
    let text_d4 = calls_d4[0]
        .1
        .get("text")
        .and_then(|v| v.as_str())
        .expect("text");
    assert!(text_d4.contains("Bob"));
    assert!(!text_d4.contains("Alice"));

    // Repeating Day +4 tick 15 min later must remain idempotent.
    let ctx_d4_repeat = make_ctx(&repo, &api, &ids, T_DAY4_0915_UNIX, T_DAY4_0915_ISO);
    let stats_repeat = run_scheduled_tick(&ctx_d4_repeat, ScheduledTickOptions::default())
        .await
        .expect("day 4 repeat tick");
    assert_eq!(stats_repeat, TickStats::default());
    assert!(api.take_calls().is_empty());
}

#[tokio::test]
async fn billing_skips_plan_with_zero_billable_members() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    // Case 1: host participates and is enrolled, but 0 other members have joined.
    seed_plan_with_members(&repo, "pln-empty-host-only", &[]).await;

    // Case 2: host does not participate and 0 members have joined.
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("valid proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-empty-no-members".to_string(),
        chat_id: GROUP_CHAT_ID.to_string(),
        chat_title: None,
        name: "Empty Collect-Only".to_string(),
        host_user_id: "1001".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: false,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: "2026-03-01T01:00:00Z".to_string(),
    })
    .await
    .expect("create collect-only plan");

    let ctx = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats = run_scheduled_tick(&ctx, ScheduledTickOptions::default())
        .await
        .expect("tick on empty plans");
    assert_eq!(stats, TickStats::default());
    assert!(api.take_calls().is_empty());

    for plan_id in ["pln-empty-host-only", "pln-empty-no-members"] {
        assert!(
            repo.get_latest_cycle(plan_id)
                .await
                .expect("get latest cycle")
                .is_none(),
            "no empty cycle should be created for {plan_id}"
        );
        let plan = repo.get_plan(plan_id).await.expect("get").expect("exists");
        assert_eq!(plan.plan.cycle_count, 0);
        assert_eq!(
            plan.plan.next_bill_date,
            CivilDate::new(2026, 4, 1).expect("date")
        );
    }
}

#[tokio::test]
async fn empty_plan_past_due_fast_forwards_next_bill_date_without_creating_cycles() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("valid proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-empty-stale".to_string(),
        chat_id: GROUP_CHAT_ID.to_string(),
        chat_title: None,
        name: "Stale Empty Plan".to_string(),
        host_user_id: "1001".to_string(),
        proxy,
        total_cents: 1500,
        cadence: Cadence::Monthly,
        anchor_day: 15,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: false,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 1, 15).expect("date"),
        now_iso: "2026-01-01T01:00:00Z".to_string(),
    })
    .await
    .expect("create stale empty plan");

    // Tick on 2026-04-01 09:00 SGT -> must fast-forward to 2026-04-15 without creating any cycle!
    let ctx = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats = run_scheduled_tick(&ctx, ScheduledTickOptions::default())
        .await
        .expect("tick stale empty plan");
    assert_eq!(stats, TickStats::default());
    assert!(api.take_calls().is_empty());
    assert!(
        repo.get_latest_cycle("pln-empty-stale")
            .await
            .expect("cycle")
            .is_none()
    );
    let plan = repo
        .get_plan("pln-empty-stale")
        .await
        .expect("plan")
        .expect("exists");
    assert_eq!(plan.plan.cycle_count, 0);
    assert_eq!(
        plan.plan.next_bill_date,
        CivilDate::new(2026, 4, 15).expect("date")
    );
}

#[tokio::test]
async fn phase_a_purges_expired_setup_sessions() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    repo.save_setup_session("chat:expired", "newplan", "{}", "2026-04-01T00:30:00Z")
        .await
        .expect("save expired");
    repo.save_setup_session("chat:active", "newplan", "{}", "2026-04-01T02:00:00Z")
        .await
        .expect("save active");

    let ctx = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    run_scheduled_tick(&ctx, ScheduledTickOptions::default())
        .await
        .expect("tick");

    let expired_row = repo
        .executor()
        .query_one(
            "SELECT key FROM setup_sessions WHERE key = ?",
            &[SqlValue::Text("chat:expired".to_string())],
        )
        .await
        .expect("query expired");
    assert!(expired_row.is_none());

    assert!(
        repo.get_setup_session("chat:active", T_0900_SGT_ISO)
            .await
            .expect("get active")
            .is_some()
    );
}

#[tokio::test]
async fn rate_limits_never_use_up_the_attempts() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    let payload = serde_json::json!({ "chat_id": GROUP_CHAT_ID, "text": "rate limited" });
    repo.enqueue_outbox(
        "obx-429-headroom",
        "key-429-headroom",
        GROUP_CHAT_ID,
        "sendMessage",
        &payload.to_string(),
        T_0900_SGT_ISO,
    )
    .await
    .expect("enqueue");

    let opts = ScheduledTickOptions {
        billing_hour_sgt: 9,
        max_batch: 20,
        max_attempts: 2,
    };

    let mut ts = T_0900_SGT_UNIX;
    for attempt in 1..=12 {
        api.push_error(TelegramApiError {
            status_code: 429,
            description: "Too Many Requests".to_string(),
            retry_after_sec: Some(10),
            migrate_to_chat_id: None,
        });
        let iso = format!(
            "2026-04-01T01:{:02}:{:02}Z",
            (ts - T_0900_SGT_UNIX) / 60,
            (ts - T_0900_SGT_UNIX) % 60
        );
        let ctx = make_ctx(&repo, &api, &ids, ts, &iso);
        let stats = run_scheduled_tick(&ctx, opts).await.expect("429 tick");
        let row = fetch_outbox_row(&repo, "obx-429-headroom").await;
        assert_eq!(stats.outbox_retried, 1, "attempt {attempt} should retry");
        assert_eq!(stats.outbox_failed, 0, "attempt {attempt} should not fail");
        assert_eq!(row.status, "pending");
        ts += 10;
    }
}

#[tokio::test]
async fn scheduled_billing_enqueues_individual_dm_notices_for_dm_hosted_plan_and_skips_prepaid() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    // Create a DM-hosted plan (chat_id == host_user_id == "1001").
    repo.upsert_user(
        "1001",
        "Host",
        Some("host"),
        Some(true),
        Some(T_0845_SGT_ISO),
        T_0845_SGT_ISO,
    )
    .await
    .expect("seed host");
    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("valid proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-dm-sched".to_string(),
        chat_id: "1001".to_string(),
        chat_title: None,
        name: "YouTube & Music".to_string(),
        host_user_id: "1001".to_string(),
        proxy,
        total_cents: 3000,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: "2026-03-01T01:00:00Z".to_string(),
    })
    .await
    .expect("create dm plan");
    repo.upsert_plan_member("pln-dm-sched", "1001", MemberStatus::Active, T_0845_SGT_ISO)
        .await
        .expect("host member");

    // 3 friends: Alice (dm=true, owes S$7.50), Bob (dm=false), Carol (dm=true, prepaid S$20 -> credit, no DM bill).
    for (uid, name, dm) in [
        ("2001", "Alice", true),
        ("2002", "Bob", false),
        ("2003", "Carol", true),
    ] {
        repo.upsert_user(
            uid,
            name,
            None,
            Some(dm),
            Some(T_0845_SGT_ISO),
            T_0845_SGT_ISO,
        )
        .await
        .expect("seed user");
        repo.upsert_plan_member("pln-dm-sched", uid, MemberStatus::Active, T_0845_SGT_ISO)
            .await
            .expect("add member");
    }
    repo.append_ledger_entry(&LedgerEntry {
        id: "led-carol-prepay".to_string(),
        plan_id: "pln-dm-sched".to_string(),
        cycle_id: None,
        member_user_id: "2003".to_string(),
        kind: LedgerEntryKind::CreditPrepay,
        amount_cents: 2000,
        note: Some("prepay".to_string()),
        actor_user_id: "1001".to_string(),
        created_at: T_0845_SGT_ISO.to_string(),
    })
    .await
    .expect("carol prepay");

    let ctx = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats = run_scheduled_tick(&ctx, ScheduledTickOptions::default())
        .await
        .expect("dm plan billing tick");
    // Host summary card (1001), Alice's own bill (2001), and a note to the host about Bob, who has
    // no DMs.
    assert_eq!(stats.cycles_created, 1);
    assert_eq!(stats.outbox_sent, 3);

    let calls = api.take_calls();
    assert_eq!(calls.len(), 3);

    let host_call = calls
        .iter()
        .find(|(_, p)| p.get("chat_id").and_then(|v| v.as_str()) == Some("1001"))
        .expect("host summary card");
    let (_, host_urls) = button_data_and_urls(&host_call.1);
    assert!(
        host_urls.is_empty(),
        "DM-hosted summary card should omit group DM Reminders button"
    );

    let alice_call = calls
        .iter()
        .find(|(_, p)| p.get("chat_id").and_then(|v| v.as_str()) == Some("2001"))
        .expect("alice dm billing notice");
    let alice_text = alice_call
        .1
        .get("text")
        .and_then(|v| v.as_str())
        .expect("text");
    assert!(alice_text.contains("YouTube &amp; Music"));
    assert!(alice_text.contains("Apr 2026"));
    assert!(alice_text.contains("S$7.50"));
    assert!(alice_text.contains(MASKED_MOBILE));
    assert!(!alice_text.contains(RAW_MOBILE_DIGITS));
    let (alice_cbs, alice_urls) = button_data_and_urls(&alice_call.1);
    assert!(alice_urls.is_empty());
    assert!(
        alice_cbs.contains(
            &encode_callback(&CallbackAction::Qr {
                plan_id: "pln-dm-sched".to_string()
            })
            .expect("qr")
        )
    );
    assert!(
        alice_cbs.contains(
            &encode_callback(&CallbackAction::PaidUpTo {
                plan_id: "pln-dm-sched".to_string(),
                cents: 750,
                owed: 750,
            })
            .expect("paid")
        )
    );

    // Verify dedupe_key format `bill_dm:<plan_id>:<cycle_key>:<user_id>`.
    let dedupe_row = repo
        .executor()
        .query_one(
            "SELECT dedupe_key FROM outbox_messages WHERE chat_id = ?",
            &[SqlValue::Text("2001".to_string())],
        )
        .await
        .expect("query dedupe")
        .expect("alice outbox row");
    assert_eq!(
        dedupe_row.get_str(0).expect("dedupe_key"),
        "bill_dm:pln-dm-sched:2026-04:2001"
    );
}

#[tokio::test]
async fn dm_first_reminders_send_member_dm_only_and_never_ping_host_dm_with_payer_card() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    // Seed DM-hosted plan (chat_id == host_user_id == "1001") with unpaid DM-enabled member Alice (2001).
    repo.upsert_user(
        "1001",
        "Host",
        Some("host"),
        Some(true),
        Some(T_0845_SGT_ISO),
        T_0845_SGT_ISO,
    )
    .await
    .expect("seed host");
    repo.upsert_user(
        "2001",
        "Alice",
        Some("alice"),
        Some(true),
        Some(T_0845_SGT_ISO),
        T_0845_SGT_ISO,
    )
    .await
    .expect("seed alice");

    let proxy = PayNowProxy::parse(RAW_MOBILE).expect("valid proxy");
    repo.create_plan(&CreatePlanInput {
        id: "pln-dm-rem".to_string(),
        chat_id: "1001".to_string(),
        chat_title: None,
        name: "Cloud Plan".to_string(),
        host_user_id: "1001".to_string(),
        proxy,
        total_cents: 2000,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: true,
        split_seats: None,
        reminder_days: vec![3, 7, 14],
        next_bill_date: CivilDate::new(2026, 4, 1).expect("date"),
        now_iso: "2026-03-01T01:00:00Z".to_string(),
    })
    .await
    .expect("create dm plan");
    repo.upsert_plan_member("pln-dm-rem", "1001", MemberStatus::Active, T_0845_SGT_ISO)
        .await
        .expect("host member");
    repo.upsert_plan_member("pln-dm-rem", "2001", MemberStatus::Active, T_0845_SGT_ISO)
        .await
        .expect("alice member");

    // Day 0 (2026-04-01 09:00 SGT): bills plan and checks host summary card uses Preview QR + My Plans.
    let bill_ctx = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    run_scheduled_tick(&bill_ctx, ScheduledTickOptions::default())
        .await
        .expect("bill tick");
    let bill_calls = api.take_calls();
    let host_bill_call = bill_calls
        .iter()
        .find(|(_, p)| p.get("chat_id").and_then(|v| v.as_str()) == Some("1001"))
        .expect("host summary card");
    let (host_cbs, _) = button_data_and_urls(&host_bill_call.1);
    assert!(
        host_cbs.contains(
            &encode_callback(&CallbackAction::Qr {
                plan_id: "pln-dm-rem".to_string()
            })
            .expect("qr")
        )
    );
    assert!(
        host_cbs.contains(
            &encode_callback(&CallbackAction::Nav {
                target: "status".to_string()
            })
            .expect("nav status")
        )
    );
    assert!(
        !host_cbs.contains(
            &encode_callback(&CallbackAction::Paid {
                plan_id: "pln-dm-rem".to_string()
            })
            .expect("paid")
        ),
        "DM-first host summary card must not include dead I Paid button"
    );

    // Day +3 (2026-04-04 09:00 SGT): reminder tick must send ONLY Alice's DM reminder (`rem_dm:...`),
    // and MUST NOT send a payer-facing group reminder to host's DM ("1001").
    let day3_unix = T_0900_SGT_UNIX + 3 * 86_400;
    let day3_iso = "2026-04-04T01:00:00Z";
    let rem_ctx = make_ctx(&repo, &api, &ids, day3_unix, day3_iso);
    let rem_stats = run_scheduled_tick(&rem_ctx, ScheduledTickOptions::default())
        .await
        .expect("reminder tick");
    assert_eq!(rem_stats.reminders_enqueued, 1);
    assert_eq!(rem_stats.outbox_sent, 1);

    let rem_calls = api.take_calls();
    assert_eq!(rem_calls.len(), 1);
    assert_eq!(
        rem_calls[0].1.get("chat_id").and_then(|v| v.as_str()),
        Some("2001"),
        "only Alice (unpaid member) should receive reminder DM; host DM must not receive payer card"
    );
}

#[tokio::test]
async fn scheduled_reminders_use_member_nicknames_and_log_cycle_and_reminder_activity() {
    let repo = setup_repo().await;
    let api = MockRawApi::new();
    let ids = SeqIdGen::new();

    seed_plan_with_members(&repo, "pln-sched-nick", &[("2001", "Matthew Tan", true)]).await;
    repo.set_member_nickname("pln-sched-nick", "2001", Some("Matty"), T_0900_SGT_ISO)
        .await
        .expect("set nickname");

    // Bill on 2026-04-01 09:00 SGT.
    let ctx_bill = make_ctx(&repo, &api, &ids, T_0900_SGT_UNIX, T_0900_SGT_ISO);
    let stats_bill = run_scheduled_tick(&ctx_bill, ScheduledTickOptions::default())
        .await
        .expect("bill tick");
    assert_eq!(stats_bill.cycles_created, 1);
    api.take_calls();

    // Day +3 (2026-04-04 09:00 SGT): reminder uses nickname `Matty` instead of `Matthew Tan`.
    let ctx_rem = make_ctx(&repo, &api, &ids, T_DAY3_0900_UNIX, T_DAY3_0900_ISO);
    let stats_rem = run_scheduled_tick(&ctx_rem, ScheduledTickOptions::default())
        .await
        .expect("reminder tick");
    assert_eq!(stats_rem.reminders_enqueued, 1);
    let calls = api.take_calls();
    assert_eq!(calls.len(), 2, "group reminder + DM reminder");
    for (_, payload) in &calls {
        let text = payload.get("text").and_then(|v| v.as_str()).expect("text");
        assert!(
            text.contains("Matty"),
            "expected nickname in reminder: {text}"
        );
        assert!(
            !text.contains("Matthew Tan"),
            "raw display_name leaked over nickname: {text}"
        );
    }

    let activity = repo
        .list_recent_activity("pln-sched-nick", 10)
        .await
        .expect("list activity");
    assert_eq!(activity.len(), 2);
    assert_eq!(activity[0].event_type, "reminder_sent");
    assert_eq!(activity[0].detail.as_deref(), Some("auto · DM + group: 1"));
    assert_eq!(activity[1].event_type, "cycle_billed");
    assert_eq!(activity[1].detail.as_deref(), Some("2026-04"));
}
