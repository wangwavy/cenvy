//! A small world for tests: one plan, a few people, and a Telegram that records every call.
//!
//! Updates are fed in as raw Bot API JSON and every outbound call is recorded as JSON, so each
//! test reads as "what the user tapped" followed by "what Telegram was asked to do".

// Each test file uses its own part of this.
#![allow(dead_code)]

pub use std::sync::Mutex;
pub use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

pub use ledger_core::{
    Cadence, CivilDate, LedgerEntry, LedgerEntryKind, MemberStatus, RoundingMode,
    compute_member_balances,
};
pub use paynow_qr::PayNowProxy;
pub use serde_json::{Value, json};
pub use storage::{
    CenvyRepository, CreatePlanInput, PlanPatch, ProxyCipher, SqlExecutor, SqlValue,
    SqliteExecutor, run_migrations,
};
pub use telegram_bot::{
    AnswerCallbackQueryRequest, BotContext, BotError, EditMessageTextRequest, IdGenerator,
    ScheduledTickOptions, SendDocumentRequest, SendMessageRequest, SendPhotoFileIdRequest,
    SendPhotoRequest, TelegramApi, TelegramApiError, TelegramMessage, TelegramUpdate, TickStats,
    handle_telegram_update, label_width, label_width_limit, run_scheduled_tick,
};

pub const GROUP: i64 = -1_001_234;
pub const HOST: i64 = 10;
pub const ALICE: i64 = 20;
pub const BOB: i64 = 30;
pub const PLAN: &str = "pln-1";

pub type FailureHook = Box<dyn Fn(&str, &Value) -> Option<TelegramApiError> + Send + Sync>;

pub struct SeqIds(AtomicU64);

impl IdGenerator for SeqIds {
    fn next_id(&self, prefix: &str) -> String {
        format!("{prefix}-x{}", self.0.fetch_add(1, Ordering::Relaxed))
    }
}

pub struct Api {
    pub calls: Mutex<Vec<(String, Value)>>,
    pub next_message_id: AtomicI64,
    pub failure: Mutex<FailureHook>,
    /// `getChatMember` result per user ID; anything unlisted is a plain group member.
    pub chat_members: Mutex<Vec<(i64, Result<Value, TelegramApiError>)>>,
    /// The @username each of these people has now, for `getChat`.
    pub chats: Mutex<Vec<(i64, Option<&'static str>)>>,
    /// A send to this chat never returns, as if the process died during it.
    pub hang_on: Mutex<Option<i64>>,
}

pub fn api_error(status_code: u16, description: &str) -> TelegramApiError {
    TelegramApiError {
        status_code,
        description: description.to_owned(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    }
}

pub fn is_chat(payload: &Value, chat_id: i64) -> bool {
    payload["chat_id"].as_str() == Some(chat_id.to_string().as_str())
}

/// Counts text the way Telegram does: without tags, and with an entity as one character.
pub fn visible_len(html: &str) -> usize {
    let mut len = 0;
    let mut rest = html;
    while let Some(ch) = rest.chars().next() {
        let skip = match ch {
            '<' => rest.find('>').map_or(1, |end| end + 1),
            '&' => {
                len += 1;
                rest.find(';').map_or(1, |end| end + 1)
            }
            _ => {
                len += ch.len_utf16();
                ch.len_utf8()
            }
        };
        rest = &rest[skip..];
    }
    len
}

/// Refuses what Telegram would refuse for being too long.
pub fn telegram_limit_error(payload: &Value) -> Option<TelegramApiError> {
    let over = |field: &str, limit: usize| {
        payload[field]
            .as_str()
            .is_some_and(|text| visible_len(text) > limit)
    };
    let text_limit = if payload["callback_query_id"].is_string() {
        200
    } else {
        4_096
    };
    let buttons = payload["reply_markup"]["inline_keyboard"]
        .as_array()
        .map_or(0, |rows| {
            rows.iter().filter_map(Value::as_array).map(Vec::len).sum()
        });
    (over("text", text_limit) || over("caption", 1_024) || buttons > 100)
        .then(|| api_error(400, "Bad Request: message is too long"))
}

/// Refuses the contact picker in a group, as Telegram does.
pub fn contact_picker_error(payload: &Value) -> Option<TelegramApiError> {
    let in_group = payload["chat_id"]
        .as_str()
        .is_some_and(|id| id.starts_with('-'));
    (in_group && payload["reply_markup"]["keyboard"].is_array())
        .then(|| api_error(400, "Bad Request: BUTTON_TYPE_INVALID"))
}

/// Fails the test if any button would be shown cut off on a phone.
pub fn assert_labels_fit(payload: &Value) {
    let rows = payload["reply_markup"]["inline_keyboard"].as_array();
    for row in rows.into_iter().flatten().filter_map(Value::as_array) {
        for button in row {
            let label = button["text"].as_str().expect("label");
            assert!(
                label_width(label) <= label_width_limit(row.len()) && !label.contains('…'),
                "{label:?} is cut off with {} in the row",
                row.len()
            );
        }
    }
}

impl Api {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            next_message_id: AtomicI64::new(500),
            failure: Mutex::new(Box::new(|_, _| None)),
            chat_members: Mutex::new(Vec::new()),
            chats: Mutex::new(Vec::new()),
            hang_on: Mutex::new(None),
        }
    }

