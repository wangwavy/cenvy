//! Random histories of one plan over more than a year. After every step the money has to be right,
//! and nobody may get a bill or a reminder twice.
//!
//! `RUNS=2000 cargo test --release -p telegram-bot --test random_history_tests` tries more of them.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use common::*;
use ledger_core::{
    PaymentClaim, Plan, PlanMember, PlanStatus, days_in_month, format_utc_rfc3339,
    preview_member_share_cents,
};

const DAY: i64 = 86_400;
const FIRST_PERSON: i64 = 40;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        let mut rng = Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..5 {
            rng.next();
        }
        rng
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }
}

/// Telegram, which refuses some calls. `take` returns the ones it accepted.
struct Flaky {
    accepted: Arc<Mutex<Vec<bool>>>,
    fail_percent: Arc<AtomicU64>,
}

impl Flaky {
    fn new(w: &World, seed: u64) -> Self {
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let fail_percent = Arc::new(AtomicU64::new(0));
        let (seen, percent) = (Arc::clone(&accepted), Arc::clone(&fail_percent));
        let rng = Mutex::new(Rng::new(seed ^ 0xABCD_EF01_2345));
        w.api.fail_when(move |_, _| {
            let mut rng = rng.lock().expect("lock");
            let fails = rng.below(100) < percent.load(Ordering::Relaxed);
            seen.lock().expect("lock").push(!fails);
            fails.then(|| match rng.below(3) {
                0 => api_error(0, "error sending request"),
                1 => api_error(500, "Internal Server Error"),
                _ => TelegramApiError {
                    retry_after_sec: Some(20),
                    ..api_error(429, "Too Many Requests")
                },
            })
        });
        Self {
            accepted,
            fail_percent,
        }
    }

    fn fail(&self, percent: u64) {
        self.fail_percent.store(percent, Ordering::Relaxed);
    }

    fn take(&self, w: &World) -> Vec<(String, Value)> {
        let accepted = std::mem::take(&mut *self.accepted.lock().expect("lock"));
        let calls = w.api.take();
        assert_eq!(
            accepted.len(),
            calls.len(),
            "a call broke one of the limits"
        );
        let calls = calls.into_iter().zip(accepted);
        calls.filter(|(_, ok)| *ok).map(|(call, _)| call).collect()
    }
}

struct History {
    seed: u64,
    w: World,
    rng: Rng,
    telegram: Flaky,
    is_flaky: bool,
    people: Vec<i64>,
    now: i64,
    log: Vec<String>,
    /// The titles of the bills each person got.
    bills: BTreeSet<(i64, String)>,
    /// Who got a reminder on which day.
    reminded: BTreeSet<(i64, CivilDate)>,
    /// Someone changed when the plan is billed since its last bill.
    is_rescheduled: bool,
}

impl History {
    async fn new(seed: u64, is_flaky: bool) -> Self {
        let mut rng = Rng::new(seed);
        let anchor_day = rng.pick(&[1_u8, 5, 15, 28, 29, 30, 31]);
        let w = World::new(PlanSpec {
            cadence: rng.pick(&[Cadence::Monthly, Cadence::Monthly, Cadence::Quarterly]),
            anchor_day,
            next_bill_date: "2027-10-01",
            chat_id: rng.pick(&[HOST, GROUP]),
        })
        .await;
        w.set_next_bill(&format!("2027-10-{anchor_day:02}")).await;
        let mut people = vec![ALICE, BOB];
        let joined = "2027-01-01T00:00:00Z";
        for uid in FIRST_PERSON..FIRST_PERSON + rng.below(4) as i64 {
            let (id, name) = (uid.to_string(), format!("P{uid}"));
            let added = w
                .repo
                .upsert_user(&id, &name, None, Some(true), None, joined);
            added.await.expect("user");
            let added = w
                .repo
                .upsert_plan_member(PLAN, &id, MemberStatus::Active, joined);
            added.await.expect("member");
            people.push(uid);
        }
        let telegram = Flaky::new(&w, seed);
        Self {
            seed,
            w,
            rng,
            telegram,
            is_flaky,
            people,
            now: unix("2027-09-28T00:10:00Z"),
            log: Vec::new(),
            bills: BTreeSet::new(),
            reminded: BTreeSet::new(),
            is_rescheduled: true,
        }
    }

    fn time(&self) -> String {
        format_utc_rfc3339(self.now)
    }

    fn story(&self) -> String {
        format!("seed {}\n{}", self.seed, self.log.join("\n"))
    }

    async fn plan(&self) -> Plan {
        let record = self.w.repo.get_plan(PLAN).await.expect("plan");
        record.expect("some").plan
    }

    async fn entries(&self) -> Vec<LedgerEntry> {
        self.w.repo.list_ledger_entries(PLAN).await.expect("ledger")
    }

