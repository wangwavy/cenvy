use std::collections::BTreeMap;
use std::fmt::Write as _;

use ledger_core::{Cadence, CivilDate, PlanStatus, ReminderTone};
use storage::{ERASED_NAME, UserRecord};

const MAX_PARSE_SGD_CENTS: u64 = 99_999_999;
pub(crate) const SHORT_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Formats a [`CivilDate`] in compact mobile-friendly notation (e.g., `2027-01-03` -> `"3 Jan 2027"`).
pub(crate) fn format_short_date(date: CivilDate) -> String {
    let month = SHORT_MONTHS[usize::from(date.month().saturating_sub(1)).min(11)];
    format!("{} {month} {}", date.day(), date.year())
}

/// Formats a [`CivilDate`] as a concise month + year label (e.g., `2027-01-03` -> `"Jan 2027"`).
pub(crate) fn format_short_month_year(date: CivilDate) -> String {
    let month = SHORT_MONTHS[usize::from(date.month().saturating_sub(1)).min(11)];
    format!("{month} {}", date.year())
}

/// Turns a cycle key such as `2027-01` into `Jan 2027` for people to read.
pub(crate) fn month_label(cycle_key: &str) -> String {
    CivilDate::parse(&format!("{cycle_key}-01"))
        .map_or_else(|_| escape_html(cycle_key), format_short_month_year)
}

/// Parses an RFC-3339 UTC timestamp (`"YYYY-MM-DDTHH:MM:SSZ"` or `"YYYY-MM-DDTHH:MM"` prefix),
/// converts to `Asia/Singapore` (UTC+8), and formats crisply as `"2 Jan 00:33"`.
///
/// Falls back safely to `iso.get(..16).unwrap_or(iso)` without panicking if unparseable.
pub fn format_sgt_timestamp_from_iso(iso: &str) -> String {
    let fallback = || iso.get(..16).unwrap_or(iso).to_owned();
    let bytes = iso.as_bytes();
    if bytes.len() < 16 || bytes[10] != b'T' || bytes[13] != b':' {
        return fallback();
    }
    let (Some(date_str), Some(hour_str), Some(min_str)) =
        (iso.get(..10), iso.get(11..13), iso.get(14..16))
    else {
        return fallback();
    };
    if !hour_str.bytes().all(|b| b.is_ascii_digit()) || !min_str.bytes().all(|b| b.is_ascii_digit())
    {
        return fallback();
    }
    let (Ok(date), Ok(utc_hour), Ok(utc_min)) = (
        CivilDate::parse(date_str),
        hour_str.parse::<u8>(),
        min_str.parse::<u8>(),
    ) else {
        return fallback();
    };
    if utc_hour > 23 || utc_min > 59 {
        return fallback();
    }

    let total_hour = u16::from(utc_hour) + 8;
    let (sgt_date, sgt_hour) = if total_hour >= 24 {
        match date.add_days(1) {
            Ok(next) => (next, (total_hour - 24) as u8),
            Err(_) => return fallback(),
        }
    } else {
        (date, total_hour as u8)
    };
    let month = SHORT_MONTHS[usize::from(sgt_date.month().saturating_sub(1)).min(11)];
    format!("{} {month} {:02}:{:02}", sgt_date.day(), sgt_hour, utc_min)
}

/// Member balance row rendered inside billing and status cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberBalanceDisplay<'a> {
    pub user_id: &'a str,
    pub display_name: &'a str,
    pub username: Option<&'a str>,
    pub balance_cents: i64,
    /// What they said they paid and the host has not checked, or 0.
    pub said_paid_cents: u64,
    pub has_ledger_activity: bool,
    /// Nothing the bot sends arrives: no DMs, and not in the group.
    pub is_unreachable: bool,
    pub is_paused: bool,
}

/// Member entry rendered inside a grouped reminder message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReminderMember<'a> {
    pub user_id: &'a str,
    pub display_name: &'a str,
    pub username: Option<&'a str>,
    pub amount_owed_cents: u64,
}

