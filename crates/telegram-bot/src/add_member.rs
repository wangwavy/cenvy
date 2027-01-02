//! Adding people to a plan by hand: /addmember, the contact picker, and typed @usernames.

use std::collections::BTreeSet;

use ledger_core::{Plan, PlanStatus};
use serde::{Deserialize, Serialize};
use storage::{PlanRecord, SqlExecutor, UserRecord};

use crate::callbacks::CallbackAction;
use crate::commands::{MAX_PLAN_BUTTONS, invite_button_row};
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{
    cadence_label, counted, escape_html, format_sgd_u64, format_short_date, format_user_mention,
    member_label,
};
use crate::keyboard::label_with_name;
use crate::members::{Enrolled, enroll_member, format_seat_progress_from_members};
use crate::outgoing::{has_dms, send_dm};
use crate::reach::load_reach;
use crate::replies::{message_id_opt, send_html, send_private_reply};
use crate::router::upsert_sender;
use crate::setup_flow::{SETUP_SESSION_TTL_SECS, callback_button, setup_session_key};
use crate::telegram_api::{
    ForceReply, InlineKeyboardMarkup, KeyboardButton, KeyboardButtonRequestUsers,
    ReplyKeyboardMarkup, ReplyKeyboardRemove, ReplyMarkup, TelegramApi, TelegramMessage,
    TelegramUser, UsersShared,
};

pub(crate) const FLOW_ADD_MEMBER: &str = "add_member";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AddMemberSession {
    pub plan_id: String,
    pub request_id: i32,
    #[serde(default)]
    pub prompt_message_id: Option<i64>,
}

struct ResolvedTarget {
    user_id: String,
    display_name: String,
    username: Option<String>,
    upsert_needed: bool,
}

struct ExtractedTargets {
    targets: Vec<ResolvedTarget>,
    had_explicit_target_input: bool,
    skipped_bot: bool,
    skipped_host: bool,
    unresolved_usernames: Vec<String>,
    plan_filter: String,
}

/// Handles the `/addmember` slash command in both group chats and DMs.
pub async fn handle_addmember_command<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    args: &str,
) -> Result<(), BotError> {
    let Some(caller) = &msg.from else {
        return Ok(());
    };
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = caller.id.to_string();

    let plans = if is_private {
        ctx.repo.list_plans_for_user(&caller_id).await?
    } else {
        ctx.repo.list_plans_by_chat(&chat_id_str, false).await?
    };
    let hosted: Vec<PlanRecord> = plans
        .into_iter()
        .filter(|p| p.plan.host_user_id == caller_id && p.plan.status != PlanStatus::Archived)
        .collect();

    if hosted.is_empty() {
        let text = if is_private {
            "No plans you host yet. Run /newplan first."
        } else {
            "No active plans you host here. Run /newplan first."
        };
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(caller.id),
            text,
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return Ok(());
    }

    let extracted = extract_targets_from_message(ctx, msg, args, &caller_id, !is_private).await?;

    let selected = if !extracted.plan_filter.is_empty() {
        let matched = hosted
            .iter()
            .find(|p| p.plan.name.eq_ignore_ascii_case(&extracted.plan_filter));
        if let Some(plan_rec) = matched {
            plan_rec
        } else {
            send_private_reply(
                ctx,
                chat_id,
                is_private,
                Some(caller.id),
                &format!(
                    "You don't host a plan named <b>{}</b> here. To add a friend, reply to their message with /addmember, or send /addmember with their @username.",
                    escape_html(&extracted.plan_filter)
                ),
                Some(msg.message_id),
                None,
                true,
            )
            .await?;
            return Ok(());
        }
    } else if let [only] = &hosted[..] {
        only
    } else {
        let text = if extracted.had_explicit_target_input {
            "Which plan is that for? Send it again with the plan's name at the end, like <code>/addmember @friend Music</code>."
        } else {
            "Which plan do you want to add someone to?"
        };
        let rows = hosted.iter().take(MAX_PLAN_BUTTONS).filter_map(|rec| {
            let add = CallbackAction::MemberAction {
                plan_id: rec.plan.id.clone(),
                action: "add".to_owned(),
                user_id: "0".to_owned(),
            };
            let label = label_with_name("➕ ", &rec.plan.name, "");
            callback_button(label, &add).map(|btn| vec![btn])
        });
        let keyboard = (!extracted.had_explicit_target_input)
            .then(|| ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(rows.collect())));
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(caller.id),
            text,
            Some(msg.message_id),
            keyboard,
            true,
        )
        .await?;
        return Ok(());
    };

    if extracted.had_explicit_target_input {
        let (reply_text, added) =
            enroll_targets_and_format_summary(ctx, selected, &caller_id, extracted).await?;
        send_private_reply(
            ctx,
            chat_id,
            is_private,
            Some(caller.id),
            &reply_text,
            Some(msg.message_id),
            None,
            true,
        )
        .await?;
        return offer_invite(ctx, chat_id, is_private, caller.id, selected, &added).await;
    }

    if is_private {
        ask_for_members(ctx, chat_id, true, caller, selected, Some(msg.message_id)).await?;
    } else {
        let mut row = Vec::new();
        row.extend(callback_button(
            "👥 Members",
            &CallbackAction::MemberAction {
                plan_id: selected.plan.id.clone(),
                action: "list".to_string(),
                user_id: "0".to_string(),
            },
        ));
        row.extend(callback_button(
            "➕ Add Member",
            &CallbackAction::MemberAction {
                plan_id: selected.plan.id.clone(),
                action: "add".to_string(),
                user_id: "0".to_string(),
            },
        ));
        let kb = (!row.is_empty())
            .then(|| ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(vec![row])));
        send_private_reply(
            ctx,
            chat_id,
            false,
            Some(caller.id),
            "Reply to a friend's message with /addmember, or tap 👥 Members → ➕ Add Member.",
            Some(msg.message_id),
            kb,
            true,
        )
        .await?;
    }

    Ok(())
}

