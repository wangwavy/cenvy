//! Payment reminders sent by the host's Remind button, plus the pieces the scheduled reminders in
//! [`crate::scheduler`] share with it.

use std::collections::{BTreeMap, BTreeSet};

use futures_util::future::join_all;
use ledger_core::{
    CivilDate, LedgerEntry, LedgerEntryKind, PlanStatus, ReminderTone, compute_member_balances,
    debts_since, member_reminder_offset, overdue_members, tone_for_offset,
};
use storage::{ReminderLogEntry, SqlExecutor};

use crate::access::plan_for_host;
use crate::billing::{message_json, pay_keyboard, private_pay_keyboard};
use crate::callbacks::CallbackAction;
use crate::callbacks_handler::MAX_CALLBACK_ALERT_CHARS;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{
    ReminderMember, counted, format_reminder_text, member_label, truncate_label,
};
use crate::outgoing::{CALLS_AT_ONCE, send_dm, send_to_plan_chat};
use crate::reach::{GroupRoll, Presence};
use crate::replies::answer_callback;
use crate::setup_flow::callback_button;
use crate::telegram_api::{InlineKeyboardMarkup, TelegramApi, TelegramCallbackQuery};

/// Shortest gap between two reminder rounds on the same plan.
const REMIND_COOLDOWN_SECS: i64 = 10 * 60;

/// An overdue member with everything needed to address and reach them.
pub(crate) struct ReminderTarget {
    pub user_id: String,
    name: String,
    username: Option<String>,
    owed_cents: u64,
    pub dm_enabled: bool,
}

/// A queued reminder, as its dedupe key says.
pub(crate) struct QueuedReminder<'a> {
    pub cycle_id: &'a str,
    pub offset: &'a str,
    pub user_ids: Vec<&'a str>,
    pub chat_id: &'a str,
    pub queued_at: &'a str,
    pub is_group: bool,
}

impl ReminderTarget {
    pub(crate) fn as_member(&self) -> ReminderMember<'_> {
        ReminderMember {
            user_id: &self.user_id,
            display_name: &self.name,
            username: self.username.as_deref(),
            amount_owed_cents: self.owed_cents,
        }
    }
}

pub(crate) async fn load_reminder_targets<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    owed: &[(&str, u64)],
) -> Result<Vec<ReminderTarget>, BotError> {
    let user_ids: Vec<&str> = owed.iter().map(|&(uid, _)| uid).collect();
    let users = ctx.repo.get_users_by_ids(&user_ids).await?;
    let nicknames = ctx.repo.list_plan_member_nicknames(plan_id).await?;
    Ok(owed
        .iter()
        .map(|&(uid, owed_cents)| {
            let user = users.get(uid);
            ReminderTarget {
                user_id: uid.to_owned(),
                name: member_label(uid, nicknames.get(uid).map(String::as_str), user),
                username: user.and_then(|u| u.username.clone()),
                owed_cents,
                dm_enabled: user.is_some_and(|u| u.dm_enabled),
            }
        })
        .collect())
}

/// Starts the plan's reminder cooldown, returning `false` if one is already running.
pub(crate) async fn start_reminder_cooldown<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
) -> Result<bool, BotError> {
    Ok(ctx
        .repo
        .claim_idempotency_key(
            &cooldown_key(plan_id),
            &ctx.iso_plus_secs(REMIND_COOLDOWN_SECS),
            ctx.now_iso,
        )
        .await?)
}

/// Ends the cooldown early, after a round that reached nobody.
pub(crate) async fn release_reminder_cooldown<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
) -> Result<(), BotError> {
    Ok(ctx
        .repo
        .release_idempotency_key(&cooldown_key(plan_id))
        .await?)
}

fn cooldown_key(plan_id: &str) -> String {
    format!("remind:{plan_id}")
}