    async fn members(&self) -> Vec<PlanMember> {
        self.w.repo.list_plan_members(PLAN).await.expect("members")
    }

    async fn claims(&self) -> Vec<PaymentClaim> {
        self.w.repo.list_pending_claims(PLAN).await.expect("claims")
    }

    /// Somebody taps a button, now and then twice. Checks that nobody's balance moved by anything
    /// but what the button is for.
    async fn tap_something(&mut self) {
        let plan = self.plan().await;
        let before = self.entries().await;
        let claims = self.claims().await;
        if self.is_flaky {
            let percent = self.rng.pick(&[0, 0, 30]);
            self.telegram.fail(percent);
        }
        let uid = self.rng.pick(&self.people);
        let id = uid.to_string();
        let owed = balance_of(&before, &id);
        let theirs = before.iter().filter(|e| e.member_user_id == id);
        let (known, last) = (theirs.clone().count(), theirs.clone().next_back());
        let claim = claims.iter().find(|claim| claim.member_user_id == id);
        let member = |action: &str| (HOST, format!("mem:pln-1:{action}:{uid}"), None);
        let edit = |field: String| (HOST, format!("ed:pln-1:{field}"), None);

        // Every change but these is a mistake.
        let mut allowed = vec![0];
        let act = self.rng.below(25);
        let (who, data, answer): (i64, String, Option<String>) = match act {
            0 | 1 => {
                allowed.push(-owed.max(0));
                member("mp")
            }
            2 => member(&format!("cx{known}")),
            3 | 4 => member(&format!("b{}", plan.next_bill_date.cycle_key())),
            5 | 6 => {
                allowed.extend(last.map(|entry| entry.amount_cents));
                member(&format!("un{known}"))
            }
            7 => member("p"),
            8 => member("r"),
            9 => member("rmok"),
            10 => {
                let cadences = [
                    "cad_monthly",
                    "cad_quarterly",
                    "cad_semiannual",
                    "cad_yearly",
                ];
                edit(self.rng.pick(&cadences).to_owned())
            }
            11 => {
                let fields = [
                    "seats_auto",
                    "seats_4",
                    "seat_yes",
                    "seat_no",
                    "rnd_up",
                    "rnd_turns",
                ];
                edit(self.rng.pick(&fields).to_owned())
            }
            12 => edit("pause".to_owned()),
            13 | 14 => edit("resume".to_owned()),
            15 => edit(format!("skipok_{}", plan.next_bill_date)),
            16 => edit(format!("rewind_{}", plan.next_bill_date)),
            17 => {
                let day = 1 + self.rng.below(31);
                (HOST, "ed:pln-1:day".to_owned(), Some(day.to_string()))
            }
            18 => {
                let price = format!("{}.{:02}", 1 + self.rng.below(40), self.rng.below(100));
                (HOST, "ed:pln-1:price".to_owned(), Some(price))
            }
            19 | 20 => (uid, "paid:pln-1".to_owned(), None),
            21 => match claim {
                Some(claim) => {
                    allowed.push(-i64::try_from(claim.amount_cents).expect("cents"));
                    (HOST, format!("ok2:{}", claim.id), None)
                }
                None => (uid, "qr:pln-1".to_owned(), None),
            },
            22 => match claim {
                Some(claim) => (HOST, format!("no:{}", claim.id), None),
                None => (HOST, "rmd:pln-1".to_owned(), None),
            },
            23 => {
                allowed.push(-777);
                let (who, data, _) = member("cr");
                (who, data, Some("7.77".to_owned()))
            }
            _ => {
                let taps = ["lv2:pln-1", "snz:pln-1", "pu:pln-1:500:500", "pe:pln-1:300"];
                (uid, self.rng.pick(&taps).to_owned(), None)
            }
        };
        self.is_rescheduled |= matches!(act, 10 | 12..=17);
        let time = self.time();
        self.log.push(format!("{time} {who} {data} {answer:?}"));
        for _ in 0..1 + self.rng.below(2) {
            // Telegram may refuse the answer, and then the handler fails too.
            let _ = self.w.tap_on(&time, who, who, "", &data).await;
        }
        if let Some(text) = &answer {
            let message = json!({
                "message_id": 5_000 + self.now % 1_000,
                "from": { "id": who, "first_name": "Host" },
                "chat": { "id": who, "type": "private" },
                "text": text,
            });
            let update = json!({ "update_id": 1, "message": message });
            let _ = self.w.update(&time, update).await;
        }
        if matches!(act, 9 | 24) && self.rng.below(2) == 0 {
            let back = self
                .w
                .repo
                .upsert_plan_member(PLAN, &id, MemberStatus::Active, &time);
            back.await.expect("back in the plan");
        }

        let after = self.entries().await;
        if matches!(act, 2..=4) {
            let share = preview_member_share_cents(&plan, &self.members().await, &id);
            allowed.extend(share.and_then(|cents| i64::try_from(cents).ok()));
        }
        for person in &self.people {
            let person_id = person.to_string();
            let change = balance_of(&after, &person_id) - balance_of(&before, &person_id);
            assert!(
                change == 0 || (*person == uid && allowed.contains(&change)),
                "{data} changed {person} by {change}, not by one of {allowed:?}\n{}",
                self.story()
            );
        }
        assert!(
            after.len() <= before.len() + 1,
            "{data} counted twice\n{}",
            self.story()
        );
        self.telegram.take(&self.w);
        self.now += self.rng.pick(&[1, 5, 60, 3_000]);
    }

