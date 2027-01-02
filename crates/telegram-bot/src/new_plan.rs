//! `/newplan`: two questions and one screen to check, with the usual answers already filled in.
//!
//! Every answer can be changed from that screen, and only the newest copy of it works.

use ledger_core::{
    Cadence, CivilDate, MemberStatus, RoundingMode, advance_cycle_date, preview_member_share_cents,
};
use paynow_qr::PayNowProxy;
use serde::{Deserialize, Serialize};
use storage::{CreatePlanInput, PlanRecord, SetupSessionRecord, SqlExecutor};

use crate::callbacks::CallbackAction;
use crate::commands::invite_button_row;
use crate::context::{BotContext, BotError, IdGenerator, log_plan_activity};
use crate::formatting::{
    cadence_label, escape_html, format_sgd_u64, format_short_date, format_short_month_year,
    format_user_mention, member_labels, next_bill_line, parse_bill_day, parse_sgd_to_cents,
    without_price_words,
};
use crate::members::{member_name, my_plans_keyboard};
use crate::outgoing::{has_dms, send_to_plan_chat};
use crate::prompts::{clean_name, looks_like_paynow, paynow_promise};
use crate::replies::{
    answer_callback, edit_or_send_private, message_id_opt, screen_id, send_force_reply_prompt,
    send_private_reply,
};
use crate::router::upsert_sender;
use crate::schedule::{first_bill_date, initial_next_bill_date};
use crate::setup_flow::{
    MAX_SPLIT_SEATS, MIN_SPLIT_SEATS, SETUP_SESSION_TTL_SECS, callback_button, parse_cadence_value,
    plan_name_problem, reply_to_sender, setup_session_key,
};
use crate::telegram_api::{
    EditMessageTextRequest, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions,
    ReplyMarkup, TelegramApi, TelegramCallbackQuery, TelegramMessage, TelegramUser,
};

pub(crate) const FLOW_NEWPLAN: &str = "newplan";
const DEFAULT_REMINDER_DAYS: [u16; 3] = [3, 7, 14];
const CADENCES: [(&str, Cadence); 4] = [
    ("monthly", Cadence::Monthly),
    ("quarterly", Cadence::Quarterly),
    ("semiannual", Cadence::Semiannual),
    ("yearly", Cadence::Yearly),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Step {
    /// The name, and the price if they typed it along.
    Name,
    Total,
    AnchorDay,
    Review,
    Proxy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NewPlanSession {
    step: Step,
    #[serde(default)]
    chat_title: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    total_cents: u64,
    /// 0 until it is answered.
    #[serde(default)]
    anchor_day: u8,
    /// A month the plan is billed in, 1 to 12, for plans that are not billed every month.
    #[serde(default)]
    bill_month: Option<u8>,
    cadence: String,
    host_participates: bool,
    #[serde(default)]
    split_seats: Option<u32>,
    #[serde(default)]
    prompt_message_id: Option<i64>,
    /// The newest copy of the last screen. Buttons on older ones do nothing.
    #[serde(default)]
    review_id: Option<i64>,
}

impl NewPlanSession {
    fn new(chat_title: Option<String>) -> Self {
        Self {
            step: Step::Name,
            chat_title,
            name: String::new(),
            total_cents: 0,
            anchor_day: 0,
            bill_month: None,
            cadence: "monthly".to_owned(),
            host_participates: true,
            split_seats: None,
            prompt_message_id: None,
            review_id: None,
        }
    }

    /// The first thing that has not been answered yet.
    fn next_step(&self) -> Step {
        match self {
            _ if self.name.is_empty() => Step::Name,
            _ if self.total_cents == 0 => Step::Total,
            _ if self.anchor_day == 0 => Step::AnchorDay,
            _ => Step::Review,
        }
    }

    fn first_bill(&self, today: CivilDate) -> Result<CivilDate, BotError> {
        first_bill_date(today, self.anchor_day, self.cadence(), self.bill_month)
    }

    fn cadence(&self) -> Cadence {
        parse_cadence_value(&self.cadence).unwrap_or(Cadence::Monthly)
    }
}

/// The chat and person a setup belongs to.
struct Place<'a> {
    chat_id: i64,
    is_private: bool,
    title: Option<&'a str>,
    user: &'a TelegramUser,
}

impl<'a> Place<'a> {
    fn of_message(msg: &'a TelegramMessage, user: &'a TelegramUser) -> Self {
        Self {
            chat_id: msg.chat.id,
            is_private: msg.chat.chat_type == "private",
            title: msg.chat.title.as_deref(),
            user,
        }
    }

    fn session_key(&self) -> String {
        setup_session_key(self.chat_id, self.user.id)
    }

    fn mention(&self) -> String {
        format_user_mention(&self.user.id.to_string(), &self.user.display_name())
    }
}

/// Starts the guided setup that `/newplan` and the New Plan button lead to.
pub async fn start_new_plan_flow<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
) -> Result<(), BotError> {
    let Some(from) = &msg.from else {
        return Ok(());
    };
    start_new_plan_for_user(
        ctx,
        msg.chat.id,
        msg.chat.chat_type == "private",
        msg.chat.title.as_deref(),
        from,
        Some(msg.message_id),
    )
    .await
}

