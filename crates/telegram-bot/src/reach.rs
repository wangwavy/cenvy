//! Where a member can be reached: in the plan's group, in their own chat with the bot, in both, or
//! nowhere.
//!
//! Only what Telegram itself has said about someone counts as being in or out of a group. It tells
//! a bot when people join or leave, and answers `getChatMember`, but without admin rights that
//! answer is not guaranteed.

use std::collections::BTreeMap;

use futures_util::future::join_all;
use ledger_core::Plan;
use storage::{GroupPeople, GroupPresence, SqlExecutor, UserRecord};

use crate::context::{BotContext, BotError, IdGenerator};
use crate::outgoing::CALLS_AT_ONCE;
use crate::telegram_api::{ChatMember, TelegramApi};

/// How long someone found in a group counts as being there. Leaving is noticed right away anyway.
const IN_GROUP_FOR_SECS: i64 = 24 * 60 * 60;
/// How long until Telegram is asked again about someone who was not there. This is shorter,
/// because until then they get no reminders in the group.
const ABSENT_FOR_SECS: i64 = 3 * 60 * 60;
/// How long a group the bot can't write in is left alone by the scheduled reminders. Telegram
/// doesn't tell when an admin lets the bot write again, so after that they try once more.
const CLOSED_FOR_SECS: i64 = 20 * 60 * 60;
/// Most questions to Telegram for one screen, so that it opens quickly.
const MAX_SCREEN_LOOKUPS: usize = 15;

/// Whether someone is in a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    In,
    Out,
    /// Telegram doesn't know this person in this group, or won't say.
    NotSeen,
    /// Telegram could not be asked.
    Unchecked,
}

impl Presence {
    /// Returns whether to name them in the group. Someone Telegram doesn't know there is left out,
    /// because their debt is not for people they don't share a group with. An outage is no reason
    /// to hide a reminder.
    pub(crate) fn may_be_in(self) -> bool {
        matches!(self, Presence::In | Presence::Unchecked)
    }
}

/// Where one member gets their bills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reach {
    /// `None` if the plan lives in a private chat.
    pub group: Option<Presence>,
    /// The bot itself can't post in the group, so nobody can be reached there.
    pub is_closed: bool,
    pub dm: bool,
    /// They had DMs once and turned them off.
    pub stopped_dms: bool,
}

impl Reach {
    /// Returns whether a bill would get to them, as far as Telegram has said.
    pub(crate) fn gets_bills(self) -> bool {
        self.dm || (!self.is_closed && self.group == Some(Presence::In))
    }

    pub(crate) fn label(self) -> &'static str {
        match (self.group, self.dm) {
            (Some(Presence::In), true) => "Group + DM",
            (Some(Presence::In), false) => "Group only",
            (Some(Presence::Out), true) => "DM only",
            (None | Some(Presence::NotSeen | Presence::Unchecked), true) => "DM",
            (None | Some(Presence::Out), false) => "⚠️ Can't be reached",
            (Some(Presence::NotSeen | Presence::Unchecked), false) => "No DM",
        }
    }

    /// Says what the label means for this person's bills, and what would change it.
    pub(crate) fn advice(self, bot_username: &str) -> String {
        let no_dms = if self.stopped_dms {
            "They turned my DMs off.".to_owned()
        } else {
            format!("For DMs too, they open @{bot_username} and tap Start.")
        };
        if self.is_closed {
            return match self.dm {
                true => "I can't post in the group, so they get bills by DM only.".to_owned(),
                false => "Gets no bills or reminders, because I can't post in the group. Add me back there.".to_owned(),
            };
        }
        match (self.group, self.dm) {
            (Some(Presence::In), true) => "Gets bills in the group and by DM.".to_owned(),
            (Some(Presence::In), false) => format!("Gets bills in the group. {no_dms}"),
            (Some(Presence::Out), true) => "Not in the group. Gets bills by DM.".to_owned(),
            (None, true) => "Gets bills by DM.".to_owned(),
            (Some(Presence::NotSeen | Presence::Unchecked), true) => {
                "Gets bills by DM. Telegram doesn't say if they're in the group. It does if you make me an admin there.".to_owned()
            }
            (Some(Presence::NotSeen | Presence::Unchecked), false) => {
                format!("Telegram doesn't say if they're in the group. {no_dms}")
            }
            (None, false) if self.stopped_dms => {
                "Gets no bills or reminders, because they turned my DMs off. Ask them to open your invite again.".to_owned()
            }
            (None, false) => {
                "Gets no bills or reminders until they open your invite.".to_owned()
            }
            (Some(Presence::Out), false) => {
                "Gets no bills or reminders: not in the group, and no DMs. Send them your invite."
                    .to_owned()
            }
        }
    }
}

fn is_group(chat_id: &str) -> bool {
    chat_id.starts_with('-')
}