    /// The bot's regular round, which at times is cut off in the middle.
    async fn tick(&mut self) {
        let (plan, before) = (self.plan().await, self.entries().await);
        let (claims, members) = (self.claims().await, self.members().await);
        let cycles_before = self.cycles().await;
        let time = self.time();
        let percent = if self.is_flaky {
            self.rng.pick(&[0, 0, 0, 20, 100])
        } else {
            0
        };
        self.telegram.fail(percent);
        let options = ScheduledTickOptions {
            max_batch: 1 + self.rng.below(20) as usize,
            ..ScheduledTickOptions::default()
        };
        if self.is_flaky && self.rng.below(12) == 0 {
            self.log.push(format!("{time} stopped while sending"));
            *self.w.api.hang_on.lock().expect("lock") = Some(self.rng.pick(&self.people));
            let ctx = self.w.ctx(&time);
            let mut round = Box::pin(run_scheduled_tick(&ctx, options));
            let mut waker = std::task::Context::from_waker(std::task::Waker::noop());
            let _ = std::future::Future::poll(round.as_mut(), &mut waker);
            drop(round);
            *self.w.api.hang_on.lock().expect("lock") = None;
        } else {
            let round = run_scheduled_tick(&self.w.ctx(&time), options).await;
            round.expect("tick");
        }

        let after = self.entries().await;
        let is_new = |entry: &&LedgerEntry| !before.iter().any(|old| old.id == entry.id);
        let new: Vec<&LedgerEntry> = after.iter().filter(is_new).collect();
        match self.cycles().await - cycles_before {
            0 => assert!(new.is_empty(), "charged without a bill\n{}", self.story()),
            1 => {
                self.check_bill(&plan, &members, &before, &after, &new)
                    .await
            }
            _ => panic!("two bills in one round\n{}", self.story()),
        }
        self.check_messages(&claims, &members, &after);
        // Usually half an hour to a day goes by. Now and then the bot is off for weeks.
        self.now += match self.rng.below(60) {
            0 => DAY * (1 + self.rng.below(45) as i64),
            1..=20 => DAY,
            21..=40 => DAY / 4,
            _ => DAY / 48,
        };
    }

    async fn cycles(&self) -> i64 {
        self.w.count("SELECT COUNT(*) FROM billing_cycles").await
    }

    async fn check_bill(
        &mut self,
        plan: &Plan,
        members: &[PlanMember],
        before: &[LedgerEntry],
        after: &[LedgerEntry],
        new: &[&LedgerEntry],
    ) {
        let sql = "SELECT id, due_date FROM billing_cycles ORDER BY cycle_index DESC LIMIT 2";
        let rows = self.w.repo.executor().query_all(sql, &[]).await;
        let rows = rows.expect("cycles");
        let cycle_id = rows[0].get_str(0).expect("id").to_owned();
        let due = date(rows[0].get_str(1).expect("date"));
        self.log.push(format!("{} billed {due}", self.time()));
        let story = self.story();

        let (today, hour) = sgt(self.now);
        assert!(
            hour >= 9 && due <= today && due == plan.next_bill_date,
            "{story}"
        );
        let days = days_in_month(due.year(), due.month()).expect("month");
        assert_eq!(due.day(), plan.anchor_day.min(days), "{story}");
        if let Some(earlier) = rows.get(1) {
            let months = |date: CivilDate| i64::from(date.year()) * 12 + i64::from(date.month());
            let gap = months(due) - months(date(earlier.get_str(1).expect("date")));
            let cadence = i64::from(plan.cadence.months());
            assert!(gap >= 1, "{story}");
            assert!(
                self.is_rescheduled || gap % cadence == 0,
                "{gap} months\n{story}"
            );
        }
        self.is_rescheduled = false;

        let active: Vec<&str> = members
            .iter()
            .filter(|m| m.status == MemberStatus::Active && m.user_id != plan.host_user_id)
            .map(|m| m.user_id.as_str())
            .collect();
        for entry in new {
            assert!(active.contains(&entry.member_user_id.as_str()), "{story}");
        }
        let total = i64::try_from(plan.total_cents).expect("cents");
        let people = active.len() as i64 + i64::from(plan.host_participates);
        let slots = people.max(plan.split_seats.map_or(0, i64::from));
        let shares = [total / slots, total / slots + i64::from(total % slots > 0)];
        for uid in active {
            let is_theirs = |e: &&LedgerEntry| e.member_user_id == uid;
            let is_ahead = |e: &&LedgerEntry| {
                e.cycle_id.is_none() && e.kind == LedgerEntryKind::Debit && e.note.is_some()
            };
            let ahead = before.iter().filter(is_theirs).filter(is_ahead).count();
            let in_bill = after.iter().filter(is_theirs);
            let in_bill: Vec<_> = in_bill
                .filter(|e| e.cycle_id.as_deref() == Some(&cycle_id))
                .collect();
            assert!(
                ahead <= 1 && in_bill.len() == 1,
                "{uid} was billed\n{story}"
            );
            let cents = in_bill[0].amount_cents;
            assert!(
                ahead == 1 || shares.contains(&cents),
                "{uid}: {cents}\n{story}"
            );
        }
    }