pub(crate) async fn start_new_plan_for_user<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    chat_id: i64,
    is_private_chat: bool,
    chat_title: Option<&str>,
    from: &TelegramUser,
    reply_to_message_id: Option<i64>,
) -> Result<(), BotError> {
    upsert_sender(ctx, from).await?;
    let place = Place {
        chat_id,
        is_private: is_private_chat,
        title: chat_title,
        user: from,
    };
    // A question in a group only reaches one person if it mentions them or replies to them.
    let who = if !is_private_chat && reply_to_message_id.is_none() {
        format!("{} — ", place.mention())
    } else {
        String::new()
    };
    ask_for_name(ctx, &place, &who, reply_to_message_id).await
}

async fn ask_for_name<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    place: &Place<'_>,
    who: &str,
    reply_to_message_id: Option<i64>,
) -> Result<(), BotError> {
    let question = format!(
        "<b>1/3</b> {who}What are you splitting, and how much is the whole bill? (e.g. <code>Family Plan 15.00</code>)\n<i>Reply here · /cancel to stop</i>"
    );
    let sent = send_force_reply_prompt(ctx, place.chat_id, &question, reply_to_message_id).await?;
    let title = place
        .title
        .map(str::trim)
        .filter(|title| !title.is_empty() && !place.is_private)
        .map(str::to_owned);
    let mut state = NewPlanSession::new(title);
    state.prompt_message_id = message_id_opt(&sent);
    save_session(ctx, &place.session_key(), &state).await
}

/// Splits "Spotify 17.98" into its name and price.
///
/// The price is `None` unless it is clearly one. "Microsoft 365" is a name, so a bare number at the
/// end stays in it, and the price is asked for.
fn split_name_and_price(text: &str) -> (String, Option<u64>) {
    let text = clean_name(text);
    let priced = without_price_words(&text);
    if let Some((name, last)) = priced.rsplit_once(' ')
        && let Some(cents) = parse_sgd_to_cents(last)
        && !looks_like_paynow(last)
    {
        // "S$ 17.98" and "Spotify - 17.98" are typed too.
        let name = name.trim_end_matches(['-', '–', '—', ':', ',', ' ']);
        let bare = name.strip_suffix("S$").or_else(|| name.strip_suffix('$'));
        let is_price =
            bare.is_some() || priced.len() < text.len() || last.contains(['$', '.', ',']);
        let name = bare.unwrap_or(name);
        let name = name.trim_end_matches(['-', '–', '—', ':', ',', ' ']);
        if is_price && !name.is_empty() {
            return (name.to_owned(), Some(cents));
        }
    }
    (text, None)
}

/// Takes the price off a name like "Netflix 22" once the answer shows that it was the price.
fn without_price(name: &str, cents: u64) -> &str {
    match name.rsplit_once(' ') {
        Some((rest, last)) if parse_sgd_to_cents(last) == Some(cents) => rest,
        _ => name,
    }
}