/// Returns what is saved about someone, unless it is too old to go by.
fn saved_presence<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    saved: Option<&GroupPresence>,
) -> Option<Presence> {
    let saved = saved?;
    let (presence, good_for) = match saved.in_group {
        Some(true) => (Presence::In, IN_GROUP_FOR_SECS),
        Some(false) => (Presence::Out, ABSENT_FOR_SECS),
        None => (Presence::NotSeen, ABSENT_FOR_SECS),
    };
    (saved.checked_at > ctx.iso_plus_secs(-good_for)).then_some(presence)
}

/// Asks Telegram whether someone is in a group, and saves the answer.
async fn ask_telegram<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    user_id: &str,
) -> Presence {
    let Ok(uid) = user_id.parse::<i64>() else {
        return Presence::NotSeen;
    };
    let payload = serde_json::json!({ "chat_id": chat_id, "user_id": uid });
    let in_group = match ctx.api.raw_call("getChatMember", &payload).await {
        Ok(answer) => {
            let member = serde_json::from_value::<ChatMember>(answer).ok();
            let Some(is_in) = member.and_then(|member| member.is_in_chat()) else {
                return Presence::Unchecked;
            };
            Some(is_in)
        }
        // A 400 is how Telegram says it does not know this person in this chat, except when the
        // complaint is about the chat itself.
        Err(err) if err.status_code == 400 => {
            if err.is_refused_for(&["chat not found", "inaccessible", "admin", "upgraded"]) {
                return Presence::Unchecked;
            }
            None
        }
        Err(_) => return Presence::Unchecked,
    };
    // If this can't be saved, the next screen only has to ask again.
    let _ = ctx
        .repo
        .save_group_presence(chat_id, user_id, in_group, ctx.now_iso)
        .await;
    match in_group {
        Some(true) => Presence::In,
        Some(false) => Presence::Out,
        None => Presence::NotSeen,
    }
}

/// Who is in one group, asking Telegram only about people not heard of lately.
pub(crate) struct GroupRoll {
    chat_id: String,
    saved: GroupPeople,
    /// What Telegram answered just now, including that it could not be asked.
    answers: BTreeMap<String, Presence>,
    /// Telegram would not say about one person, and the others would fare the same.
    is_down: bool,
}

