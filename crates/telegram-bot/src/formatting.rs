use std::fmt::Write as _;

use ledger_core::{Cadence, CivilDate, PlanStatus, ReminderTone};

const MAX_PARSE_SGD_CENTS: u64 = 99_999_999;
const SHORT_MONTHS: [&str; 12] = [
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
    pub has_pending_claim: bool,
    pub has_ledger_activity: bool,
    pub dm_enabled: bool,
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
    pub host_user_id: Option<&'a str>,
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

/// Parses SGD text (e.g., `"20.98"`, `"S$20.98"`, `"$21"`, `"3.5"`) into integer cents (`1..=99_999_999`).
pub fn parse_sgd_to_cents(input: &str) -> Option<u64> {
    let mut s = input.trim();
    if let Some(rest) = s.strip_prefix("S$").or_else(|| s.strip_prefix("s$")) {
        s = rest.trim();
    } else if let Some(rest) = s.strip_prefix('$') {
        s = rest.trim();
    }

    if s.is_empty() {
        return None;
    }

    let (whole_str, frac_cents) = match s.split_once('.') {
        Some((whole, frac)) => {
            if whole.is_empty()
                || frac.is_empty()
                || frac.len() > 2
                || !whole.bytes().all(|b| b.is_ascii_digit())
                || !frac.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let frac_val: u64 = frac.parse().ok()?;
            let scaled = if frac.len() == 1 {
                frac_val * 10
            } else {
                frac_val
            };
            (whole, scaled)
        }
        None => {
            if !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (s, 0)
        }
    };

    let whole: u64 = whole_str.parse().ok()?;
    let total = whole.checked_mul(100)?.checked_add(frac_cents)?;
    if (1..=MAX_PARSE_SGD_CENTS).contains(&total) {
        Some(total)
    } else {
        None
    }
}

pub(crate) fn format_user_mention(user_id: &str, display_name: &str) -> String {
    format!(
        r#"<a href="tg://user?id={}">{}</a>"#,
        escape_html(user_id),
        escape_html(display_name)
    )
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
    host_user_id_for_dm_badge: Option<&str>,
) {
    let mention =
        format_user_mention_with_username(member.user_id, member.display_name, member.username);
    let paused_tag = if member.is_paused { " ⏸" } else { "" };
    if host_user_id_for_dm_badge == Some(member.user_id) {
        let _ = writeln!(out, "• {mention} — Host{paused_tag}");
        return;
    }

    let pending_tag = if member.has_pending_claim { " ⏳" } else { "" };
    let reg_badge = match host_user_id_for_dm_badge {
        Some(host_id) if member.user_id != host_id => {
            if member.dm_enabled {
                " ✅"
            } else {
                " ⚠️"
            }
        }
        _ => "",
    };

    if member.balance_cents > 0 {
        let _ = writeln!(
            out,
            "• {mention} — Owes <b>{}</b>{paused_tag}{pending_tag}{reg_badge}",
            format_sgd(member.balance_cents)
        );
    } else if member.balance_cents < 0 {
        let _ = writeln!(
            out,
            "• {mention} — Credit <b>{}</b>{paused_tag}{pending_tag}{reg_badge}",
            format_sgd_abs(member.balance_cents)
        );
    } else if !member.has_ledger_activity {
        let _ = writeln!(
            out,
            "• {mention} — Unbilled{paused_tag}{pending_tag}{reg_badge}"
        );
    } else {
        let _ = writeln!(
            out,
            "• {mention} — Paid{paused_tag}{pending_tag}{reg_badge}"
        );
    }
}

/// Formats a group billing summary card in Telegram HTML with masked PayNow metadata.
pub fn format_billing_card(
    plan_name: &str,
    cycle_key: &str,
    total_cents: u64,
    proxy_mask: &str,
    members: &[MemberBalanceDisplay<'_>],
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<b>{}</b> (<code>{}</code>)",
        escape_html(plan_name),
        escape_html(cycle_key)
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
            append_member_balance_line(&mut out, member, None);
        }
    }

    out.trim_end().to_string()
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
    let escaped_cycle = escape_html(cycle_key);
    let escaped_proxy = escape_html(proxy_mask);

    let mut out = String::new();
    match tone {
        ReminderTone::Gentle => {
            let _ = writeln!(
                out,
                "👋 <b>{escaped_plan}</b> (<code>{escaped_cycle}</code>) — friendly reminder:"
            );
        }
        ReminderTone::Firm => {
            let _ = writeln!(
                out,
                "🔔 <b>{escaped_plan}</b> (<code>{escaped_cycle}</code>) — still unpaid:"
            );
        }
        ReminderTone::Final => {
            let _ = writeln!(
                out,
                "⏳ <b>{escaped_plan}</b> (<code>{escaped_cycle}</code>) — final reminder:"
            );
        }
    }

    for member in members {
        let mention =
            format_user_mention_with_username(member.user_id, member.display_name, member.username);
        let _ = writeln!(
            out,
            "• {mention}: <b>{}</b>",
            format_sgd_u64(member.amount_owed_cents)
        );
    }

    let _ = write!(out, "\nPayNow: <code>{escaped_proxy}</code>");
    out
}

/// Formats a `/status` overview of all non-archived plans in a chat.
pub fn format_status_text(plans: &[PlanStatusSummary<'_>]) -> String {
    if plans.is_empty() {
        return "No plans yet. Run /newplan to create one.".to_string();
    }

    let mut out = String::new();
    let mut show_reg_legend = false;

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
                let seats = match plan.split_seats {
                    Some(target) => format!("{}/{target} seats", plan.active_slots),
                    None => {
                        let unit = if plan.active_slots == 1 {
                            "seat"
                        } else {
                            "seats"
                        };
                        format!("{} {unit}", plan.active_slots)
                    }
                };
                let _ = writeln!(
                    out,
                    "<b>{}</b> ({} ea · {seats})",
                    format_sgd_u64(plan.total_cents),
                    format_sgd_u64(share),
                );
            }
            None => {
                let _ = writeln!(out, "<b>{}</b>", format_sgd_u64(plan.total_cents));
            }
        }

        let short_date = format_short_date(plan.next_bill_date);
        if !plan.location_label.is_empty() {
            let _ = writeln!(
                out,
                "Next: {short_date} · 📍 {}",
                escape_html(plan.location_label)
            );
        } else {
            let _ = writeln!(out, "Next: {short_date}");
        }

        if let Some(cycle_summary) = plan.latest_cycle_summary {
            let _ = writeln!(out, "Last bill: {}", escape_html(cycle_summary));
        }

        if plan.members.is_empty() {
            out.push_str("• No members joined yet.");
        } else {
            for member in plan.members {
                if plan
                    .host_user_id
                    .is_some_and(|host_id| member.user_id != host_id)
                {
                    show_reg_legend = true;
                }
                append_member_balance_line(&mut out, member, plan.host_user_id);
            }
        }
    }

    let mut result = out.trim_end().to_string();
    if show_reg_legend {
        result.push_str("\n\n<i>✅ Bot DM on · ⚠️ Not registered</i>");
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