/// Handles a typed answer during `/newplan`.
pub(crate) async fn handle_newplan_text_step<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    from: &TelegramUser,
    record: &SetupSessionRecord,
    text: &str,
) -> Result<bool, BotError> {
    let place = Place::of_message(msg, from);
    // A setup that an older version began can't be finished by this one.
    let Ok(mut state) = serde_json::from_str::<NewPlanSession>(&record.state_json) else {
        ctx.repo.delete_setup_session(&record.key).await?;
        let text = "That took too long, so nothing was saved. Please start again.";
        reply_to_sender(ctx, msg, from.id, text).await?;
        return Ok(true);
    };
    let problem = match state.step {
        Step::Name => {
            let (name, price) = split_name_and_price(text);
            let problem = plan_name_problem(&name);
            if problem.is_none() {
                state.name = name;
                state.total_cents = price.unwrap_or(state.total_cents);
            }
            problem
        }
        Step::Total => match parse_sgd_to_cents(text) {
            Some(cents) => {
                state.name = without_price(&state.name, cents).to_owned();
                state.total_cents = cents;
                None
            }
            None => Some(
                "I need the price in SGD. Reply with a number like <code>15.00</code> or <code>20</code>."
                    .to_owned(),
            ),
        },
        Step::AnchorDay => match parse_bill_day(text) {
            Some((day, month)) => {
                state.anchor_day = day;
                state.bill_month = month.or(state.bill_month);
                None
            }
            None => Some("Reply with a day from <code>1</code> to <code>31</code>.".to_owned()),
        },
        Step::Review => {
            let text = "Tap a button above, or send /cancel.";
            reply_to_sender(ctx, msg, from.id, text).await?;
            return Ok(true);
        }
        Step::Proxy => {
            take_paynow_answer(ctx, msg, &place, state, text).await?;
            return Ok(true);
        }
    };
    let reply_to = Some(msg.message_id);
    if let Some(problem) = problem {
        let sent = send_force_reply_prompt(ctx, place.chat_id, &problem, reply_to).await?;
        state.prompt_message_id = message_id_opt(&sent);
        save_session(ctx, &record.key, &state).await?;
        return Ok(true);
    }
    state.step = state.next_step();
    if state.step != Step::Review {
        ask(ctx, &place, state, "", reply_to).await?;
        return Ok(true);
    }
    let (text, keyboard) = render_review(ctx, &state, from.id).await?;
    let sent = send_private_reply(
        ctx,
        place.chat_id,
        place.is_private,
        Some(from.id),
        &text,
        reply_to,
        Some(ReplyMarkup::InlineKeyboard(keyboard)),
        false,
    )
    .await?;
    state.prompt_message_id = None;
    state.review_id = screen_id(&sent);
    save_session(ctx, &record.key, &state).await?;
    Ok(true)
}

/// Asks the question of the step the setup is at.
async fn ask<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    place: &Place<'_>,
    mut state: NewPlanSession,
    who: &str,
    reply_to_message_id: Option<i64>,
) -> Result<(), BotError> {
    let name = escape_html(&state.name);
    let question = match state.step {
        Step::Name => "What is the plan called?".to_owned(),
        Step::Total => {
            format!("How much is the whole <b>{name}</b> bill, in SGD? (e.g. <code>15.00</code>)")
        }
        _ => format!(
            "Which day of the month is <b>{name}</b> billed? Reply with <code>1</code> to <code>31</code>."
        ),
    };
    // The last question of the first time through. Later ones change one thing.
    let count = if state.next_step() == Step::AnchorDay {
        "<b>2/3</b> "
    } else {
        ""
    };
    let question = format!("{count}{who}{question}");
    let sent = send_force_reply_prompt(ctx, place.chat_id, &question, reply_to_message_id).await?;
    state.prompt_message_id = message_id_opt(&sent);
    save_session(ctx, &place.session_key(), &state).await
}