    pub fn fail_when(
        &self,
        hook: impl Fn(&str, &Value) -> Option<TelegramApiError> + Send + Sync + 'static,
    ) {
        *self.failure.lock().expect("lock") = Box::new(hook);
    }

    fn record(&self, method: &str, payload: Value) -> Result<i64, TelegramApiError> {
        assert_labels_fit(&payload);
        let already_answered = payload
            .pointer("/ephemeral_message_parameters/callback_query_id")
            .and_then(Value::as_str)
            .is_some_and(|cid| {
                self.calls.lock().expect("lock").iter().any(|(m, p)| {
                    m == "answerCallbackQuery"
                        && p.get("callback_query_id").and_then(Value::as_str) == Some(cid)
                })
            });
        let failed = if already_answered {
            Some(TelegramApiError {
                status_code: 400,
                description: "Bad Request: query is too old or already answered".to_owned(),
                retry_after_sec: None,
                migrate_to_chat_id: None,
            })
        } else {
            (self.failure.lock().expect("lock"))(method, &payload)
                .or_else(|| telegram_limit_error(&payload))
                .or_else(|| contact_picker_error(&payload))
        };
        self.calls
            .lock()
            .expect("lock")
            .push((method.to_owned(), payload));
        match failed {
            Some(err) => Err(err),
            None => Ok(self.next_message_id.fetch_add(1, Ordering::Relaxed)),
        }
    }

    pub fn message(
        &self,
        method: &str,
        payload: Value,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let id = self.record(method, payload)?;
        Ok(serde_json::from_value(json!({
            "message_id": id,
            "chat": { "id": 1, "type": "private" }
        }))
        .expect("valid message"))
    }

    /// Fails the test if a tap's button kept spinning while more than two messages went out. A
    /// reminder is the exception, because its answer says who got it.
    pub fn assert_answered_soon(&self, calls_before: usize, data: &str) {
        let calls = self.calls.lock().expect("lock");
        let waited_for: Vec<&str> = calls[calls_before..]
            .iter()
            .map(|(method, _)| method.as_str())
            .take_while(|method| *method != "answerCallbackQuery")
            .filter(|method| !method.starts_with("get"))
            .collect();
        assert!(
            waited_for.len() <= 2 || data.starts_with("rmd:"),
            "{data} was answered only after {waited_for:?}"
        );
    }