/// Handles Telegram's native `users_shared` contact picker response for an active `add_member` session.
pub async fn handle_users_shared<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    shared: &UsersShared,
) -> Result<bool, BotError> {
    let Some(from) = &msg.from else {
        return Ok(false);
    };

    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();
    let sess_key = setup_session_key(chat_id, from.id);

    let remove_kb = Some(ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
        remove_keyboard: true,
        selective: Some(true),
    }));
    let record = ctx.repo.get_setup_session(&sess_key, ctx.now_iso).await?;
    let session = record
        .filter(|record| record.flow == FLOW_ADD_MEMBER)
        .and_then(|record| serde_json::from_str::<AddMemberSession>(&record.state_json).ok())
        .filter(|session| session.request_id == shared.request_id);
    let Some(session) = session else {
        // The picker stays on screen after its question has expired or been replaced.
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "That took too long, so nobody was added. Open 👥 Members and tap ➕ Add Member again.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    };

    let Some(plan_record) = ctx.repo.get_plan(&session.plan_id).await? else {
        ctx.repo.delete_setup_session(&sess_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Plan not found.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(&sess_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Only the plan host can add members.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    }

    if plan_record.plan.status == PlanStatus::Archived {
        ctx.repo.delete_setup_session(&sess_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Plan is archived.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    }

    upsert_sender(ctx, from).await?;

    let mut seen_ids = BTreeSet::new();
    let mut added_names = Vec::new();
    let mut added = Vec::new();
    let mut skipped_host = false;

    for shared_user in &shared.users {
        if shared_user.user_id <= 0 || crate::telegram_api::is_stand_in(shared_user.user_id) {
            continue;
        }
        let uid_str = shared_user.user_id.to_string();
        if uid_str == plan_record.plan.host_user_id {
            skipped_host = true;
            continue;
        }
        if !seen_ids.insert(uid_str.clone()) {
            continue;
        }
        let display_name = shared_user.display_name();
        ctx.repo
            .upsert_user(
                &uid_str,
                &display_name,
                shared_user.username.as_deref(),
                None,
                None,
                ctx.now_iso,
            )
            .await?;
        add_to_plan(ctx, &plan_record, &uid_str, &caller_id).await?;
        added.push((uid_str, display_name.clone()));
        added_names.push(display_name);
    }

    ctx.repo.delete_setup_session(&sess_key).await?;

    let seat_line = format_seat_progress_line(ctx, &plan_record.plan).await?;
    let escaped_plan = escape_html(&plan_record.plan.name);
    let text = if added_names.is_empty() {
        if skipped_host {
            format!("You host <b>{escaped_plan}</b> already, so nobody was added.\n{seat_line}")
        } else {
            format!("No new members added to <b>{escaped_plan}</b>.\n{seat_line}")
        }
    } else {
        let escaped_list: Vec<String> = added_names
            .iter()
            .map(|n| format!("<b>{}</b>", escape_html(n)))
            .collect();
        let noun = if added_names.len() == 1 {
            "member"
        } else {
            "members"
        };
        format!(
            "✅ Added {} {noun} to <b>{escaped_plan}</b>: {}\n{seat_line}",
            added_names.len(),
            escaped_list.join(", "),
        )
    };

    send_remove_keyboard_message(ctx, &chat_id_str, &text, Some(msg.message_id), remove_kb).await?;
    offer_invite(ctx, chat_id, is_private, from.id, &plan_record, &added).await?;
    Ok(true)
}

pub(crate) async fn handle_add_member_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    session_key: &str,
    mut session: AddMemberSession,
    text: &str,
) -> Result<bool, BotError> {
    let chat_id = msg.chat.id;
    let chat_id_str = chat_id.to_string();
    let is_private = msg.chat.chat_type == "private";
    let caller_id = from.id.to_string();
    let remove_kb = Some(ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
        remove_keyboard: true,
        selective: Some(true),
    }));

    let Some(plan_record) = ctx.repo.get_plan(&session.plan_id).await? else {
        ctx.repo.delete_setup_session(session_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Plan not found.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    };

    if plan_record.plan.host_user_id != caller_id
        || (!is_private && plan_record.plan.chat_id != chat_id_str)
    {
        ctx.repo.delete_setup_session(session_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Only the plan host can add members.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    }

    if plan_record.plan.status == PlanStatus::Archived {
        ctx.repo.delete_setup_session(session_key).await?;
        send_remove_keyboard_message(
            ctx,
            &chat_id_str,
            "Plan is archived.",
            Some(msg.message_id),
            remove_kb,
        )
        .await?;
        return Ok(true);
    }

    let extracted = extract_targets_from_message(ctx, msg, text, &caller_id, false).await?;
    if extracted.targets.is_empty() {
        let hint = if !extracted.unresolved_usernames.is_empty() {
            let missing = extracted
                .unresolved_usernames
                .iter()
                .map(|u| format!("<code>@{}</code>", escape_html(u)))
                .collect::<Vec<_>>()
                .join(", ");
            if is_private {
                format!(
                    "Couldn't find {missing}. Tap <b>👥 Pick Friends</b> below, ask them to join via invite link, or send /cancel."
                )
            } else {
                format!(
                    "Couldn't find {missing}. Ask them to join via invite link, reply with another <code>@username</code>, or send /cancel."
                )
            }
        } else if is_private {
            "Tap <b>👥 Pick Friends</b> below, reply with a known <code>@username</code>, or send /cancel."
                .to_string()
        } else {
            "Reply with your friend's <code>@username</code>, or send /cancel.".to_string()
        };
        let markup = Some(add_member_markup(is_private, session.request_id));
        let sent = send_html(ctx, &chat_id_str, &hint, Some(msg.message_id), markup).await?;
        session.prompt_message_id = message_id_opt(&sent);
        save_add_member_session(ctx, session_key, &session).await?;
        return Ok(true);
    }

    ctx.repo.delete_setup_session(session_key).await?;
    let (summary, added) =
        enroll_targets_and_format_summary(ctx, &plan_record, &caller_id, extracted).await?;
    send_remove_keyboard_message(ctx, &chat_id_str, &summary, Some(msg.message_id), remove_kb)
        .await?;
    offer_invite(ctx, chat_id, is_private, from.id, &plan_record, &added).await?;
    Ok(true)
}

/// Tells the host which of the people just added no bill can reach yet, with the invite to send
/// them. Telegram lets a bot write only to people who have opened it.
async fn offer_invite<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    host_id: i64,
    plan_record: &PlanRecord,
    added: &[(String, String)],
) -> Result<(), BotError> {
    if added.is_empty() {
        return Ok(());
    }
    let plan = &plan_record.plan;
    let user_ids: Vec<&str> = added.iter().map(|(uid, _)| uid.as_str()).collect();
    let users = ctx.repo.get_users_by_ids(&user_ids).await?;
    let reach = load_reach(ctx, plan, &user_ids, &users).await?;
    let unreached: Vec<String> = added
        .iter()
        .filter(|(uid, _)| {
            reach
                .get(uid.as_str())
                .is_some_and(|reach| !reach.gets_bills())
        })
        .map(|(_, name)| format!("<b>{}</b>", escape_html(name)))
        .collect();
    if unreached.is_empty() {
        return Ok(());
    }
    let text = format!(
        "⚠️ I can't send bills to {} yet, because Telegram only lets me write to people who have opened me. Send them this invite.",
        unreached.join(", ")
    );
    let list = CallbackAction::MemberAction {
        plan_id: plan.id.clone(),
        action: "list".to_owned(),
        user_id: "0".to_owned(),
    };
    let mut rows = vec![invite_button_row(
        ctx.bot_username,
        &plan.id,
        &plan.name,
        "📋 Copy Invite",
        "📤 Send Invite",
    )];
    rows.extend(callback_button("👥 Members", &list).map(|btn| vec![btn]));
    let keyboard = ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(rows));
    send_private_reply(
        ctx,
        chat_id,
        is_private,
        Some(host_id),
        &text,
        None,
        Some(keyboard),
        true,
    )
    .await?;
    Ok(())
}