/// The one screen with every other choice, already set to what most plans use.
async fn render_review<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    state: &NewPlanSession,
    user_id: i64,
) -> Result<(String, InlineKeyboardMarkup), BotError> {
    let first_bill = state.first_bill(ctx.today_sgt())?;
    let cadence = state.cadence();
    let who = match (state.split_seats, state.host_participates) {
        (None, true) => "Split between you and everyone who joins.".to_owned(),
        (None, false) => "Split between everyone who joins. You only collect.".to_owned(),
        (Some(n), true) => format!("Split {n} ways, and one share is yours."),
        (Some(n), false) => format!("Split {n} ways. You only collect."),
    };
    let saved_mask = ctx
        .repo
        .latest_paynow_mask_of_host(&user_id.to_string())
        .await?;
    let pay_to = saved_mask.as_deref().map_or_else(String::new, |mask| {
        format!("\nFriends pay to <code>{}</code>.", escape_html(mask))
    });
    let text = format!(
        "<b>3/3</b> Is this right?\n\n\
         <b>{}</b> · <b>{}</b>, {}\n\
         First bill: {}\n\
         {who}{pay_to}\n\n\
         <i>Tap anything below to change it.</i>",
        escape_html(&state.name),
        format_sgd_u64(state.total_cents),
        cadence_label(cadence).to_lowercase(),
        format_short_date(first_bill),
    );

    let at = CADENCES
        .iter()
        .position(|(_, c)| *c == cadence)
        .unwrap_or(0);
    let (next_cadence, _) = CADENCES[(at + 1) % CADENCES.len()];
    let (my_share, flip_share) = if state.host_participates {
        ("Yes", "no")
    } else {
        ("No", "yes")
    };
    let seats = state
        .split_seats
        .map_or_else(|| "Whoever Joins".to_owned(), |n| format!("{n} People"));
    let mut rows = vec![
        vec![
            setup_button("✏️ Name", "ask", "name"),
            setup_button(
                format!("💰 {}", format_sgd_u64(state.total_cents)),
                "ask",
                "price",
            ),
        ],
        vec![
            setup_button(format!("📅 Day {}", state.anchor_day), "ask", "day"),
            setup_button(
                format!("🔁 {}", cadence_label(cadence)),
                "cad",
                next_cadence,
            ),
        ],
    ];
    if cadence != Cadence::Monthly {
        let label = format!("🗓 First Bill: {}", format_short_month_year(first_bill));
        rows.push(vec![setup_button(label, "month", "ask")]);
    }
    rows.push(vec![setup_button(
        format!("👥 Split: {seats}"),
        "seats",
        "ask",
    )]);
    rows.push(vec![setup_button(
        format!("👤 I Pay a Share: {my_share}"),
        "seat",
        flip_share,
    )]);
    if saved_mask.is_some() {
        rows.push(vec![setup_button("💳 Other PayNow", "go", "ask")]);
        rows.push(vec![setup_button("✅ Create Plan", "go", "saved")]);
    } else {
        rows.push(vec![setup_button("✅ Looks Good", "go", "ask")]);
    }
    rows.push(vec![setup_button("✖ Stop", "go", "stop")]);
    Ok((text, keyboard_of(rows)))
}

fn setup_button(label: impl Into<String>, key: &str, value: &str) -> Option<InlineKeyboardButton> {
    let action = CallbackAction::Setup {
        key: key.to_owned(),
        value: value.to_owned(),
    };
    callback_button(label, &action)
}

fn keyboard_of(rows: Vec<Vec<Option<InlineKeyboardButton>>>) -> InlineKeyboardMarkup {
    let rows = rows
        .into_iter()
        .map(|row| row.into_iter().flatten().collect());
    InlineKeyboardMarkup::new(rows.collect())
}

fn seats_keyboard() -> InlineKeyboardMarkup {
    let people = |range: std::ops::RangeInclusive<u32>| {
        range
            .map(|n| n.to_string())
            .map(|n| setup_button(n.clone(), "seats", &n))
            .collect()
    };
    keyboard_of(vec![
        vec![setup_button("Whoever Joins", "seats", "auto")],
        people(2..=5),
        people(6..=9),
        vec![setup_button("⬅️ Back", "seats", "back")],
    ])
}