    pub fn take(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut *self.calls.lock().expect("lock"))
    }

    pub fn sent_to(&self, chat_id: i64) -> Vec<Value> {
        let want = chat_id.to_string();
        self.calls
            .lock()
            .expect("lock")
            .iter()
            .filter(|(m, p)| {
                (m == "sendMessage" || m == "sendPhoto") && p["chat_id"] == want.as_str()
            })
            .map(|(_, p)| p.clone())
            .collect()
    }

    pub fn last_toast(&self) -> String {
        self.calls
            .lock()
            .expect("lock")
            .iter()
            .rev()
            .find(|(m, _)| m == "answerCallbackQuery")
            .map(|(_, p)| p["text"].as_str().unwrap_or_default().to_owned())
            .unwrap_or_default()
    }
}

impl TelegramApi for Api {
    async fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.message("sendMessage", serde_json::to_value(&req).expect("json"))
    }

    async fn send_photo(&self, req: SendPhotoRequest) -> Result<TelegramMessage, TelegramApiError> {
        self.message(
            "sendPhoto",
            json!({
                "chat_id": req.chat_id,
                "caption": req.caption,
                "reply_markup": req.reply_markup,
                "ephemeral": req.ephemeral,
            }),
        )
    }

    async fn send_photo_file_id(
        &self,
        req: SendPhotoFileIdRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.message(
            "sendPhoto",
            json!({ "chat_id": req.chat_id, "caption": req.caption }),
        )
    }

    async fn send_document(
        &self,
        req: SendDocumentRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        let text = String::from_utf8_lossy(&req.bytes).into_owned();
        self.message(
            "sendDocument",
            json!({ "chat_id": req.chat_id, "text_inside": text }),
        )
    }

    async fn edit_message_text(
        &self,
        req: EditMessageTextRequest,
    ) -> Result<TelegramMessage, TelegramApiError> {
        self.message("editMessageText", serde_json::to_value(&req).expect("json"))
    }

    async fn answer_callback_query(
        &self,
        req: AnswerCallbackQueryRequest,
    ) -> Result<(), TelegramApiError> {
        self.record(
            "answerCallbackQuery",
            serde_json::to_value(&req).expect("json"),
        )
        .map(|_| ())
    }

    async fn delete_message(&self, chat_id: &str, message_id: i64) -> Result<(), TelegramApiError> {
        self.record(
            "deleteMessage",
            json!({ "chat_id": chat_id, "message_id": message_id }),
        )
        .map(|_| ())
    }

    async fn raw_call(&self, method: &str, payload: &Value) -> Result<Value, TelegramApiError> {
        let hang = *self.hang_on.lock().expect("lock");
        if hang.is_some_and(|chat_id| is_chat(payload, chat_id)) {
            std::future::pending::<()>().await;
        }
        let id = self.record(method, payload.clone())?;
        if method == "getChatMember" {
            let uid = payload["user_id"].as_i64().unwrap_or_default();
            return self
                .chat_members
                .lock()
                .expect("lock")
                .iter()
                .find(|(listed, _)| *listed == uid)
                .map_or_else(|| Ok(json!({ "status": "member" })), |(_, res)| res.clone());
        }
        if method == "getChat" {
            let uid = payload["chat_id"].as_str().and_then(|id| id.parse().ok());
            let chats = self.chats.lock().expect("lock");
            let found = chats.iter().find(|(listed, _)| Some(*listed) == uid);
            return found
                .map(|(uid, username)| json!({ "id": uid, "username": username }))
                .ok_or_else(|| api_error(400, "Bad Request: chat not found"));
        }
        Ok(json!({ "message_id": id }))
    }
}

/// Converts `YYYY-MM-DDTHH:MM:SSZ` into Unix seconds.
pub fn unix(iso: &str) -> i64 {
    let date = CivilDate::parse(&iso[..10]).expect("date");
    let epoch = CivilDate::new(1970, 1, 1).expect("epoch");
    let num = |range: std::ops::Range<usize>| iso[range].parse::<i64>().expect("number");
    epoch.diff_days(date) * 86_400 + num(11..13) * 3_600 + num(14..16) * 60 + num(17..19)
}