fn add_member_picker_keyboard(request_id: i32) -> ReplyMarkup {
    ReplyMarkup::ReplyKeyboard(ReplyKeyboardMarkup {
        keyboard: vec![vec![KeyboardButton {
            text: "👥 Pick Friends".to_string(),
            request_users: Some(KeyboardButtonRequestUsers {
                request_id,
                user_is_bot: Some(false),
                max_quantity: Some(10),
                request_name: Some(true),
                request_username: Some(true),
            }),
        }]],
        resize_keyboard: Some(true),
        one_time_keyboard: Some(true),
        selective: Some(true),
    })
}

/// Telegram shows its contact picker in private chats only, so a group gets a typed reply instead.
fn add_member_markup(is_private: bool, request_id: i32) -> ReplyMarkup {
    if is_private {
        add_member_picker_keyboard(request_id)
    } else {
        ReplyMarkup::ForceReply(ForceReply {
            force_reply: true,
            selective: true,
        })
    }
}

/// Asks the host whom to add.
pub(crate) async fn ask_for_members<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private: bool,
    caller: &TelegramUser,
    plan_record: &PlanRecord,
    reply_to_message_id: Option<i64>,
) -> Result<(), BotError> {
    let request_id = next_request_id(ctx);
    let text = if is_private {
        format!(
            "Who should join <b>{}</b>? Tap <b>👥 Pick Friends</b> below, or reply with their <code>@username</code>. /cancel to stop.",
            escape_html(&plan_record.plan.name)
        )
    } else {
        let mention = format_user_mention(&caller.id.to_string(), &caller.display_name());
        format!(
            "{mention} — who should join <b>{}</b>? Reply with their <code>@username</code>, or reply to one of their messages with /addmember. /cancel to stop.\n\nNo username? Open this plan in a private chat with me to pick them from your contacts, or share the invite link.",
            escape_html(&plan_record.plan.name)
        )
    };
    let markup = Some(add_member_markup(is_private, request_id));
    let chat = chat_id.to_string();
    let sent = send_html(ctx, &chat, &text, reply_to_message_id, markup).await?;
    save_add_member_session(
        ctx,
        &setup_session_key(chat_id, caller.id),
        &AddMemberSession {
            plan_id: plan_record.plan.id.clone(),
            request_id,
            prompt_message_id: message_id_opt(&sent),
        },
    )
    .await
}