/// Summary of a single plan rendered by [`format_status_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanStatusSummary<'a> {
    pub plan_name: &'a str,
    pub status: PlanStatus,
    pub cadence: Cadence,
    pub total_cents: u64,
    pub next_bill_date: CivilDate,
    pub proxy_mask: &'a str,
    pub location_label: &'a str,
    pub per_person_cents: Option<u64>,
    pub active_slots: u64,
    pub split_seats: Option<u32>,
    pub latest_cycle_summary: Option<&'a str>,
    pub host_user_id: &'a str,
    /// The host sees more: who can't be reached, and what is still to collect.
    pub is_for_host: bool,
    pub members: &'a [MemberBalanceDisplay<'a>],
}

/// Escapes `&`, `<`, `>`, and `"` for Telegram `parse_mode = "HTML"`.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Formats integer cents into SGD currency notation (e.g., `350` -> `"S$3.50"`, `-705` -> `"-S$7.05"`).
pub fn format_sgd(cents: i64) -> String {
    let negative = cents < 0;
    let abs_cents = i128::from(cents).abs();
    let dollars = abs_cents / 100;
    let rem = abs_cents % 100;
    if negative {
        format!("-S${dollars}.{rem:02}")
    } else {
        format!("S${dollars}.{rem:02}")
    }
}

pub(crate) fn format_sgd_u64(cents: u64) -> String {
    let dollars = cents / 100;
    let rem = cents % 100;
    format!("S${dollars}.{rem:02}")
}

pub(crate) fn format_sgd_abs(cents: i64) -> String {
    let abs_cents = i128::from(cents).abs();
    let dollars = abs_cents / 100;
    let rem = abs_cents % 100;
    format!("S${dollars}.{rem:02}")
}

/// Takes words like "SGD" or "/month" off the end of a typed price.
pub(crate) fn without_price_words(text: &str) -> &str {
    const WORDS: [&str; 15] = [
        "sgd",
        "/month",
        "/mth",
        "/mo",
        "/year",
        "/yr",
        "per month",
        "per year",
        "a month",
        "a year",
        "each month",
        "every month",
        "monthly",
        "yearly",
        "only",
    ];
    let mut rest = text.trim_end();
    while let Some(word) = WORDS.iter().find(|word| {
        let at = rest.len().checked_sub(word.len());
        at.and_then(|at| rest.get(at..))
            .is_some_and(|end| end.eq_ignore_ascii_case(word))
            && rest[..rest.len() - word.len()]
                .ends_with(|ch: char| ch.is_ascii_digit() || ch == ' ')
    }) {
        rest = rest[..rest.len() - word.len()].trim_end();
    }
    rest
}

/// Reads a typed number with the commas people use: "1,200" and "1,200.50" have a thousands
/// separator, and "17,98" a decimal comma. Returns the whole part and the part after the point.
fn whole_and_fraction(number: &str) -> Option<(String, &str)> {
    let (whole, fraction) = match (number.rsplit_once('.'), number.rsplit_once(',')) {
        (Some((whole, fraction)), _) => (whole, Some(fraction)),
        (None, Some((whole, fraction))) if fraction.len() < 3 => (whole, Some(fraction)),
        _ => (number, None),
    };
    let mut groups = whole.split(',');
    let first = groups.next().unwrap_or_default();
    let is_grouped = !whole.contains(',') || (1..=3).contains(&first.len());
    let well_formed = is_grouped && groups.all(|group| group.len() == 3);
    let has_cents = fraction.is_none_or(|cents| (1..=2).contains(&cents.len()));
    (well_formed && has_cents).then(|| (whole.replace(',', ""), fraction.unwrap_or("0")))
}