    /// Every message about money names what is still due, and nobody gets the same one twice.
    fn check_messages(
        &mut self,
        claims: &[PaymentClaim],
        members: &[PlanMember],
        entries: &[LedgerEntry],
    ) {
        let (today, _) = sgt(self.now);
        for (method, payload) in self.telegram.take(&self.w) {
            let uid = payload["chat_id"].as_str().and_then(|id| id.parse().ok());
            let Some(uid) = uid.filter(|uid| method == "sendMessage" && self.people.contains(uid))
            else {
                continue;
            };
            let id = uid.to_string();
            let text = payload["text"].as_str().expect("text");
            let waiting = claims.iter().filter(|claim| claim.member_user_id == id);
            let waiting: u64 = waiting.map(|claim| claim.amount_cents).sum();
            let due = balance_of(entries, &id) - i64::try_from(waiting).expect("cents");
            let money = format!("<b>S${}.{:02}</b>", due / 100, due % 100);
            assert!(
                due > 0 && text.contains(&money),
                "{uid} read {text}\n{}",
                self.story()
            );

            if text.starts_with('💳') {
                let title = text.lines().next().expect("title").to_owned();
                let is_first = self.bills.insert((uid, title));
                assert!(is_first, "{uid} got {text} again\n{}", self.story());
            } else {
                let is_first = self.reminded.insert((uid, today));
                assert!(is_first, "{uid} was reminded twice\n{}", self.story());
                let member = members.iter().find(|m| m.user_id == id);
                let snoozed = member.and_then(|m| m.snoozed_until_sgt);
                assert!(
                    snoozed.is_none_or(|until| today >= until),
                    "{}",
                    self.story()
                );
            }
        }
    }

    /// Once Telegram works again, nothing is left waiting and the plan goes on.
    async fn settle(&mut self) {
        self.telegram.fail(0);
        for _ in 0..120 {
            self.w.tick(&self.time()).await;
            self.now += DAY / 48;
        }
        let waiting = "SELECT COUNT(*) FROM outbox_messages WHERE status = 'pending'";
        assert_eq!(self.w.count(waiting).await, 0, "{}", self.story());
        if !self.is_flaky {
            let failed = "SELECT COUNT(*) FROM outbox_messages WHERE status = 'failed'";
            assert_eq!(self.w.count(failed).await, 0, "{}", self.story());
        }
        let plan = self.plan().await;
        let (today, _) = sgt(self.now);
        let is_stuck = plan.status == PlanStatus::Active && plan.next_bill_date < today;
        assert!(!is_stuck, "{}", self.story());
    }
}

fn balance_of(entries: &[LedgerEntry], uid: &str) -> i64 {
    let balances = compute_member_balances(entries).expect("balances");
    balances.get(uid).copied().unwrap_or(0)
}

fn sgt(unix_secs: i64) -> (CivilDate, u8) {
    ledger_core::sgt_date_and_hour_from_unix_secs(unix_secs).expect("time")
}

async fn try_histories(is_flaky: bool) {
    let runs = std::env::var("RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok());
    for seed in 1..=runs.unwrap_or(12) {
        let mut history = History::new(seed, is_flaky).await;
        while history.now < unix("2028-12-20T00:00:00Z") {
            // An edit first sends the bills it finds unsent, which has tests of its own.
            let plan = history.plan().await;
            let is_behind = plan.next_bill_date < sgt(history.now).0;
            if !is_behind && history.rng.below(100) < 14 {
                history.tap_something().await;
            } else {
                history.tick().await;
            }
        }
        history.settle().await;
    }
}

#[tokio::test]
async fn the_money_is_right_after_any_history() {
    try_histories(false).await;
}

#[tokio::test]
async fn the_money_is_right_when_telegram_fails_and_the_bot_stops() {
    try_histories(true).await;
}