/// Adds someone, and tells them so that a bill never comes out of nowhere.
async fn add_to_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    user_id: &str,
    host_id: &str,
) -> Result<(), BotError> {
    let plan = &plan_record.plan;
    let enrolled = enroll_member(ctx, &plan.id, user_id, host_id).await?;
    if enrolled == Enrolled::Joined && has_dms(ctx, user_id).await {
        let host = ctx.repo.get_user(host_id).await.ok().flatten();
        let text = format!(
            "👋 <b>{}</b> added you to <b>{}</b> ({}, {}). The next bill is on {}.\nNot expecting this? Tap Leave Plan.",
            escape_html(&member_label(host_id, None, host.as_ref())),
            escape_html(&plan.name),
            format_sgd_u64(plan.total_cents),
            cadence_label(plan.cadence),
            format_short_date(plan.next_bill_date),
        );
        let open = CallbackAction::OpenPlan {
            plan_id: plan.id.clone(),
        };
        let leave = CallbackAction::LeavePlan {
            plan_id: plan.id.clone(),
        };
        let row = [
            callback_button("📂 Open Plan", &open),
            callback_button("🚪 Leave Plan", &leave),
        ];
        let keyboard = InlineKeyboardMarkup::new(vec![row.into_iter().flatten().collect()]);
        let _ = send_dm(ctx, user_id, text, Some(keyboard)).await;
    }
    Ok(())
}