/// The months the first bill can be in: one whole period from now.
fn month_keyboard(
    today: CivilDate,
    state: &NewPlanSession,
) -> Result<InlineKeyboardMarkup, BotError> {
    let mut date = initial_next_bill_date(today, state.anchor_day)?;
    let mut buttons = Vec::new();
    for _ in 0..state.cadence().months() {
        let month = date.month().to_string();
        buttons.push(setup_button(format_short_month_year(date), "month", &month));
        date = advance_cycle_date(state.anchor_day, date, Cadence::Monthly)?;
    }
    let mut rows: Vec<_> = buttons.chunks(3).map(<[_]>::to_vec).collect();
    rows.push(vec![setup_button("⬅️ Back", "month", "back")]);
    Ok(keyboard_of(rows))
}

/// Handles the buttons shown during `/newplan` (`CallbackAction::Setup`).
pub(crate) async fn handle_setup_callback<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    key: &str,
    value: &str,
    answered: &mut bool,
) -> Result<(), BotError> {
    let Some(msg) = &query.message else {
        let text = "Message no longer available.";
        return answer_callback(ctx, &query.id, text, true, answered).await;
    };
    let place = Place::of_message(msg, &query.from);
    let session_key = place.session_key();
    let record = ctx
        .repo
        .get_setup_session(&session_key, ctx.now_iso)
        .await?
        .filter(|record| record.flow == FLOW_NEWPLAN);
    let state = record.and_then(|r| serde_json::from_str::<NewPlanSession>(&r.state_json).ok());
    let Some(mut state) = state else {
        let text = "That setup is over. Send /newplan to start one.";
        return answer_callback(ctx, &query.id, text, true, answered).await;
    };
    // An older screen can be about another plan than the one being set up now.
    let is_newest = state.review_id.is_none() || state.review_id == screen_id(msg);
    if state.step != Step::Review || !is_newest {
        let text = "That's an older message. Use the newest one.";
        return answer_callback(ctx, &query.id, text, true, answered).await;
    }

    match (key, value) {
        ("cad", value) if parse_cadence_value(value).is_some() => {
            value.clone_into(&mut state.cadence)
        }
        ("seat", "yes" | "no") => state.host_participates = value == "yes",
        ("seats" | "month", "back" | "ask") => {}
        ("month", number) => match number.parse::<u8>() {
            Ok(month @ 1..=12) => state.bill_month = Some(month),
            _ => return answer_callback(ctx, &query.id, "Invalid option.", true, answered).await,
        },
        ("seats", "auto") => state.split_seats = None,
        ("seats", number) => match number.parse::<u32>() {
            Ok(n) if (MIN_SPLIT_SEATS..=MAX_SPLIT_SEATS).contains(&n) => {
                state.split_seats = Some(n);
            }
            _ => return answer_callback(ctx, &query.id, "Invalid option.", true, answered).await,
        },
        ("go", "saved") => {
            let host = query.from.id.to_string();
            let Some((proxy, _)) = ctx.repo.latest_paynow_of_host(&host).await? else {
                return ask_for_paynow(ctx, query, &place, state, answered).await;
            };
            // Whoever deletes the setup may use it, so a double tap makes one plan.
            if !ctx.repo.delete_setup_session(&session_key).await? {
                return answer_callback(ctx, &query.id, "", false, answered).await;
            }
            answer_callback(ctx, &query.id, "Plan created!", false, answered).await?;
            return create_plan(ctx, &place, state, proxy, "").await;
        }
        ("go", "ask") => return ask_for_paynow(ctx, query, &place, state, answered).await,
        ("go", "stop") => {
            ctx.repo.delete_setup_session(&session_key).await?;
            edit_or_send_private(
                ctx,
                place.chat_id,
                place.is_private,
                query.from.id,
                Some(&query.id),
                msg.message_id,
                "Stopped. No plan was made.".to_owned(),
                Some(my_plans_keyboard()),
            )
            .await?;
            return answer_callback(ctx, &query.id, "", false, answered).await;
        }
        ("ask", field @ ("name" | "price" | "day")) => {
            answer_callback(ctx, &query.id, "", false, answered).await?;
            state.step = match field {
                "name" => Step::Name,
                "price" => Step::Total,
                _ => Step::AnchorDay,
            };
            let who = if place.is_private {
                String::new()
            } else {
                format!("{} — ", place.mention())
            };
            return ask(ctx, &place, state, &who, None).await;
        }
        _ => return answer_callback(ctx, &query.id, "Invalid option.", true, answered).await,
    }

    let (text, keyboard) = if (key, value) == ("seats", "ask") {
        let text = if state.host_participates {
            "How many people share the bill, including you?"
        } else {
            "How many people share the bill?"
        };
        (text.to_owned(), seats_keyboard())
    } else if (key, value) == ("month", "ask") {
        let text = "Which month is the first bill in?".to_owned();
        (text, month_keyboard(ctx.today_sgt(), &state)?)
    } else {
        render_review(ctx, &state, query.from.id).await?
    };
    state.review_id = edit_or_send_private(
        ctx,
        place.chat_id,
        place.is_private,
        query.from.id,
        Some(&query.id),
        msg.message_id,
        text,
        Some(keyboard),
    )
    .await?;
    save_session(ctx, &session_key, &state).await?;
    answer_callback(ctx, &query.id, "", false, answered).await
}