/// "1 plan", "2 plans".
pub(crate) fn counted(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

/// How many people share a bill: "3 people", or "2 of 4 people" if the number is fixed.
pub(crate) fn people_sharing(active: u64, split_seats: Option<u32>) -> String {
    match split_seats {
        Some(seats) => format!("{active} of {seats} people"),
        None if active == 1 => "1 person".to_owned(),
        None => format!("{active} people"),
    }
}

/// Parses a typed price, such as "20.98", "S$1,200", "17,98" or "$22.98/month", into cents
/// (`1..=99_999_999`).
pub fn parse_sgd_to_cents(input: &str) -> Option<u64> {
    let text = without_price_words(input.trim());
    let number = ["S$", "s$", "$", "SGD", "sgd"]
        .iter()
        .find_map(|sign| text.strip_prefix(sign))
        .unwrap_or(text)
        .trim_start();
    let (whole, fraction) = whole_and_fraction(number)?;
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !is_number(&whole) || !is_number(fraction) {
        return None;
    }
    let cents: u64 = fraction.parse().ok()?;
    let cents = if fraction.len() == 1 {
        cents * 10
    } else {
        cents
    };
    let total = whole
        .parse::<u64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(cents)?;
    (1..=MAX_PARSE_SGD_CENTS).contains(&total).then_some(total)
}

/// Reads a bill day such as "5", "5th" or "day 5", and the month if one is named, as in "5 Aug".
pub(crate) fn parse_bill_day(input: &str) -> Option<(u8, Option<u8>)> {
    let text = input.to_ascii_lowercase();
    let mut day = None;
    let mut month = None;
    for word in text.split(|ch: char| !ch.is_ascii_alphanumeric()) {
        let digits = word.trim_end_matches(|ch: char| ch.is_ascii_alphabetic());
        if !digits.is_empty() {
            let is_day = matches!(&word[digits.len()..], "" | "st" | "nd" | "rd" | "th");
            let number = digits.parse::<u8>().ok().filter(|n| (1..=31).contains(n));
            if day.is_some() || !is_day {
                return None;
            }
            day = Some(number?);
        } else if let Some(found) = SHORT_MONTHS
            .iter()
            .position(|short| word.len() >= 3 && word.starts_with(&short.to_ascii_lowercase()))
        {
            month = u8::try_from(found + 1).ok();
        } else if !matches!(
            word,
            "" | "day" | "the" | "of" | "every" | "month" | "on" | "each"
        ) {
            return None;
        }
    }
    day.map(|day| (day, month))
}

/// Names every one of `user_ids` with [`member_label`], and tells people with the same name apart
/// by their @username or by a number. That part comes first, so that a short button still shows it.
pub(crate) fn member_labels(
    user_ids: &[&str],
    nicknames: &BTreeMap<String, String>,
    users: &BTreeMap<String, UserRecord>,
) -> BTreeMap<String, String> {
    let mut labels: BTreeMap<String, String> = user_ids
        .iter()
        .map(|&uid| {
            let nickname = nicknames.get(uid).map(String::as_str);
            (uid.to_owned(), member_label(uid, nickname, users.get(uid)))
        })
        .collect();
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (uid, label) in &labels {
        by_name
            .entry(label.to_lowercase())
            .or_default()
            .push(uid.clone());
    }
    for uids in by_name.into_values().filter(|uids| uids.len() > 1) {
        for (idx, uid) in uids.into_iter().enumerate() {
            let username = users.get(&uid).and_then(|user| user.username.as_deref());
            labels.entry(uid).and_modify(|label| {
                *label = match username {
                    Some(username) => format!("@{} ({label})", username.trim_start_matches('@')),
                    None => format!("#{} {label}", idx + 1),
                };
            });
        }
    }
    labels
}

/// Returns whether this is the name of someone who erased their data. Nothing may lead to them.
pub(crate) fn is_erased(display_name: &str) -> bool {
    display_name.ends_with(ERASED_NAME)
}

pub(crate) fn format_user_mention(user_id: &str, display_name: &str) -> String {
    if is_erased(display_name) {
        return escape_html(display_name);
    }
    format!(
        r#"<a href="tg://user?id={}">{}</a>"#,
        escape_html(user_id),
        escape_html(display_name)
    )
}

/// Longest member name shown, so a full member list still fits in one Telegram message.
const MAX_MEMBER_NAME_CHARS: usize = 40;

/// The name shown for a member: their nickname, else their Telegram name, else their user ID.
///
/// Some Telegram names are only an emoji or a number. Those also show the @username, so the host
/// can tell who it is.
pub(crate) fn member_label(
    user_id: &str,
    nickname: Option<&str>,
    user: Option<&UserRecord>,
) -> String {
    let Some(name) = nickname.or_else(|| user.map(|u| u.display_name.as_str())) else {
        return format!("User {user_id}");
    };
    let name = truncate_label(name, MAX_MEMBER_NAME_CHARS);
    match user.and_then(|u| u.username.as_deref()) {
        Some(username) if !name.chars().any(char::is_alphabetic) => {
            format!("{name} (@{})", username.trim_start_matches('@'))
        }
        _ => name,
    }
}

pub(crate) fn format_user_mention_with_username(
    user_id: &str,
    display_name: &str,
    username: Option<&str>,
) -> String {
    if let Some(clean_username) = username
        .map(|u| u.trim().trim_start_matches('@'))
        .filter(|u| !u.is_empty() && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        format!(
            r#"<a href="https://t.me/{}">{}</a>"#,
            escape_html(clean_username),
            escape_html(display_name)
        )
    } else {
        format_user_mention(user_id, display_name)
    }
}

/// Describes a member's balance, e.g. "Owes S$5.00".
pub(crate) fn balance_label(balance_cents: i64, was_billed: bool) -> String {
    match balance_cents {
        1.. => format!("Owes <b>{}</b>", format_sgd(balance_cents)),
        ..0 => format!("Credit <b>{}</b>", format_sgd_abs(balance_cents)),
        0 if was_billed => "Paid ✅".to_string(),
        0 => "Not billed yet".to_string(),
    }
}

/// Describes a balance inside a sentence, e.g. "owes S$5.00".
pub(crate) fn balance_summary(balance_cents: i64) -> String {
    match balance_cents {
        1.. => format!("owes <b>{}</b>", format_sgd(balance_cents)),
        ..0 => format!("credit <b>{}</b>", format_sgd_abs(balance_cents)),
        0 => "<b>settled</b>".to_string(),
    }
}

pub(crate) fn truncate_label(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub(crate) fn cadence_label(cadence: Cadence) -> &'static str {
    match cadence {
        Cadence::Monthly => "Monthly",
        Cadence::Quarterly => "Quarterly",
        Cadence::Semiannual => "Half-Yearly",
        Cadence::Yearly => "Yearly",
    }
}

pub(crate) fn plan_status_label(status: PlanStatus) -> &'static str {
    match status {
        PlanStatus::Active => "Active",
        PlanStatus::Paused => "Paused",
        PlanStatus::Archived => "Archived",
    }
}