/// Finds who has a username now. People can change theirs, and somebody else can take the old one,
/// so Telegram is asked first.
async fn find_by_username<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    username: &str,
) -> Result<Option<UserRecord>, BotError> {
    let Some(user) = ctx.repo.get_user_by_username(username).await? else {
        return Ok(None);
    };
    let uid = &user.telegram_user_id;
    let payload = serde_json::json!({ "chat_id": uid });
    // Telegram only answers for people who have talked to the bot.
    let Ok(chat) = ctx.api.raw_call("getChat", &payload).await else {
        return Ok(Some(user));
    };
    let current = chat["username"].as_str();
    let is_them = chat["id"].as_i64().map(|id| id.to_string()).as_ref() == Some(uid);
    if !is_them || current.is_some_and(|now| now.eq_ignore_ascii_case(username)) {
        return Ok(Some(user));
    }
    ctx.repo
        .upsert_user(uid, &user.display_name, current, None, None, ctx.now_iso)
        .await?;
    Ok(None)
}

async fn extract_targets_from_message<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    args: &str,
    caller_id: &str,
    allow_reply_target: bool,
) -> Result<ExtractedTargets, BotError> {
    let mut targets: Vec<ResolvedTarget> = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut had_explicit_target_input = false;
    let mut skipped_bot = false;
    let mut skipped_host = false;
    let mut unresolved_usernames = Vec::new();

    if allow_reply_target && let Some(replied_user) = msg.replied_user() {
        had_explicit_target_input = true;
        if replied_user.is_bot {
            skipped_bot = true;
        } else if replied_user.id.to_string() == caller_id {
            skipped_host = true;
        } else {
            let uid = replied_user.id.to_string();
            if seen_ids.insert(uid.clone()) {
                targets.push(ResolvedTarget {
                    user_id: uid,
                    display_name: replied_user.display_name(),
                    username: replied_user.username.clone(),
                    upsert_needed: true,
                });
            }
        }
    }

    // Extract `text_mention` entities (users without usernames or direct tap mentions).
    let mut text_mention_names: BTreeSet<String> = BTreeSet::new();
    for entity in &msg.entities {
        if entity.entity_type == "text_mention"
            && let Some(u) = &entity.user
        {
            had_explicit_target_input = true;
            for part in u.display_name().split_whitespace() {
                text_mention_names.insert(part.to_ascii_lowercase());
            }
            for part in u.first_name.split_whitespace() {
                text_mention_names.insert(part.to_ascii_lowercase());
            }
            if u.is_bot || crate::telegram_api::is_stand_in(u.id) {
                skipped_bot = true;
            } else if u.id.to_string() == caller_id {
                skipped_host = true;
            } else {
                let uid = u.id.to_string();
                if seen_ids.insert(uid.clone()) {
                    targets.push(ResolvedTarget {
                        user_id: uid,
                        display_name: u.display_name(),
                        username: u.username.clone(),
                        upsert_needed: true,
                    });
                }
            }
        }
    }

    // Extract `@username` tokens (bounded to prevent 4096-char overflow / Workers subrequest
    // budget exhaustion) and collect remaining tokens as optional plan filter.
    const MAX_HANDLES_PER_MSG: usize = 10;
    let mut filter_tokens = Vec::new();
    let mut handles_checked = 0usize;
    for token in args.split_whitespace() {
        if let Some(raw_handle) = token.strip_prefix('@') {
            let cleaned = raw_handle.trim_end_matches([',', '.', ';', ':']);
            if !cleaned.is_empty() {
                had_explicit_target_input = true;
                if handles_checked >= MAX_HANDLES_PER_MSG {
                    continue;
                }
                handles_checked += 1;
                if let Some(user_rec) = find_by_username(ctx, cleaned).await? {
                    if user_rec.telegram_user_id == caller_id {
                        skipped_host = true;
                    } else if seen_ids.insert(user_rec.telegram_user_id.clone()) {
                        targets.push(ResolvedTarget {
                            user_id: user_rec.telegram_user_id,
                            // The host typed the handle, and need not learn the name behind it.
                            display_name: format!("@{cleaned}"),
                            username: user_rec.username,
                            upsert_needed: false,
                        });
                    }
                } else {
                    unresolved_usernames.push(cleaned.to_owned());
                }
                continue;
            }
        }
        if !text_mention_names.contains(&token.to_ascii_lowercase()) {
            filter_tokens.push(token);
        }
    }

    Ok(ExtractedTargets {
        targets,
        had_explicit_target_input,
        skipped_bot,
        skipped_host,
        unresolved_usernames,
        plan_filter: filter_tokens.join(" "),
    })
}