pub fn date(s: &str) -> CivilDate {
    CivilDate::parse(s).expect("date")
}

pub struct World {
    pub repo: CenvyRepository<SqliteExecutor>,
    pub api: Api,
    pub ids: SeqIds,
    pub next_query: AtomicU64,
}

pub struct PlanSpec {
    pub cadence: Cadence,
    pub anchor_day: u8,
    pub next_bill_date: &'static str,
    pub chat_id: i64,
}

impl Default for PlanSpec {
    fn default() -> Self {
        Self {
            cadence: Cadence::Monthly,
            anchor_day: 5,
            next_bill_date: "2027-02-05",
            chat_id: GROUP,
        }
    }
}

impl World {
    /// A S$10 plan hosted by `HOST` (who does not share) with `ALICE` and `BOB` at S$5 each.
    pub async fn new(spec: PlanSpec) -> Self {
        let exec = SqliteExecutor::open_in_memory().expect("sqlite");
        run_migrations(&exec).await.expect("migrations");
        let repo = CenvyRepository::new(exec, ProxyCipher::from_raw_key(&[7u8; 32]));
        let now = "2027-01-01T00:00:00Z";
        for (uid, name, username) in [
            (HOST, "Host", Some("host_sg")),
            (ALICE, "Alice", Some("alice_sg")),
            (BOB, "Bob", None),
        ] {
            repo.upsert_user(&uid.to_string(), name, username, Some(true), None, now)
                .await
                .expect("user");
        }
        repo.create_plan(&CreatePlanInput {
            id: PLAN.to_owned(),
            chat_id: spec.chat_id.to_string(),
            chat_title: None,
            name: "Music".to_owned(),
            host_user_id: HOST.to_string(),
            proxy: PayNowProxy::parse("91234567").expect("proxy"),
            total_cents: 1_000,
            cadence: spec.cadence,
            anchor_day: spec.anchor_day,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: false,
            split_seats: None,
            reminder_days: vec![3, 7, 14],
            next_bill_date: date(spec.next_bill_date),
            now_iso: now.to_owned(),
        })
        .await
        .expect("plan");
        for uid in [ALICE, BOB] {
            repo.upsert_plan_member(PLAN, &uid.to_string(), MemberStatus::Active, now)
                .await
                .expect("member");
        }
        Self {
            repo,
            api: Api::new(),
            ids: SeqIds(AtomicU64::new(1)),
            next_query: AtomicU64::new(1),
        }
    }

    pub fn ctx<'a>(&'a self, now_iso: &'a str) -> BotContext<'a, SqliteExecutor, Api, SeqIds> {
        BotContext {
            topic: None,
            repo: &self.repo,
            api: &self.api,
            ids: &self.ids,
            bot_username: "TestBot",
            now_unix_secs: unix(now_iso),
            now_iso,
        }
    }

    pub async fn tick(&self, now_iso: &str) -> TickStats {
        run_scheduled_tick(&self.ctx(now_iso), ScheduledTickOptions::default())
            .await
            .expect("tick")
    }

    pub async fn update(&self, now_iso: &str, update: Value) -> Result<(), BotError> {
        let parsed: TelegramUpdate = serde_json::from_value(update).expect("valid update");
        handle_telegram_update(&parsed, &self.ctx(now_iso)).await
    }

    /// Taps an inline button under a bot message in `chat_id`, whose visible text is `text`.
    pub async fn tap_on(
        &self,
        now_iso: &str,
        user: i64,
        chat_id: i64,
        text: &str,
        data: &str,
    ) -> Result<(), BotError> {
        let message_id = self.message_with(data).unwrap_or(77);
        self.tap_under(now_iso, user, chat_id, message_id, text, data)
            .await
    }