async fn ask_for_paynow<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    query: &TelegramCallbackQuery,
    place: &Place<'_>,
    mut state: NewPlanSession,
    answered: &mut bool,
) -> Result<(), BotError> {
    answer_callback(ctx, &query.id, "", false, answered).await?;
    let question = format!(
        "Last one, {}: where should friends pay you? Reply with your PayNow mobile (<code>91234567</code>) or UEN.\n{}",
        place.mention(),
        paynow_promise(place.is_private)
    );
    let sent = send_force_reply_prompt(ctx, place.chat_id, &question, None).await?;
    state.step = Step::Proxy;
    state.prompt_message_id = message_id_opt(&sent);
    save_session(ctx, &place.session_key(), &state).await
}

/// Takes the PayNow details, which finishes the plan.
async fn take_paynow_answer<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    msg: &TelegramMessage,
    place: &Place<'_>,
    mut state: NewPlanSession,
    text: &str,
) -> Result<(), BotError> {
    // The question promised this, whatever the answer turns out to be.
    let deleted = ctx
        .api
        .delete_message(&place.chat_id.to_string(), msg.message_id)
        .await;
    let note = if deleted.is_err() && !place.is_private {
        "\n⚠️ Couldn't auto-delete — please delete your message."
    } else {
        ""
    };
    let session_key = place.session_key();
    let Ok(proxy) = PayNowProxy::parse(text) else {
        let question = format!(
            "{}, enter a valid SG mobile (8 digits starting with 8 or 9) or UEN.{note}",
            place.mention()
        );
        let sent = send_force_reply_prompt(ctx, place.chat_id, &question, None).await?;
        state.prompt_message_id = message_id_opt(&sent);
        return save_session(ctx, &session_key, &state).await;
    };
    // Whoever deletes the question may use its answer, so two replies make one plan.
    if !ctx.repo.delete_setup_session(&session_key).await? {
        return Ok(());
    }
    create_plan(ctx, place, state, proxy, note).await
}

async fn create_plan<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    place: &Place<'_>,
    state: NewPlanSession,
    proxy: PayNowProxy,
    note: &str,
) -> Result<(), BotError> {
    let host = place.user.id.to_string();
    let chat_id = place.chat_id.to_string();
    let next_bill_date = state.first_bill(ctx.today_sgt())?;
    let cadence = state.cadence();
    let mut created = ctx
        .repo
        .create_plan(&CreatePlanInput {
            id: ctx.ids.next_id("pln"),
            chat_id: chat_id.clone(),
            chat_title: state.chat_title,
            name: state.name,
            host_user_id: host.clone(),
            proxy,
            total_cents: state.total_cents,
            cadence,
            anchor_day: state.anchor_day,
            rounding_mode: RoundingMode::HostSafeCeil,
            host_participates: state.host_participates,
            split_seats: state.split_seats,
            reminder_days: DEFAULT_REMINDER_DAYS.to_vec(),
            next_bill_date,
            now_iso: ctx.now_iso.to_owned(),
        })
        .await?;
    created.topic_id = ctx.topic.map(|topic| topic.id);
    if created.topic_id.is_some() {
        ctx.repo
            .set_plan_topic(&created.plan.id, created.topic_id)
            .await?;
    }
    let plan = &created.plan;
    if plan.host_participates {
        ctx.repo
            .upsert_plan_member(&plan.id, &host, MemberStatus::Active, ctx.now_iso)
            .await?;
    }
    log_plan_activity(
        ctx,
        &plan.id,
        "plan_created",
        Some(&host),
        None,
        i64::try_from(plan.total_cents).ok(),
        None,
    )
    .await;

    post_plan_card(ctx, &created, "✅", note).await?;
    Ok(())
}