fn append_member_balance_line(
    out: &mut String,
    member: &MemberBalanceDisplay<'_>,
    host_user_id: &str,
    is_for_host: bool,
) {
    let mention =
        format_user_mention_with_username(member.user_id, member.display_name, member.username);
    let paused_tag = if member.is_paused { " ⏸" } else { "" };
    if member.user_id == host_user_id {
        let _ = writeln!(out, "• {mention} — Host{paused_tag}");
        return;
    }

    let pending_tag = match member.said_paid_cents {
        0 => String::new(),
        cents if i64::try_from(cents) == Ok(member.balance_cents) => " · says paid ⏳".to_owned(),
        cents => format!(" · says paid {} ⏳", format_sgd_u64(cents)),
    };
    let reach_mark = if is_for_host && member.is_unreachable {
        " ⚠️"
    } else {
        ""
    };

    let balance = balance_label(member.balance_cents, member.has_ledger_activity);
    let _ = writeln!(
        out,
        "• {mention} — {balance}{paused_tag}{pending_tag}{reach_mark}"
    );
}

/// Formats a group billing summary card in Telegram HTML with masked PayNow metadata.
pub fn format_billing_card(
    plan_name: &str,
    cycle_key: &str,
    total_cents: u64,
    proxy_mask: &str,
    members: &[MemberBalanceDisplay<'_>],
    host_user_id: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<b>{}</b> · {}",
        escape_html(plan_name),
        month_label(cycle_key)
    );
    let _ = writeln!(
        out,
        "Total: <b>{}</b> • PayNow: <code>{}</code>",
        format_sgd_u64(total_cents),
        escape_html(proxy_mask)
    );

    if !members.is_empty() {
        out.push('\n');
        for member in members {
            append_member_balance_line(&mut out, member, host_user_id, false);
        }
    }

    clip_lines(&out).trim_end().to_string()
}