impl GroupRoll {
    /// Returns `None` for a chat that is not a group.
    pub(crate) async fn load<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        ctx: &BotContext<'_, E, A, I>,
        chat_id: &str,
    ) -> Result<Option<Self>, BotError> {
        if !is_group(chat_id) {
            return Ok(None);
        }
        Ok(Some(Self {
            chat_id: chat_id.to_owned(),
            saved: ctx.repo.list_group_presence(chat_id).await?,
            answers: BTreeMap::new(),
            is_down: false,
        }))
    }

    /// Returns whether the bot can't write in the group, as far as it knows.
    fn is_closed(&self) -> bool {
        self.saved.closed_since.is_some()
    }

    /// Forgets that the bot couldn't write in the group, if that was a while ago.
    pub(crate) fn try_closed_group_again<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &mut self,
        ctx: &BotContext<'_, E, A, I>,
    ) {
        let retry_from = ctx.iso_plus_secs(-CLOSED_FOR_SECS);
        self.saved
            .closed_since
            .take_if(|since| *since <= retry_from);
    }

    /// Returns whether Telegram said that this person left the group, however long ago, and
    /// nothing else since.
    pub(crate) fn has_left(&self, user_id: &str) -> bool {
        let saved = self.saved.people.get(user_id);
        saved.is_some_and(|saved| saved.in_group == Some(false))
    }

    /// Saves an answer for this round. Where Telegram gave none, someone who had left still counts
    /// as gone.
    fn note_answer(&mut self, user_id: &str, answer: Presence) {
        let is_gone = answer == Presence::Unchecked && self.has_left(user_id);
        let answer = if is_gone { Presence::Out } else { answer };
        self.answers.insert(user_id.to_owned(), answer);
    }

    /// Returns what is known without asking Telegram.
    pub(crate) fn known<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &self,
        ctx: &BotContext<'_, E, A, I>,
        user_id: &str,
    ) -> Option<Presence> {
        if let Some(&answer) = self.answers.get(user_id) {
            return Some(answer);
        }
        if self.is_closed() {
            return Some(Presence::Out);
        }
        saved_presence(ctx, self.saved.people.get(user_id))
    }

    /// Returns whether someone is in the group, or `None` if that would take one question to
    /// Telegram more than `lookups_left` allows.
    pub(crate) async fn check<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &mut self,
        ctx: &BotContext<'_, E, A, I>,
        user_id: &str,
        lookups_left: &mut usize,
    ) -> Option<Presence> {
        if let Some(known) = self.known(ctx, user_id) {
            return Some(known);
        }
        if self.is_down {
            self.note_answer(user_id, Presence::Unchecked);
            return self.known(ctx, user_id);
        }
        *lookups_left = lookups_left.checked_sub(1)?;
        self.ask(ctx, user_id).await;
        self.known(ctx, user_id)
    }

    /// Checks several people in bounded parallel batches, respecting `lookups_left` and skipping
    /// budget consumption once `is_down` is set. Returns `true` if every person now has an answer.
    pub(crate) async fn check_all<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &mut self,
        ctx: &BotContext<'_, E, A, I>,
        user_ids: &[&str],
        lookups_left: &mut usize,
    ) -> bool {
        let unknown: Vec<&str> = user_ids
            .iter()
            .copied()
            .filter(|uid| self.known(ctx, uid).is_none())
            .collect();
        let Some((&first, others)) = unknown.split_first() else {
            return true;
        };
        if self.check(ctx, first, lookups_left).await.is_none() {
            return false;
        }
        for chunk in others.chunks(CALLS_AT_ONCE) {
            if self.is_down {
                for &uid in chunk {
                    self.note_answer(uid, Presence::Unchecked);
                }
                continue;
            }
            let take = chunk.len().min(*lookups_left);
            if take == 0 {
                return false;
            }
            *lookups_left -= take;
            let batch = &chunk[..take];
            let answers = join_all(
                batch
                    .iter()
                    .map(|uid| ask_telegram(ctx, &self.chat_id, uid)),
            )
            .await;
            self.is_down |= answers.contains(&Presence::Unchecked);
            for (&uid, answer) in batch.iter().zip(answers) {
                self.note_answer(uid, answer);
            }
            if take < chunk.len() {
                if self.is_down {
                    for &uid in &chunk[take..] {
                        self.note_answer(uid, Presence::Unchecked);
                    }
                } else {
                    return false;
                }
            }
        }
        true
    }

    /// Asks Telegram about one person, whatever is known already.
    async fn ask<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &mut self,
        ctx: &BotContext<'_, E, A, I>,
        user_id: &str,
    ) {
        let answer = if self.is_down {
            Presence::Unchecked
        } else {
            ask_telegram(ctx, &self.chat_id, user_id).await
        };
        self.is_down = answer == Presence::Unchecked;
        self.note_answer(user_id, answer);
    }

    /// Asks Telegram about several people, whatever is known already: one first, and if that works
    /// the others, some at a time.
    pub(crate) async fn ask_all<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &mut self,
        ctx: &BotContext<'_, E, A, I>,
        user_ids: &[&str],
    ) {
        let Some((first, others)) = user_ids.split_first() else {
            return;
        };
        self.ask(ctx, first).await;
        for some in others.chunks(CALLS_AT_ONCE) {
            let answers = if self.is_down {
                vec![Presence::Unchecked; some.len()]
            } else {
                join_all(some.iter().map(|uid| ask_telegram(ctx, &self.chat_id, uid))).await
            };
            self.is_down |= answers.contains(&Presence::Unchecked);
            for (uid, answer) in some.iter().zip(answers) {
                self.note_answer(uid, answer);
            }
        }
    }

    /// Asks Telegram about the people not heard of lately, for a screen somebody is waiting for.
    async fn ask_for_screen<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
        &mut self,
        ctx: &BotContext<'_, E, A, I>,
        user_ids: &[&str],
    ) {
        let unknown = user_ids
            .iter()
            .filter(|uid| self.known(ctx, uid).is_none())
            .take(MAX_SCREEN_LOOKUPS);
        let unknown: Vec<&str> = unknown.copied().collect();
        self.ask_all(ctx, &unknown).await;
    }
}

/// Where each of `user_ids` can be reached for a plan.
pub(crate) async fn load_reach<'u, E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan: &Plan,
    user_ids: &[&'u str],
    users: &BTreeMap<String, UserRecord>,
) -> Result<BTreeMap<&'u str, Reach>, BotError> {
    let mut roll = GroupRoll::load(ctx, &plan.chat_id).await?;
    if let Some(roll) = &mut roll {
        roll.ask_for_screen(ctx, user_ids).await;
    }
    let reach = user_ids.iter().map(|&user_id| {
        let user = users.get(user_id);
        let dm = user.is_some_and(|u| u.dm_enabled);
        let known = |roll: &GroupRoll| roll.known(ctx, user_id).unwrap_or(Presence::Unchecked);
        let place = Reach {
            group: roll.as_ref().map(known),
            is_closed: roll.as_ref().is_some_and(GroupRoll::is_closed),
            dm,
            stopped_dms: !dm && user.is_some_and(|u| u.privacy_accepted_at.is_some()),
        };
        (user_id, place)
    });
    Ok(reach.collect())
}