/// Returns the newest month a member was billed for, which can be later than the plan's newest
/// bill (`cycle_key`) when the host charged them ahead by hand.
pub(crate) fn newest_billed_month<'a>(
    entries: &'a [LedgerEntry],
    user_id: &str,
    cycle_key: &'a str,
) -> &'a str {
    entries
        .iter()
        .filter(|e| e.kind == LedgerEntryKind::Debit && e.member_user_id == user_id)
        .filter_map(|e| e.note.as_deref())
        .filter(|note| is_cycle_key(note))
        .fold(cycle_key, |newest, month| newest.max(month))
}

fn is_cycle_key(note: &str) -> bool {
    CivilDate::parse(&format!("{note}-01")).is_ok()
}

/// Writes a queued reminder for those of `user_ids` who still have to be reminded. `None` if that
/// is nobody, or if a newer bill has replaced this one. Someone the host reminded since is left out.
pub(crate) async fn render_queued_reminder<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    reminder: QueuedReminder<'_>,
) -> Result<Option<String>, BotError> {
    let Some(plan_rec) = ctx.repo.get_plan(plan_id).await? else {
        return Ok(None);
    };
    let plan = &plan_rec.plan;
    let latest_cycle = ctx.repo.get_latest_cycle(plan_id).await?;
    let Some(cycle) = latest_cycle.filter(|cycle| cycle.id == reminder.cycle_id) else {
        return Ok(None);
    };
    if plan.status == PlanStatus::Archived {
        return Ok(None);
    }
    if reminder.is_group && (!reminder.chat_id.starts_with('-') || reminder.chat_id != plan.chat_id)
    {
        return Ok(None);
    }
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let pending_claims = ctx.repo.list_pending_claims(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let mut owed = overdue_members(plan, &members, &balances, &pending_claims, ctx.today_sgt());
    // Never publicly name someone in a group reminder unless presence confirms they may be in the
    // group (prevents leaking members into another group after a move or after they left).
    let mut group_roll = if reminder.is_group {
        GroupRoll::load(ctx, reminder.chat_id).await?
    } else {
        None
    };
    if let Some(roll) = &mut group_roll {
        roll.try_closed_group_again(ctx);
    }
    // Someone whose next reminder is due by now gets that one instead.
    let since = debts_since(&entries)?;
    let sent_for: u16 = reminder.offset.parse().unwrap_or(0);
    let today_sgt = ctx.today_sgt();
    let logs = ctx.repo.list_sent_reminder_offsets(&cycle.id).await?;
    let reminded_since: BTreeSet<&str> = logs
        .iter()
        .filter(|(_, sent_at)| sent_at.as_str() > reminder.queued_at)
        .map(|((uid, _), _)| uid.as_str())
        .collect();
    owed.retain(|(uid, _)| {
        let in_group = if reminder.is_group {
            group_roll.as_ref().is_some_and(|roll| {
                !roll.has_left(uid) && roll.known(ctx, uid).is_some_and(Presence::may_be_in)
            })
        } else {
            true
        };
        let since = since.get(*uid).copied();
        let on_day = member_reminder_offset(&plan.reminder_days, cycle.due_date, since, today_sgt);
        in_group
            && reminder.user_ids.contains(uid)
            && !reminded_since.contains(uid)
            && on_day.is_some_and(|day| day <= sent_for)
    });
    if owed.is_empty() {
        return Ok(None);
    }

    let month = owed
        .iter()
        .fold(cycle.cycle_key.as_str(), |newest, (uid, _)| {
            newest.max(newest_billed_month(&entries, uid, &cycle.cycle_key))
        });
    let targets = load_reminder_targets(ctx, plan_id, &owed).await?;
    let named: Vec<ReminderMember<'_>> = targets.iter().map(ReminderTarget::as_member).collect();
    let tone = tone_for_offset(sent_for);
    let text = format_reminder_text(&plan.name, month, tone, &named, &plan_rec.paynow_proxy_mask);
    let pay = match &targets[..] {
        [target] if !reminder.chat_id.starts_with('-') => private_pay(plan_id, target, &balances),
        _ => pay_keyboard(plan_id),
    };
    let keyboard = with_snooze(pay, plan_id);
    message_json(reminder.chat_id, plan_rec.topic_id, text, keyboard).map(Some)
}

/// Describes who a group plan's reminder reached, for the activity log.
pub(crate) fn reached_detail(in_group: usize, by_dm: usize, both: usize) -> String {
    let group_only = in_group - both;
    let dm_only = by_dm - both;
    match (in_group, by_dm) {
        (0, _) => format!("DM only: {by_dm}"),
        (_, 0) => format!("group only: {in_group}"),
        _ if group_only > 0 => format!("{by_dm} DM, {group_only} group only"),
        _ if dm_only > 0 => format!("DM + group: {both}, DM only: {dm_only}"),
        _ => format!("DM + group: {both}"),
    }
}

/// Handles the host's Remind button.
///
/// Reminds everyone the scheduled reminder would (owing, no pending claim, not snoozed), at most
/// once per cooldown, and records who was reached so the scheduled one does not repeat it.
pub(crate) async fn handle_remind_now_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let refusal = "Only the host can send reminders.";
    let Some(plan_record) = plan_for_host(cq, ctx, plan_id, refusal, answered).await? else {
        return Ok(());
    };
    let plan = &plan_record.plan;
    if plan.status == PlanStatus::Archived {
        return answer_callback(ctx, &cq.id, "Plan is archived.", true, answered).await;
    }

    let latest_cycle = ctx.repo.get_latest_cycle(plan_id).await?;
    let members = ctx.repo.list_plan_members(plan_id).await?;
    let pending_claims = ctx.repo.list_pending_claims(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = compute_member_balances(&entries)?;
    let today_sgt = ctx.today_sgt();

    let owed = overdue_members(plan, &members, &balances, &pending_claims, today_sgt);
    if owed.is_empty() {
        let text = "Nobody needs a reminder: everyone has paid, says they paid, or snoozed.";
        return answer_callback(ctx, &cq.id, text, false, answered).await;
    }
    if !start_reminder_cooldown(ctx, plan_id).await? {
        let text = "Already reminded in the last 10 minutes.";
        return answer_callback(ctx, &cq.id, text, true, answered).await;
    }

    let targets = load_reminder_targets(ctx, plan_id, &owed).await?;
    let fallback_cycle = today_sgt.cycle_key();
    let cycle_key = latest_cycle
        .as_ref()
        .map_or(fallback_cycle.as_str(), |c| c.cycle_key.as_str());
    let cycle_key = owed.iter().fold(cycle_key, |newest, (uid, _)| {
        newest.max(newest_billed_month(&entries, uid, cycle_key))
    });
    let render = |members: &[ReminderMember<'_>]| {
        format_reminder_text(
            &plan.name,
            cycle_key,
            ReminderTone::Gentle,
            members,
            &plan_record.paynow_proxy_mask,
        )
    };

    let is_group_plan = plan.chat_id.starts_with('-');
    let mut in_group: BTreeSet<&str> = BTreeSet::new();
    let mut by_dm: BTreeSet<&str> = BTreeSet::new();
    let mut group_failed = false;
    let mut refused: BTreeSet<&str> = BTreeSet::new();
    // Telegram may have sent a message whose answer never came back. Counting it as sent is safer
    // than asking twice for the same money.
    let mut unsure = false;
    if let Some(mut roll) = GroupRoll::load(ctx, &plan.chat_id).await? {
        let user_ids: Vec<&str> = targets.iter().map(|t| t.user_id.as_str()).collect();
        let mut lookups = 15;
        roll.check_all(ctx, &user_ids, &mut lookups).await;
        let mut named = Vec::new();
        for target in &targets {
            let answer = roll.known(ctx, &target.user_id);
            if answer.is_some_and(Presence::may_be_in) {
                in_group.insert(&target.user_id);
                named.push(target.as_member());
            }
        }
        if !named.is_empty() {
            let text = render(&named);
            let keyboard = with_snooze(pay_keyboard(plan_id), plan_id);
            match send_to_plan_chat(ctx, &plan_record, text, Some(keyboard)).await {
                Ok(_) => {}
                Err(err) if err.is_delivery_unknown() => unsure = true,
                Err(_) => {
                    group_failed = true;
                    in_group.clear();
                }
            }
        }
    }
    let with_dms: Vec<&ReminderTarget> = targets.iter().filter(|t| t.dm_enabled).collect();
    let mut stop_dms = false;
    for some in with_dms.chunks(CALLS_AT_ONCE) {
        if stop_dms {
            for target in some {
                refused.insert(&target.user_id);
            }
            continue;
        }
        let sends = some.iter().map(|target| {
            let text = render(&[target.as_member()]);
            let keyboard = with_snooze(private_pay(plan_id, target, &balances), plan_id);
            send_dm(ctx, &target.user_id, text, Some(keyboard))
        });
        for (target, sent) in some.iter().zip(join_all(sends).await) {
            match sent {
                Ok(()) => {
                    by_dm.insert(&target.user_id);
                }
                Err(err) if err.is_delivery_unknown() => {
                    unsure = true;
                    by_dm.insert(&target.user_id);
                }
                Err(err) if err.is_person_gone() => {}
                Err(err) => {
                    if err.is_rate_limited() || err.is_unreachable() {
                        stop_dms = true;
                    }
                    refused.insert(&target.user_id);
                }
            }
        }
    }

    let reached: BTreeSet<&str> = in_group.union(&by_dm).copied().collect();
    let (mut busy, mut missed) = (Vec::new(), Vec::new());
    for target in &targets {
        let user_id = target.user_id.as_str();
        if refused.contains(user_id) && !reached.contains(user_id) {
            busy.push(target.name.clone());
        } else if !reached.contains(user_id) {
            missed.push(target.name.clone());
        }
    }
    let round = RemindRound {
        is_group_plan,
        group_failed,
        unsure,
        group: in_group.len(),
        dm: by_dm.len(),
        both: in_group.intersection(&by_dm).count(),
        busy,
        missed,
    };

    if reached.is_empty() {
        release_reminder_cooldown(ctx, plan_id).await?;
    } else {
        if let Some(cycle) = &latest_cycle {
            let since = debts_since(&entries)?;
            let days = &plan.reminder_days;
            let logs: Vec<ReminderLogEntry> = reached
                .iter()
                .filter_map(|&uid| {
                    let since = since.get(uid).copied();
                    let offset = member_reminder_offset(days, cycle.due_date, since, today_sgt)?;
                    Some(ReminderLogEntry {
                        plan_id: plan_id.to_owned(),
                        cycle_id: cycle.id.clone(),
                        member_user_id: uid.to_owned(),
                        offset_days: offset,
                    })
                })
                .collect();
            ctx.repo.record_reminders(&logs, &[], ctx.now_iso).await?;
        }
        log_plan_activity(
            ctx,
            plan_id,
            "reminder_sent",
            Some(&plan.host_user_id),
            None,
            None,
            Some(round.detail()),
        )
        .await;
    }

    let (text, alert) = round.toast(ctx.bot_username);
    let text = truncate_label(&text, MAX_CALLBACK_ALERT_CHARS);
    answer_callback(ctx, &cq.id, &text, alert, answered).await
}

/// Who the Remind button reached.
#[derive(Default)]
struct RemindRound {
    is_group_plan: bool,
    group_failed: bool,
    unsure: bool,
    /// How many members were named in the group, got a DM, or both.
    group: usize,
    dm: usize,
    both: usize,
    /// People Telegram didn't take a message for just now.
    busy: Vec<String>,
    /// People the bot has no way to reach.
    missed: Vec<String>,
}

impl RemindRound {
    /// Describes the round for the activity log.
    fn detail(&self) -> String {
        let (group, dm) = (self.group, self.dm);
        let missed = self.missed.len() + self.busy.len();
        match (self.is_group_plan, missed) {
            (true, 0) => reached_detail(group, dm, self.both),
            (true, _) => [("group", group), ("DM", dm), ("unreachable", missed)]
                .iter()
                .filter(|(_, count)| *count > 0)
                .map(|(label, count)| format!("{label}: {count}"))
                .collect::<Vec<_>>()
                .join(", "),
            (false, 0) => format!("DM: {dm}"),
            (false, _) => format!("DM: {dm}, not registered: {missed}"),
        }
    }

    /// Returns what to tell the host, and whether it needs a pop-up they have to close.
    fn toast(&self, bot: &str) -> (String, bool) {
        let (group, dm) = (self.group, self.dm);
        let names = format_short_name_list(&self.missed);
        let sent = match dm {
            0 => String::new(),
            _ => format!("🔔 Sent {}. ", counted(dm, "DM")),
        };
        if self.group_failed {
            let problem =
                "⚠️ Couldn't post in the group — check that the bot can send messages there.";
            return (format!("{sent}{problem}"), true);
        }
        if !self.busy.is_empty() {
            let who = format_short_name_list(&self.busy);
            let when = if group + dm == 0 {
                "a minute"
            } else {
                "10 minutes"
            };
            let text =
                format!("{sent}⚠️ Telegram didn't take the one for {who}. Try again in {when}.");
            return (text, true);
        }
        if group == 0 && dm == 0 {
            let text = if self.is_group_plan {
                format!(
                    "⚠️ Can't reach {names} — not in the group and hasn't started @{bot} yet. Share the invite link first."
                )
            } else {
                format!(
                    "⚠️ Couldn't DM {names} — they haven't started @{bot} yet. Share the invite link first."
                )
            };
            return (text, true);
        }
        if self.unsure {
            let text = "⚠️ Telegram didn't confirm every reminder, so some may not have arrived. Check before you send another.";
            return (text.to_owned(), true);
        }
        if !self.missed.is_empty() {
            let text = if !self.is_group_plan {
                format!("{sent}⚠️ {names} hasn't started @{bot} yet.")
            } else if group > 0 {
                let reached = group + dm - self.both;
                format!(
                    "🔔 Reminded {reached} ({group} in group, {dm} via DM). ⚠️ Can't reach {names} — not in group or Bot DM."
                )
            } else {
                format!("{sent}⚠️ Can't reach {names} — not in group or Bot DM.")
            };
            return (text, true);
        }
        let people = match group + dm - self.both {
            1 => "1 person".to_owned(),
            count => format!("{count} people"),
        };
        let text = match (group, dm) {
            (0, _) => format!("🔔 Reminded {people} by DM."),
            (_, 0) => format!("🔔 Reminded {people} in the group."),
            _ => format!("🔔 Reminded {people}."),
        };
        (text, false)
    }
}

fn format_short_name_list(names: &[String]) -> String {
    match names {
        [] => "member".to_string(),
        [a] => truncate_label(a, 24),
        [a, b] => format!("{}, {}", truncate_label(a, 20), truncate_label(b, 20)),
        [a, b, rest @ ..] => format!(
            "{}, {} +{} more",
            truncate_label(a, 18),
            truncate_label(b, 18),
            rest.len()
        ),
    }
}

fn private_pay(
    plan_id: &str,
    target: &ReminderTarget,
    balances: &BTreeMap<String, i64>,
) -> InlineKeyboardMarkup {
    let due = i64::try_from(target.owed_cents).unwrap_or(i64::MAX);
    let balance = balances.get(&target.user_id).copied().unwrap_or(due);
    private_pay_keyboard(plan_id, due, balance)
}

fn with_snooze(mut keyboard: InlineKeyboardMarkup, plan_id: &str) -> InlineKeyboardMarkup {
    let snooze = CallbackAction::Snooze {
        plan_id: plan_id.to_owned(),
    };
    let row = callback_button("😴 Snooze 48h", &snooze).map(|button| vec![button]);
    keyboard.inline_keyboard.extend(row);
    keyboard
}