/// Posts the card that lets people join a plan, in the plan's own chat.
pub(crate) async fn post_plan_card<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
    mark: &str,
    note: &str,
) -> Result<TelegramMessage, BotError> {
    let is_group = record.plan.chat_id.starts_with('-');
    let text = format!("{mark} {}{note}", plan_card_text(ctx, record).await?);
    let keyboard = plan_card_keyboard(record, is_group, ctx.bot_username);
    Ok(send_to_plan_chat(ctx, record, text, Some(keyboard)).await?)
}

const HOW_TO_JOIN_IN_GROUP: &str = "below, or share with friends outside this group.";
/// Names on a plan's card. A longer list ends with a count.
const MAX_NAMES_ON_CARD: usize = 20;

async fn plan_card_text<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
) -> Result<String, BotError> {
    let plan = &record.plan;
    let host = &plan.host_user_id;
    let how_to_join = if plan.chat_id.starts_with('-') {
        let mut text = format!("Tap <b>Join Plan</b> {HOW_TO_JOIN_IN_GROUP}");
        if !has_dms(ctx, host).await {
            let host = format_user_mention(host, &member_name(ctx, &plan.id, host).await);
            text.push_str(&format!(
                "\n\n{host}, tap <b>Get DMs</b> too, so I can tell you who paid and who I can't reach."
            ));
        }
        text
    } else {
        "Invite friends below. Everyone is billed on that day.".to_owned()
    };
    let members = ctx.repo.list_plan_members(&plan.id).await?;
    let joined: Vec<&str> = members
        .iter()
        .filter(|m| m.status != MemberStatus::Removed && m.user_id != plan.host_user_id)
        .map(|m| m.user_id.as_str())
        .collect();
    let joined_line = if joined.is_empty() {
        String::new()
    } else {
        let users = ctx.repo.get_users_by_ids(&joined).await?;
        let nicknames = ctx.repo.list_plan_member_nicknames(&plan.id).await?;
        let mut names = member_labels(&joined, &nicknames, &users);
        let listed: Vec<String> = joined
            .iter()
            .take(MAX_NAMES_ON_CARD)
            .filter_map(|uid| names.remove(*uid))
            .map(|name| escape_html(&name))
            .collect();
        let more = match joined.len().saturating_sub(MAX_NAMES_ON_CARD) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        format!("\nJoined: {}{more}", listed.join(", "))
    };
    let share = preview_member_share_cents(plan, &members, "")
        .map(|cents| format!(" · {} each", format_sgd_u64(cents)))
        .unwrap_or_default();
    Ok(format!(
        "<b>{}</b> — <b>{}</b> ({}){share}\n\
         {} • PayNow: <code>{}</code>{joined_line}\n\n\
         {how_to_join}",
        escape_html(&plan.name),
        format_sgd_u64(plan.total_cents),
        cadence_label(plan.cadence),
        next_bill_line(plan.status, plan.next_bill_date),
        escape_html(&record.paynow_proxy_mask),
    ))
}