async fn enroll_targets_and_format_summary<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    actor_user_id: &str,
    extracted: ExtractedTargets,
) -> Result<(String, Vec<(String, String)>), BotError> {
    let mut added = Vec::new();
    for target in extracted.targets {
        if target.user_id == plan_record.plan.host_user_id {
            continue;
        }
        if target.upsert_needed {
            ctx.repo
                .upsert_user(
                    &target.user_id,
                    &target.display_name,
                    target.username.as_deref(),
                    None,
                    None,
                    ctx.now_iso,
                )
                .await?;
        }
        add_to_plan(ctx, plan_record, &target.user_id, actor_user_id).await?;
        added.push((target.user_id, target.display_name));
    }

    let escaped_plan = escape_html(&plan_record.plan.name);
    let mut parts = Vec::new();
    if !added.is_empty() {
        let escaped: Vec<String> = added
            .iter()
            .map(|(_, name)| format!("<b>{}</b>", escape_html(name)))
            .collect();
        parts.push(format!(
            "✅ Added {} to <b>{escaped_plan}</b>: {}",
            counted(added.len(), "member"),
            escaped.join(", ")
        ));
        parts.push(format_seat_progress_line(ctx, &plan_record.plan).await?);
    } else if extracted.skipped_bot {
        parts.push("You can't add a bot to a plan.".to_string());
    } else if extracted.skipped_host {
        parts.push("You already host this plan.".to_string());
    }

    if !extracted.unresolved_usernames.is_empty() {
        let missing = extracted
            .unresolved_usernames
            .iter()
            .map(|u| format!("<code>@{}</code>", escape_html(u)))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!(
            "Couldn't find {missing} — ask them to tap the invite link or use 👥 Members → ➕ Add Member."
        ));
    }

    if parts.is_empty() {
        parts.push("No new members added.".to_string());
    }

    Ok((parts.join("\n"), added))
}

async fn format_seat_progress_line<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan: &Plan,
) -> Result<String, BotError> {
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    Ok(format_seat_progress_from_members(plan, &members))
}

fn next_request_id<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
) -> i32 {
    let raw_id = ctx.ids.next_id("req");
    let mut h: u32 = (ctx.now_unix_secs as u32).wrapping_mul(2_654_435_761);
    for b in raw_id.bytes() {
        h = h.wrapping_mul(31).wrapping_add(u32::from(b));
    }
    let positive = (h & 0x7FFF_FFFF) as i32;
    if positive == 0 { 1 } else { positive }
}

async fn send_remove_keyboard_message<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: &str,
    text: &str,
    reply_to_message_id: Option<i64>,
    reply_markup: Option<ReplyMarkup>,
) -> Result<(), BotError> {
    send_html(ctx, chat_id, text, reply_to_message_id, reply_markup).await?;
    Ok(())
}

async fn save_add_member_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &AddMemberSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_ADD_MEMBER, &state_json, &expires_at)
        .await?;
    Ok(())
}
