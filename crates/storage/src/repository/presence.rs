//! Who is in which group, as far as Telegram has told the bot, and moving plans between chats.

use std::collections::{BTreeMap, BTreeSet};

use super::rows::{bool_to_i64, i64_to_bool, normalize_non_empty};
use super::{CenvyRepository, ERASED_NAME};
use crate::error::StorageError;
use crate::executor::{SqlExecutor, SqlStatement, SqlValue};

/// What Telegram last said about one person and one group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupPresence {
    /// `None` if Telegram would not say.
    pub in_group: Option<bool>,
    pub checked_at: String,
}

/// Stands for the bot itself in the table of who is in which group.
pub(super) const BOT: &str = "bot";

/// Who is in a group, as far as the bot knows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupPeople {
    pub people: BTreeMap<String, GroupPresence>,
    /// When the bot last found that it was removed from the group, or may not write there.
    pub closed_since: Option<String>,
}

fn text(value: &str) -> SqlValue {
    SqlValue::Text(value.to_owned())
}

impl<E: SqlExecutor> CenvyRepository<E> {
    /// Saves whether someone is in a group. Ignores people the bot does not know, so that a busy
    /// group does not fill the database with strangers.
    pub async fn save_group_presence(
        &self,
        chat_id: &str,
        user_id: &str,
        in_group: Option<bool>,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "INSERT INTO group_presence (chat_id, user_id, in_group, checked_at)
                 SELECT ?1, ?2, ?3, ?4
                 WHERE EXISTS (SELECT 1 FROM users
                    WHERE telegram_user_id = ?2 AND display_name != ?5)
                 ON CONFLICT(chat_id, user_id) DO UPDATE SET
                    in_group = excluded.in_group, checked_at = excluded.checked_at",
                &[
                    text(chat_id),
                    text(user_id),
                    in_group.map_or(SqlValue::Null, |known| SqlValue::Int(bool_to_i64(known))),
                    text(now_iso),
                    text(ERASED_NAME),
                ],
            )
            .await?;
        Ok(())
    }

    /// Notes that someone just did something in a group, so they are in it. Writes nothing if that
    /// was already known at `known_since` or later.
    pub async fn saw_in_group(
        &self,
        chat_id: &str,
        user_id: &str,
        known_since: &str,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        self.exec
            .execute(
                "INSERT INTO group_presence (chat_id, user_id, in_group, checked_at)
                 SELECT ?1, ?2, 1, ?3
                 WHERE EXISTS (SELECT 1 FROM users
                    WHERE telegram_user_id = ?2 AND display_name != ?5)
                 ON CONFLICT(chat_id, user_id) DO UPDATE SET
                    in_group = 1, checked_at = excluded.checked_at
                 WHERE in_group IS NOT 1 OR checked_at < ?4",
                &[
                    text(chat_id),
                    text(user_id),
                    text(now_iso),
                    text(known_since),
                    text(ERASED_NAME),
                ],
            )
            .await?;
        Ok(())
    }

    /// Returns the groups that the bot was last refused in.
    pub async fn list_closed_groups(&self) -> Result<BTreeSet<String>, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT chat_id FROM group_presence WHERE user_id = ?",
                &[text(BOT)],
            )
            .await?;
        rows.iter()
            .map(|row| Ok(row.get_str(0)?.to_owned()))
            .collect()
    }

    /// Notes whether the bot itself can post in a group.
    pub async fn set_group_closed(
        &self,
        chat_id: &str,
        is_closed: bool,
        now_iso: &str,
    ) -> Result<(), StorageError> {
        if is_closed {
            let params = [text(chat_id), text(BOT), text(now_iso)];
            self.exec
                .execute(
                    "INSERT OR REPLACE INTO group_presence (chat_id, user_id, in_group, checked_at)
                     VALUES (?, ?, 0, ?)",
                    &params,
                )
                .await?;
        } else {
            self.exec
                .execute(
                    "DELETE FROM group_presence WHERE chat_id = ? AND user_id = ?",
                    &[text(chat_id), text(BOT)],
                )
                .await?;
        }
        Ok(())
    }

    /// Returns everything known about who is in a group, by user ID.
    pub async fn list_group_presence(&self, chat_id: &str) -> Result<GroupPeople, StorageError> {
        let rows = self
            .exec
            .query_all(
                "SELECT user_id, in_group, checked_at FROM group_presence WHERE chat_id = ?",
                &[text(chat_id)],
            )
            .await?;
        let mut people = rows
            .iter()
            .map(|row| {
                let in_group = row
                    .get_opt_i64(1)?
                    .map(|value| i64_to_bool(value, "in_group"))
                    .transpose()?;
                Ok((
                    row.get_str(0)?.to_owned(),
                    GroupPresence {
                        in_group,
                        checked_at: row.get_str(2)?.to_owned(),
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>, StorageError>>()?;
        let closed_since = people.remove(BOT).map(|bot| bot.checked_at);
        Ok(GroupPeople {
            people,
            closed_since,
        })
    }

    /// Moves one plan to another chat, which its host chose. Returns `false` if the plan changed
    /// or moved in the meantime.
    pub async fn move_plan(
        &self,
        plan_id: &str,
        old_chat_id: &str,
        new_chat_id: &str,
        new_title: Option<&str>,
        now_iso: &str,
    ) -> Result<bool, StorageError> {
        if old_chat_id == new_chat_id {
            return Ok(false);
        }
        let Some(row) = self
            .exec
            .query_one(
                "SELECT paynow_proxy_enc FROM plans WHERE id = ? AND chat_id = ?",
                &[text(plan_id), text(old_chat_id)],
            )
            .await?
        else {
            return Ok(false);
        };
        let stored = row.get_str(0)?;
        let reencrypted = if stored.is_empty() {
            String::new()
        } else {
            let proxy = self.cipher.decrypt_zeroizing(stored, old_chat_id)?;
            self.cipher.encrypt(&proxy, new_chat_id)?
        };
        let title = new_title.and_then(normalize_non_empty);
        let moved = self
            .exec
            .batch(&[
                SqlStatement::new(
                    "UPDATE plans SET chat_id = ?, chat_title = ?, topic_id = NULL,
                         paynow_proxy_enc = ?, updated_at = ?
                     WHERE id = ? AND chat_id = ? AND paynow_proxy_enc = ?",
                    vec![
                        text(new_chat_id),
                        title.map_or(SqlValue::Null, SqlValue::Text),
                        SqlValue::Text(reencrypted),
                        text(now_iso),
                        text(plan_id),
                        text(old_chat_id),
                        text(stored),
                    ],
                )
                .require_affected(),
                // The billing card stays in the old chat, and the next one is new.
                SqlStatement::new(
                    "UPDATE billing_cycles SET summary_message_id = NULL WHERE plan_id = ?1",
                    vec![text(plan_id)],
                ),
                // Drop queued group reminders for the old chat: moving to another group or DMs
                // must never leak old-group debt lists into a different chat.
                SqlStatement::new(
                    "DELETE FROM outbox_messages
                     WHERE status IN ('pending', 'failed') AND chat_id = ?2
                       AND substr(dedupe_key, 1, length(?1) + 5) = 'rem:' || ?1 || ':'",
                    vec![text(plan_id), text(old_chat_id)],
                ),
                // A bill or claim card that is still waiting goes to the new chat, rendered fresh.
                SqlStatement::new(
                    "UPDATE outbox_messages SET chat_id = ?2, payload_json = ''
                     WHERE status IN ('pending', 'failed') AND chat_id = ?3
                       AND (substr(dedupe_key, 1, length(?1) + 6) = 'bill:' || ?1 || ':'
                         OR (substr(?3, 1, 1) = '-'
                             AND substr(outbox_messages.dedupe_key, 1, 6) = 'claim:'
                             AND EXISTS (
                                 SELECT 1 FROM payment_claims pc
                                 WHERE pc.plan_id = ?1 AND pc.status = 'pending'
                                   AND (outbox_messages.dedupe_key = 'claim:' || pc.id
                                     OR substr(outbox_messages.dedupe_key, 1, length(pc.id) + 7) = 'claim:' || pc.id || ':')
                             )))",
                    vec![text(plan_id), text(new_chat_id), text(old_chat_id)],
                ),
            ])
            .await?;
        Ok(moved.first() == Some(&1))
    }
}