/// Adds a new name to the card that somebody joined from. Any other message stays as it is.
pub(crate) async fn refresh_plan_card<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    record: &PlanRecord,
    card: &TelegramMessage,
) {
    let is_card = card.text.as_deref().is_some_and(|text| {
        text.contains(&record.plan.name) && text.contains(HOW_TO_JOIN_IN_GROUP)
    });
    let Some(message_id) = message_id_opt(card).filter(|_| is_card) else {
        return;
    };
    let Ok(text) = plan_card_text(ctx, record).await else {
        return;
    };
    let edit = EditMessageTextRequest {
        chat_id: record.plan.chat_id.clone(),
        message_id,
        text: format!("✅ {text}"),
        parse_mode: Some("HTML"),
        reply_markup: Some(plan_card_keyboard(record, true, ctx.bot_username)),
        link_preview_options: Some(LinkPreviewOptions::disabled()),
    };
    let _ = ctx.api.edit_message_text(edit).await;
}

fn plan_card_keyboard(
    record: &PlanRecord,
    is_group: bool,
    bot_username: &str,
) -> InlineKeyboardMarkup {
    let plan = &record.plan;
    let invite = invite_button_row(
        bot_username,
        &plan.id,
        &plan.name,
        "📋 Copy Invite",
        "📤 Share Link",
    );
    if is_group {
        let join = CallbackAction::Join {
            plan_id: plan.id.clone(),
        };
        let mut row: Vec<InlineKeyboardButton> =
            callback_button("🙋 Join Plan", &join).into_iter().collect();
        row.push(InlineKeyboardButton::url(
            "🔔 Get DMs",
            format!("https://t.me/{bot_username}?start=dm_{}", plan.chat_id),
        ));
        return InlineKeyboardMarkup::new(vec![row, invite]);
    }
    let status = CallbackAction::Nav {
        target: "status".to_owned(),
    };
    let manage = CallbackAction::Edit {
        plan_id: plan.id.clone(),
        field: "menu".to_owned(),
    };
    InlineKeyboardMarkup::new(vec![
        invite,
        vec![move_button(bot_username, &plan.id, "👥 Use in a Group")],
        callback_button("📊 My Plans", &status)
            .into_iter()
            .chain(callback_button("⚙️ Manage", &manage))
            .collect(),
    ])
}

/// Opens Telegram's own list of groups, and brings the plan to the chosen one.
pub(crate) fn move_button(bot_username: &str, plan_id: &str, label: &str) -> InlineKeyboardButton {
    InlineKeyboardButton::url(
        label,
        format!("https://t.me/{bot_username}?startgroup=move_{plan_id}"),
    )
}

async fn save_session<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    session_key: &str,
    state: &NewPlanSession,
) -> Result<(), BotError> {
    let state_json = serde_json::to_string(state)?;
    let expires_at = ctx.iso_plus_secs(SETUP_SESSION_TTL_SECS);
    ctx.repo
        .save_setup_session(session_key, FLOW_NEWPLAN, &state_json, &expires_at)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_at_the_end_is_taken_as_the_price() {
        for (typed, name, cents) in [
            ("Music 17.98", "Music", Some(1_798)),
            ("Music 17,98", "Music", Some(1_798)),
            ("Rent S$1,500", "Rent", Some(150_000)),
            ("Rent 1,500", "Rent", Some(150_000)),
            ("Films S$22", "Films", Some(2_200)),
            ("Films S$ 22", "Films", Some(2_200)),
            ("Films $22/month", "Films", Some(2_200)),
            ("Films 22 a month", "Films", Some(2_200)),
            ("Films 22 SGD", "Films", Some(2_200)),
            ("Gym monthly", "Gym monthly", None),
            ("Office 365", "Office 365", None),
            ("Films 22", "Films 22", None),
            ("  Family  Plan - $9.5 ", "Family Plan", Some(950)),
            ("iCloud: 3.98", "iCloud", Some(398)),
            ("Spotify", "Spotify", None),
            ("Disney+", "Disney+", None),
            ("17.98", "17.98", None),
            ("iCloud 200GB", "iCloud 200GB", None),
            ("Rent 91234567", "Rent 91234567", None),
        ] {
            assert_eq!(
                split_name_and_price(typed),
                (name.to_owned(), cents),
                "{typed}"
            );
        }
        assert_eq!(without_price("Films 22", 2_200), "Films");
        assert_eq!(without_price("Office 365", 1_298), "Office 365");
    }
}