    /// The ID of the newest message that has this button.
    pub fn message_with(&self, data: &str) -> Option<i64> {
        let calls = self.api.calls.lock().expect("lock");
        let next = self.api.next_message_id.load(Ordering::Relaxed);
        let from_end = calls.iter().rev().position(|(_, p)| {
            let rows = p["reply_markup"]["inline_keyboard"].as_array();
            let mut buttons = rows.into_iter().flatten().filter_map(Value::as_array);
            buttons.any(|row| row.iter().any(|b| b["callback_data"] == data))
        })?;
        let (_, payload) = &calls[calls.len() - 1 - from_end];
        // An edit keeps the message's own ID.
        let edited = payload["message_id"].as_i64();
        Some(edited.unwrap_or(next - 1 - from_end as i64))
    }

    /// Taps a button under one particular message, for example an old one.
    pub async fn tap_under(
        &self,
        now_iso: &str,
        user: i64,
        chat_id: i64,
        message_id: i64,
        text: &str,
        data: &str,
    ) -> Result<(), BotError> {
        let q = self.next_query.fetch_add(1, Ordering::Relaxed);
        let chat_type = if chat_id < 0 { "supergroup" } else { "private" };
        let calls_before = self.api.calls.lock().expect("lock").len();
        let result = self
            .update(
                now_iso,
                json!({
                    "update_id": q,
                    "callback_query": {
                        "id": format!("cq-{q}"),
                        "from": { "id": user, "first_name": "Tapper" },
                        "message": {
                            "message_id": message_id,
                            "chat": { "id": chat_id, "type": chat_type },
                            "text": text,
                        },
                        "data": data,
                    }
                }),
            )
            .await;
        self.api.assert_answered_soon(calls_before, data);
        result
    }

    pub async fn tap(&self, now_iso: &str, user: i64, data: &str) {
        self.tap_on(now_iso, user, user, "", data)
            .await
            .unwrap_or_else(|err| panic!("{data}: {err:?}"));
    }

    /// The callback data of the first button whose label contains `label` in the newest message.
    pub fn button(&self, label: &str) -> String {
        let calls = self.api.calls.lock().expect("lock");
        calls
            .iter()
            .rev()
            .filter_map(|(_, p)| p["reply_markup"]["inline_keyboard"].as_array())
            .flatten()
            .filter_map(Value::as_array)
            .flatten()
            .find(|b| b["text"].as_str().is_some_and(|t| t.contains(label)))
            .and_then(|b| b["callback_data"].as_str())
            .unwrap_or_else(|| panic!("no button labelled {label:?}"))
            .to_owned()
    }

    /// Charges a member one share on top of the bill.
    pub async fn charge_extra(&self, now_iso: &str, uid: i64) {
        self.tap(now_iso, HOST, &format!("mem:pln-1:cs:{uid}"))
            .await;
        self.tap(now_iso, HOST, &self.button("Extra")).await;
    }

    pub async fn change_bill_day(&self, now_iso: &str, day: u8) {
        self.tap(now_iso, HOST, "ed:pln-1:day").await;
        self.say(now_iso, HOST, &day.to_string()).await;
    }

    /// The labels of all buttons under the newest message that has any.
    pub fn labels(&self) -> Vec<String> {
        self.button_rows().into_iter().flatten().collect()
    }