/// Room for text in one message. Telegram allows 4096 characters, and this leaves space for a footer.
const MAX_BODY_CHARS: usize = 3_800;

/// Shortens a long list so that it fits in one message, keeping whole lines.
///
/// Telegram counts characters after removing the HTML, so long links do not use up the room.
/// Every tag must be closed on the line it was opened on.
pub(crate) fn clip_lines(text: &str) -> String {
    let mut used = 0;
    let mut kept = 0;
    for line in text.split_inclusive('\n') {
        used += visible_len(line);
        if used > MAX_BODY_CHARS {
            let hidden = text[kept..].lines().filter(|l| l.starts_with('•')).count();
            return format!("{}\n<i>…and {hidden} more</i>\n", text[..kept].trim_end());
        }
        kept += line.len();
    }
    text.to_owned()
}

/// Counts UTF-16 units outside HTML tags, which is how Telegram measures a message.
pub(crate) fn visible_len(html: &str) -> usize {
    let mut in_tag = false;
    html.chars()
        .map(|ch| match ch {
            '<' => {
                in_tag = true;
                0
            }
            '>' if in_tag => {
                in_tag = false;
                0
            }
            _ if in_tag => 0,
            _ => ch.len_utf16(),
        })
        .sum()
}

/// Formats a polite escalating payment reminder message in Telegram HTML.
pub fn format_reminder_text(
    plan_name: &str,
    cycle_key: &str,
    tone: ReminderTone,
    members: &[ReminderMember<'_>],
    proxy_mask: &str,
) -> String {
    let escaped_plan = escape_html(plan_name);
    let month = month_label(cycle_key);
    let escaped_proxy = escape_html(proxy_mask);

    let mut out = String::new();
    match tone {
        ReminderTone::Gentle => {
            let _ = writeln!(
                out,
                "👋 <b>{escaped_plan}</b> ({month}) — friendly reminder:"
            );
        }
        ReminderTone::Firm => {
            let _ = writeln!(out, "🔔 <b>{escaped_plan}</b> ({month}) — still unpaid:");
        }
        ReminderTone::Final => {
            let _ = writeln!(out, "⏳ <b>{escaped_plan}</b> ({month}) — final reminder:");
        }
    }

    for member in members {
        // A user-ID mention notifies the person; a t.me profile link would not.
        let mention = format_user_mention(member.user_id, member.display_name);
        let _ = writeln!(
            out,
            "• {mention}: <b>{}</b>",
            format_sgd_u64(member.amount_owed_cents)
        );
    }

    format!("{}\nPayNow: <code>{escaped_proxy}</code>", clip_lines(&out))
}

/// Explains the mark next to people the bot cannot reach at all.
const UNREACHABLE_LEGEND: &str =
    "\n\n<i>⚠️ gets no bills or reminders. Open 👥 Members to fix it.</i>";

/// Says when the next bill goes out. A plan that is paused or archived has none.
pub(crate) fn next_bill_line(status: PlanStatus, next_bill_date: CivilDate) -> String {
    match status {
        PlanStatus::Active => format!("Next bill: {}", format_short_date(next_bill_date)),
        PlanStatus::Paused => "No bills while it's paused".to_owned(),
        PlanStatus::Archived => "No more bills".to_owned(),
    }
}

/// Formats a `/status` overview of all non-archived plans in a chat.
pub fn format_status_text(plans: &[PlanStatusSummary<'_>]) -> String {
    if plans.is_empty() {
        return "No plans yet. Run /newplan to create one.".to_string();
    }

    let mut out = String::new();
    let mut show_legend = false;

    for (idx, plan) in plans.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        let status_suffix = match plan.status {
            PlanStatus::Active => "",
            PlanStatus::Paused => " [Paused]",
            PlanStatus::Archived => " [Archived]",
        };
        let _ = writeln!(
            out,
            "<b>{}</b> · {}{status_suffix}",
            escape_html(plan.plan_name),
            cadence_label(plan.cadence),
        );

        match plan.per_person_cents {
            Some(share) => {
                let _ = writeln!(
                    out,
                    "<b>{}</b> · {} each · {}",
                    format_sgd_u64(plan.total_cents),
                    format_sgd_u64(share),
                    people_sharing(plan.active_slots, plan.split_seats),
                );
            }
            None => {
                let _ = writeln!(out, "<b>{}</b>", format_sgd_u64(plan.total_cents));
            }
        }

        let next_bill = next_bill_line(plan.status, plan.next_bill_date);
        if plan.location_label.is_empty() {
            let _ = writeln!(out, "{next_bill}");
        } else {
            let _ = writeln!(out, "{next_bill} · 📍 {}", escape_html(plan.location_label));
        }

        if let Some(cycle_summary) = plan.latest_cycle_summary {
            let _ = writeln!(out, "Last bill: {}", escape_html(cycle_summary));
        }

        // What the host most wants to know, before the list of names.
        if plan.is_for_host {
            let friends = || {
                plan.members
                    .iter()
                    .filter(|m| m.user_id != plan.host_user_id)
            };
            let owed: i64 = friends().map(|m| m.balance_cents.max(0)).sum();
            if owed > 0 {
                let _ = writeln!(out, "Still to collect: <b>{}</b>", format_sgd(owed));
            } else if friends().any(|m| m.has_ledger_activity) {
                out.push_str("Everyone has paid ✅\n");
            }
        }

        if plan.members.is_empty() {
            out.push_str("• No members joined yet.");
        } else {
            for member in plan.members {
                show_legend |= plan.is_for_host
                    && member.user_id != plan.host_user_id
                    && member.is_unreachable;
                append_member_balance_line(&mut out, member, plan.host_user_id, plan.is_for_host);
            }
        }
    }

    let mut result = clip_lines(&out).trim_end().to_string();
    if show_legend {
        result.push_str(UNREACHABLE_LEGEND);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_short_date_formats_day_month_year() {
        assert_eq!(
            format_short_date(CivilDate::new(2027, 1, 3).expect("valid date")),
            "3 Jan 2027"
        );
        assert_eq!(
            format_short_date(CivilDate::new(2026, 12, 25).expect("valid date")),
            "25 Dec 2026"
        );
    }

    #[test]
    fn format_user_mention_with_username_uses_t_me_links_and_falls_back_cleanly() {
        assert_eq!(
            format_user_mention_with_username("1001", "Alice <1>", Some("alice_sg")),
            r#"<a href="https://t.me/alice_sg">Alice &lt;1&gt;</a>"#
        );
        assert_eq!(
            format_user_mention_with_username("1002", "Bob & Co", Some("  @Bob_99  ")),
            r#"<a href="https://t.me/Bob_99">Bob &amp; Co</a>"#
        );
        for invalid in [
            None,
            Some(""),
            Some("   "),
            Some("@@@"),
            Some("bad name"),
            Some("foo/bar"),
            Some("bad-dash"),
            Some("x\"y"),
        ] {
            assert_eq!(
                format_user_mention_with_username("1003", "Cara", invalid),
                r#"<a href="tg://user?id=1003">Cara</a>"#,
                "expected fallback for {invalid:?}"
            );
        }
    }
}