    /// The button labels grouped by row under the newest message that has any.
    pub fn button_rows(&self) -> Vec<Vec<String>> {
        let calls = self.api.calls.lock().expect("lock");
        calls
            .iter()
            .rev()
            .find_map(|(_, p)| p["reply_markup"]["inline_keyboard"].as_array())
            .expect("a message with buttons")
            .iter()
            .filter_map(Value::as_array)
            .map(|row| {
                row.iter()
                    .map(|b| b["text"].as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .collect()
    }

    pub async fn next_bill(&self) -> String {
        let plan = self.repo.get_plan(PLAN).await.expect("plan").expect("some");
        plan.plan.next_bill_date.to_string()
    }

    pub async fn balance(&self, uid: i64) -> i64 {
        let entries = self.repo.list_ledger_entries(PLAN).await.expect("ledger");
        compute_member_balances(&entries)
            .expect("balances")
            .get(&uid.to_string())
            .copied()
            .unwrap_or(0)
    }

    pub async fn count(&self, sql: &str) -> i64 {
        self.repo
            .executor()
            .query_one(sql, &[])
            .await
            .expect("query")
            .expect("row")
            .get_i64(0)
            .expect("count")
    }

    pub async fn owe(&self, uid: i64, cents: i64, now_iso: &str) {
        self.repo
            .append_ledger_entry(&LedgerEntry {
                id: self.ids.next_id("seed"),
                plan_id: PLAN.to_owned(),
                cycle_id: None,
                member_user_id: uid.to_string(),
                kind: LedgerEntryKind::Adjustment,
                amount_cents: cents,
                note: None,
                actor_user_id: HOST.to_string(),
                created_at: now_iso.to_owned(),
            })
            .await
            .expect("ledger entry");
    }

    pub async fn set_member_in_group(&self, uid: i64, result: Result<Value, TelegramApiError>) {
        let mut members = self.api.chat_members.lock().expect("lock");
        members.retain(|(listed, _)| *listed != uid);
        members.push((uid, result));
    }

    pub async fn activity(&self) -> Vec<(String, String)> {
        self.repo
            .list_recent_activity(PLAN, 50)
            .await
            .expect("activity")
            .into_iter()
            .map(|row| (row.event_type, row.detail.unwrap_or_default()))
            .collect()
    }

    pub async fn sql(&self, sql: &str, params: &[&str]) {
        let params: Vec<SqlValue> = params
            .iter()
            .map(|p| SqlValue::Text((*p).to_owned()))
            .collect();
        self.repo
            .executor()
            .execute(sql, &params)
            .await
            .expect("sql");
    }

    pub async fn set_next_bill(&self, next: &str) {
        self.repo
            .update_plan(
                PLAN,
                &PlanPatch {
                    next_bill_date: Some(date(next)),
                    ..PlanPatch::default()
                },
                "2027-01-01T00:00:00Z",
            )
            .await
            .expect("update plan");
    }

    /// Replies to the newest prompt in a private chat.
    pub async fn say(&self, now_iso: &str, user: i64, text: &str) {
        let q = self.next_query.fetch_add(1, Ordering::Relaxed);
        self.update(
            now_iso,
            json!({
                "update_id": q,
                "message": {
                    "message_id": 1_000 + q,
                    "from": { "id": user, "first_name": "Host" },
                    "chat": { "id": user, "type": "private" },
                    "text": text,
                }
            }),
        )
        .await
        .expect("message handled");
    }
}

impl World {
    /// Sends a raw message from `from` in `chat_id`. `extra` is merged over its usual fields.
    pub async fn message(&self, now_iso: &str, from: i64, chat_id: i64, extra: Value) {
        let q = self.next_query.fetch_add(1, Ordering::Relaxed);
        let name = match from {
            HOST => "Host",
            ALICE => "Alice",
            BOB => "Bob",
            _ => "Someone",
        };
        let chat_type = if chat_id < 0 { "supergroup" } else { "private" };
        let mut message = json!({
            "message_id": 1_000 + q,
            "from": { "id": from, "first_name": name },
            "chat": { "id": chat_id, "type": chat_type },
        });
        let fields = message.as_object_mut().expect("object");
        for (key, value) in extra.as_object().expect("object") {
            fields.insert(key.clone(), value.clone());
        }
        self.update(now_iso, json!({ "update_id": q, "message": message }))
            .await
            .expect("message handled");
    }

    /// Replies to one of the bot's own messages.
    pub async fn answer(
        &self,
        now_iso: &str,
        from: i64,
        chat_id: i64,
        question: &(i64, Value),
        text: &str,
    ) {
        let chat_type = if chat_id < 0 { "supergroup" } else { "private" };
        let (message_id, sent) = question;
        let reply = json!({
            "text": text,
            "reply_to_message": {
                "message_id": message_id,
                "from": { "id": 999, "is_bot": true, "first_name": "Cenvy" },
                "chat": { "id": chat_id, "type": chat_type },
                "text": sent["text"],
                "entities": [{
                    "type": "text_mention", "offset": 0, "length": 1,
                    "user": { "id": from, "first_name": "X" },
                }],
            }
        });
        self.message(now_iso, from, chat_id, reply).await;
    }

    /// The newest message the bot asked a question with, and its ID.
    pub fn question(&self) -> (i64, Value) {
        let calls = self.api.calls.lock().expect("lock");
        let next = self.api.next_message_id.load(Ordering::Relaxed);
        // IDs are handed out in order, one per call that worked.
        let from_end = calls
            .iter()
            .rev()
            .position(|(m, p)| {
                m == "sendMessage"
                    && (p["reply_markup"]["force_reply"] == json!(true)
                        || p["reply_markup"]["keyboard"].is_array())
            })
            .expect("a question");
        let (_, payload) = &calls[calls.len() - 1 - from_end];
        (next - 1 - from_end as i64, payload.clone())
    }

    /// The text of the newest message or screen that shows one.
    pub fn screen(&self) -> String {
        let calls = self.api.calls.lock().expect("lock");
        calls
            .iter()
            .rev()
            .find(|(m, _)| m == "sendMessage" || m == "editMessageText")
            .map(|(_, p)| p["text"].as_str().unwrap_or_default().to_owned())
            .unwrap_or_default()
    }

    /// Everything the bot has written to a chat since the last `take`.
    pub fn said_to(&self, chat_id: i64) -> String {
        texts(&self.api.sent_to(chat_id)).join("\n---\n")
    }

    pub fn calls_to(&self, method: &str) -> Vec<Value> {
        let calls = self.api.calls.lock().expect("lock");
        let of_method = calls.iter().filter(|(m, _)| m == method);
        of_method.map(|(_, p)| p.clone()).collect()
    }

    pub fn calls_of(&self, method: &str) -> usize {
        let calls = self.api.calls.lock().expect("lock");
        calls.iter().filter(|(m, _)| m == method).count()
    }
}

pub fn texts(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .map(|m| m["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// A plan billed on 5 January with both members still owing S$5.
pub async fn billed_world() -> World {
    let w = World::new(PlanSpec {
        next_bill_date: "2027-01-05",
        ..PlanSpec::default()
    })
    .await;
    w.tick("2027-01-05T02:00:00Z").await;
    w.api.take();
    w
}

pub async fn claim(w: &World, uid: i64, now_iso: &str) {
    w.tap(now_iso, uid, "paid:pln-1").await;
}

pub async fn say_as_reply(w: &World, now_iso: &str, from: i64, to: i64, text: &str) {
    w.update(
        now_iso,
        json!({
            "update_id": 970,
            "message": {
                "message_id": 970,
                "chat": { "id": GROUP, "type": "supergroup" },
                "from": { "id": from, "first_name": "Host" },
                "text": text,
                "reply_to_message": {
                    "message_id": 969,
                    "chat": { "id": GROUP, "type": "supergroup" },
                    "from": { "id": to, "first_name": "Someone" },
                    "text": "hi",
                }
            }
        }),
    )
    .await
    .expect("command");
}

pub async fn member_status(w: &World, uid: i64) -> MemberStatus {
    w.repo
        .list_plan_members(PLAN)
        .await
        .expect("members")
        .into_iter()
        .find(|m| m.user_id == uid.to_string())
        .expect("member")
        .status
}
