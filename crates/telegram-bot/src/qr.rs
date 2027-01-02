//! PayNow QR codes: building one for a member, and sending it where only they see it.

use ledger_core::{
    CivilDate, LedgerError, PlanMember, PlanStatus, compute_member_balances,
    preview_member_share_cents,
};
use paynow_qr::{PayNowPayloadOptions, PayNowProxy, PngOptions, generate_paynow_qr_png};
use storage::{PlanRecord, SqlExecutor};

use crate::access::{is_other_group, why_not_a_payer};
use crate::callbacks::CallbackAction;
use crate::context::{BotContext, BotError, IdGenerator};
use crate::formatting::{
    SHORT_MONTHS, escape_html, format_sgd_abs, format_sgd_u64, format_user_mention,
};
use crate::members::member_name_with_members;
use crate::outgoing::{has_dms, note_if_blocked, send_to_plan_chat};
use crate::replies::answer_callback;
use crate::setup_flow::callback_button;
use crate::telegram_api::{
    EphemeralMessageParameters, InlineKeyboardButton, InlineKeyboardMarkup, ReplyMarkup,
    SendPhotoRequest, TelegramApi, TelegramCallbackQuery,
};

const MAX_PAYNOW_REF_LEN: usize = 25;
const MAX_PAYNOW_PAYER_LEN: usize = 8;
const MAX_PAYNOW_AMOUNT_CENTS: u64 = 99_999_999;
const QR_EXPIRY_DAYS: i32 = 14;

/// Generated PayNow QR image, caption, filename, and inline keyboard shared by group & DM flows.
pub(crate) struct MemberQrArtifact {
    pub photo_png: Vec<u8>,
    pub filename: String,
    pub caption: String,
    pub reply_markup: Option<ReplyMarkup>,
    #[cfg(test)]
    pub payload: String,
}

/// Outcome of preparing a member's PayNow QR for a plan.
pub(crate) enum MemberQrOutcome {
    Ready(MemberQrArtifact),
    Message(String),
}

/// One finished QR picture and the reference it carries.
struct QrPicture {
    png: Vec<u8>,
    reference: String,
    #[cfg(test)]
    payload: String,
}

/// Draws a PayNow QR. With an amount, the amount is locked and the code expires; without one, the
/// payer types the amount.
fn draw_qr(
    plan_record: &PlanRecord,
    proxy: &PayNowProxy,
    amount_cents: Option<u64>,
    payer_name: Option<&str>,
    today_sgt: CivilDate,
) -> Result<QrPicture, BotError> {
    let plan_name = &plan_record.plan.name;
    let reference = build_paynow_reference(plan_name, today_sgt, payer_name);
    let expiry = today_sgt.add_days(QR_EXPIRY_DAYS)?;
    let expiry = format!(
        "{:04}{:02}{:02}",
        expiry.year(),
        expiry.month(),
        expiry.day()
    );
    let qr = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy,
            amount_cents,
            editable: amount_cents.is_none(),
            expiry_sgt: amount_cents.map(|_| expiry.as_str()),
            merchant_name: Some(plan_name),
            reference: Some(&reference),
        },
        PngOptions::default(),
    )?;
    Ok(QrPicture {
        png: qr.png,
        reference,
        #[cfg(test)]
        payload: qr.payload,
    })
}

/// Who a QR is for.
pub(crate) struct QrReader<'a> {
    pub user_id: &'a str,
    pub display_name: &'a str,
    pub balance_cents: i64,
    /// What they already said they paid and the host has not checked.
    pub waiting_cents: u64,
}

impl QrReader<'_> {
    /// What is left to pay, which is below zero for someone who has paid ahead.
    fn due_cents(&self) -> i64 {
        let waiting = i64::try_from(self.waiting_cents).unwrap_or(i64::MAX);
        self.balance_cents.saturating_sub(waiting)
    }
}

/// Builds a member's QR, its caption and its buttons.
///
/// Someone who owes gets their debt. Otherwise, or with a `multiplier`, the QR is for that many
/// shares of the next bill. When there is no share yet, the payer types the amount.
pub(crate) fn build_member_qr_artifact(
    plan_record: &PlanRecord,
    members: &[PlanMember],
    proxy: &PayNowProxy,
    reader: &QrReader<'_>,
    today_sgt: CivilDate,
    multiplier: Option<u8>,
) -> Result<MemberQrArtifact, BotError> {
    let plan = &plan_record.plan;
    let name = escape_html(&plan.name);
    let mask = escape_html(&plan_record.paynow_proxy_mask);
    let is_host = reader.user_id == plan.host_user_id;
    let payer = (!is_host).then_some(reader.display_name);
    let balance_cents = reader.balance_cents;
    let share = preview_member_share_cents(plan, members, reader.user_id);

    let due_cents = reader.due_cents();
    let owes = due_cents > 0 && multiplier.is_none();
    let amount_cents = if owes {
        // PayNow has a limit per transfer, so a larger debt is paid in parts.
        Some(due_cents.unsigned_abs().min(MAX_PAYNOW_AMOUNT_CENTS))
    } else {
        let shares = u64::from(multiplier.unwrap_or(1));
        match share.map(|share| share.checked_mul(shares)) {
            Some(Some(cents)) if (1..=MAX_PAYNOW_AMOUNT_CENTS).contains(&cents) => Some(cents),
            None | Some(Some(0)) if multiplier.is_none() => None,
            _ => return Err(LedgerError::InvalidAmount.into()),
        }
    };
    let qr = draw_qr(plan_record, proxy, amount_cents, payer, today_sgt)?;
    let reference = escape_html(&qr.reference);
    let amount = amount_cents.map(format_sgd_u64).unwrap_or_default();
    let credit = format_sgd_abs(balance_cents);

    let no_share_yet = "No share set yet — add members or set the seats to lock the amount.";
    let caption = match (amount_cents, multiplier) {
        _ if owes => format!(
            "<b>{name}</b> — <b>{amount}</b>\nPayNow: <code>{mask}</code> • Ref: <code>{reference}</code>\nSave to gallery or scan, then tap <b>I Paid</b>."
        ),
        (Some(_), Some(m)) => format!(
            "<b>{name}</b> — {m}× Share: <b>{amount}</b>\n\
             PayNow: <code>{mask}</code> • Ref: <code>{reference}</code>\n\
             Pays {m} bills early. Once paid, tap <b>I Paid</b>."
        ),
        (Some(_), None) if is_host => format!(
            "<b>{name}</b> — <b>{amount}</b> each\n\
             PayNow: <code>{mask}</code> • Ref: <code>{reference}</code>\n\
             For one person's share. Save it, or forward it to friends."
        ),
        (Some(_), None) if balance_cents < 0 => format!(
            "<b>{name}</b> — Credit: <b>{credit}</b>\n\
             One bill: <b>{amount}</b> • Ref: <code>{reference}</code>\n\
             You've paid ahead. To add more, pay this and tap <b>I Paid</b>, or pick 2×/3× below."
        ),
        (Some(_), None) => format!(
            "<b>{name}</b> — Share: <b>{amount}</b>\n\
             PayNow: <code>{mask}</code> • Ref: <code>{reference}</code>\n\
             No bill due yet. To pay early, pay this and tap <b>I Paid</b>, or pick 2×/3× below."
        ),
        (None, _) => {
            let title = if is_host {
                "Your PayNow QR".to_owned()
            } else if balance_cents < 0 {
                format!("Credit: <b>{credit}</b>")
            } else {
                "Balance: <b>S$0.00</b>".to_owned()
            };
            format!(
                "<b>{name}</b> — {title}\n\
                 PayNow: <code>{mask}</code> (editable amount) • Ref: <code>{reference}</code>\n\
                 {no_share_yet}"
            )
        }
    };

    let mut rows = Vec::new();
    if let Some(cents) = amount_cents.filter(|_| !is_host) {
        let plan_id = plan.id.clone();
        let paid = if owes {
            CallbackAction::PaidUpTo {
                plan_id,
                cents,
                owed: cents.saturating_add(reader.waiting_cents),
            }
        } else {
            CallbackAction::PaidEarly { plan_id, cents }
        };
        rows.push(Vec::from_iter(callback_button(
            format!("✅ I Paid {amount}"),
            &paid,
        )));
    }
    if let Some(share) = share.filter(|_| !owes && !is_host && multiplier.is_none()) {
        let mut row = Vec::new();
        for mult in [2_u8, 3] {
            let cents = share.checked_mul(u64::from(mult));
            if let Some(cents) = cents.filter(|&cents| cents <= MAX_PAYNOW_AMOUNT_CENTS) {
                let top_up = CallbackAction::QrMultiple {
                    plan_id: plan.id.clone(),
                    mult,
                };
                let label = format!("{mult}× ({})", format_sgd_u64(cents));
                row.extend(callback_button(label, &top_up));
            }
        }
        rows.push(row);
    }
    rows.retain(|row| !row.is_empty());

    Ok(MemberQrArtifact {
        photo_png: qr.png,
        filename: format!("paynow-{}.png", plan.id),
        caption,
        reply_markup: (!rows.is_empty())
            .then(|| ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup::new(rows))),
        #[cfg(test)]
        payload: qr.payload,
    })
}

/// Returns what a member said they paid and the host has not checked yet.
pub(crate) async fn waiting_cents<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    user_id: &str,
) -> Result<u64, BotError> {
    let pending = ctx.repo.list_pending_claims(plan_id).await?;
    Ok(pending
        .iter()
        .filter(|claim| claim.member_user_id == user_id)
        .fold(0, |sum, claim| sum.saturating_add(claim.amount_cents)))
}

/// Validates redaction state, loads the plan's PayNow proxy, and builds a QR artifact.
pub(crate) async fn prepare_member_qr<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    ctx: &BotContext<'_, E, A, I>,
    plan_record: &PlanRecord,
    members: &[PlanMember],
    reader: &QrReader<'_>,
    multiplier: Option<u8>,
) -> Result<MemberQrOutcome, BotError> {
    if plan_record.paynow_proxy_mask == "REDACTED" {
        return Ok(MemberQrOutcome::Message(
            "This plan's PayNow details have been redacted.".to_string(),
        ));
    }

    if reader.waiting_cents > 0 && reader.due_cents() <= 0 {
        return Ok(MemberQrOutcome::Message(format!(
            "You said you paid {}. Nothing more to pay until the host has confirmed it.",
            format_sgd_u64(reader.waiting_cents)
        )));
    }

    let share = preview_member_share_cents(&plan_record.plan, members, reader.user_id);
    if multiplier.is_some() && share.is_none() {
        return Ok(MemberQrOutcome::Message(
            "No per-person share set yet — add members or set the seats first.".to_string(),
        ));
    }

    let Some(proxy) = ctx
        .repo
        .get_decrypted_plan_proxy(&plan_record.plan.id)
        .await?
    else {
        return Ok(MemberQrOutcome::Message(
            "No PayNow details configured for this plan.".to_string(),
        ));
    };

    let artifact = build_member_qr_artifact(
        plan_record,
        members,
        &proxy,
        reader,
        ctx.today_sgt(),
        multiplier,
    )?;
    Ok(MemberQrOutcome::Ready(artifact))
}

pub(crate) async fn handle_qr<E: SqlExecutor, A: TelegramApi, I: IdGenerator>(
    cq: &TelegramCallbackQuery,
    ctx: &BotContext<'_, E, A, I>,
    plan_id: &str,
    multiplier: Option<u8>,
    answered: &mut bool,
) -> Result<(), BotError> {
    if let Some(m) = multiplier
        && !(2..=12).contains(&m)
    {
        answer_callback(
            ctx,
            &cq.id,
            "This button is no longer valid.",
            true,
            answered,
        )
        .await?;
        return Ok(());
    }

    let plan_record = ctx.repo.get_plan(plan_id).await?;
    let Some(plan_record) = plan_record.filter(|rec| !is_other_group(cq, &rec.plan)) else {
        return answer_callback(ctx, &cq.id, "Plan not found.", true, answered).await;
    };

    let members = ctx.repo.list_plan_members(plan_id).await?;
    let entries = ctx.repo.list_ledger_entries(plan_id).await?;
    let balances = match compute_member_balances(&entries) {
        Ok(b) => b,
        Err(err) => {
            let _ = answer_callback(
                ctx,
                &cq.id,
                "Unable to compute your balance.",
                true,
                answered,
            )
            .await;
            return Err(err.into());
        }
    };

    let user_id = cq.from.id.to_string();
    let bal = balances.get(&user_id).copied().unwrap_or(0);
    if let Some(text) = why_not_a_payer(cq, &plan_record.plan, &members, bal) {
        return answer_callback(ctx, &cq.id, &text, true, answered).await;
    }

    let is_host = user_id == plan_record.plan.host_user_id;
    if plan_record.plan.status == PlanStatus::Archived
        && ((!is_host && bal <= 0) || multiplier.is_some())
    {
        answer_callback(ctx, &cq.id, "This plan is archived.", true, answered).await?;
        return Ok(());
    }

    let payer_name = member_name_with_members(ctx, plan_id, &members, &user_id).await;
    let artifact = match prepare_member_qr(
        ctx,
        &plan_record,
        &members,
        &QrReader {
            user_id: &user_id,
            display_name: &payer_name,
            balance_cents: bal,
            waiting_cents: waiting_cents(ctx, plan_id, &user_id).await?,
        },
        multiplier,
    )
    .await
    {
        Ok(MemberQrOutcome::Ready(artifact)) => artifact,
        Ok(MemberQrOutcome::Message(message)) => {
            answer_callback(ctx, &cq.id, &message, true, answered).await?;
            return Ok(());
        }
        Err(err) => {
            let _ =
                answer_callback(ctx, &cq.id, "Unable to generate PayNow QR.", true, answered).await;
            return Err(err);
        }
    };

    let tapped_in_dm = cq
        .message
        .as_ref()
        .is_some_and(|m| m.chat.chat_type == "private");

    // In private DM: always send a normal (non-ephemeral) photo so the user can Save to Gallery.
    if tapped_in_dm {
        ctx.send_photo(SendPhotoRequest {
            chat_id: Some(user_id),
            photo_png: artifact.photo_png,
            filename: artifact.filename,
            caption: Some(artifact.caption),
            parse_mode: Some("HTML"),
            reply_markup: artifact.reply_markup,
            ..SendPhotoRequest::default()
        })
        .await?;
        answer_callback(ctx, &cq.id, "PayNow QR sent!", false, answered).await?;
        return Ok(());
    }

    // In a group chat: ALWAYS try ephemeral private photo right inside the group FIRST
    // (even when dm_enabled == true) so the user doesn't get bounced out of the group!
    let ephemeral_res = ctx
        .send_photo(SendPhotoRequest {
            chat_id: None,
            photo_png: artifact.photo_png.clone(),
            filename: artifact.filename.clone(),
            caption: Some(artifact.caption.clone()),
            parse_mode: Some("HTML"),
            reply_markup: artifact.reply_markup.clone(),
            ephemeral: Some(EphemeralMessageParameters {
                callback_query_id: Some(cq.id.clone()),
                receiver_user_id: None,
                replace_callback_query_message: None,
            }),
            message_thread_id: None,
        })
        .await;

    if ephemeral_res.is_ok() {
        answer_callback(ctx, &cq.id, "PayNow QR sent!", false, answered).await?;
        return Ok(());
    }

    if has_dms(ctx, &user_id).await {
        let sent = ctx
            .send_photo(SendPhotoRequest {
                chat_id: Some(user_id.clone()),
                photo_png: artifact.photo_png,
                filename: artifact.filename,
                caption: Some(artifact.caption),
                parse_mode: Some("HTML"),
                reply_markup: artifact.reply_markup,
                ..SendPhotoRequest::default()
            })
            .await;
        note_if_blocked(ctx, &user_id, sent.as_ref().err()).await;
        if sent.is_ok() {
            let text = "Sent PayNow QR to your DM (tap Save to Gallery)!";
            return answer_callback(ctx, &cq.id, text, false, answered).await;
        }
    }

    // Last resort: a link in the group, which never shows the member's balance.
    let text = format!(
        "{}, tap below to get your PayNow QR in DM for <b>{}</b>.",
        format_user_mention(&user_id, &cq.from.display_name()),
        escape_html(&plan_record.plan.name)
    );
    let link = format!("https://t.me/{}?start=qr_{plan_id}", ctx.bot_username);
    let button = InlineKeyboardButton::url("💳 Get PayNow QR", link);
    let keyboard = InlineKeyboardMarkup::new(vec![vec![button]]);
    send_to_plan_chat(ctx, &plan_record, text, Some(keyboard)).await?;
    let toast = "Tap the link in chat to get your QR in DM.";
    answer_callback(ctx, &cq.id, toast, false, answered).await?;
    Ok(())
}

/// Builds a `<= 25`-byte ASCII PayNow reference string using only `[A-Za-z0-9-]`.
///
/// Format: `{PlanShort}-{MonYY}-{PayerShort}` when `payer_name` contains ASCII alphanumerics,
/// or `{PlanShort}-{MonYY}` for host previews or non-ASCII payer names.
pub fn build_paynow_reference(
    plan_name: &str,
    today_sgt: CivilDate,
    payer_name: Option<&str>,
) -> String {
    let month_idx = usize::from(today_sgt.month().saturating_sub(1)).min(11);
    let mon = SHORT_MONTHS[month_idx];
    let yy = today_sgt.year().rem_euclid(100);
    let mon_yy = format!("{mon}{yy:02}");

    let payer_short: String = payer_name
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(MAX_PAYNOW_PAYER_LEN)
        .collect();

    let suffix_len = if payer_short.is_empty() {
        1 + mon_yy.len()
    } else {
        1 + mon_yy.len() + 1 + payer_short.len()
    };
    let max_plan_len = MAX_PAYNOW_REF_LEN.saturating_sub(suffix_len);

    let mut plan_short: String = plan_name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(max_plan_len)
        .collect();
    if plan_short.is_empty() {
        plan_short.push_str("CENVY");
    }

    if payer_short.is_empty() {
        format!("{plan_short}-{mon_yy}")
    } else {
        format!("{plan_short}-{mon_yy}-{payer_short}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ledger_core::{Cadence, Plan, RoundingMode};

    #[test]
    fn paynow_reference_stays_within_25_ascii_bytes() {
        let date = CivilDate::new(2026, 4, 15).expect("valid date");

        let standard = build_paynow_reference("Spotify Family", date, Some("Alice"));
        assert_eq!(standard, "SpotifyFamily-Apr26-Alice");
        assert!(standard.len() <= MAX_PAYNOW_REF_LEN);
        assert!(standard.is_ascii());

        let host_only = build_paynow_reference("Spotify Family", date, None);
        assert_eq!(host_only, "SpotifyFamily-Apr26");
        assert!(host_only.len() <= MAX_PAYNOW_REF_LEN);

        let long_name = build_paynow_reference(
            "Super Ultra Mega Family Streaming Bundle 2026",
            date,
            Some("Bartholomew"),
        );
        assert_eq!(long_name, "SuperUltra-Apr26-Bartholo");
        assert_eq!(long_name.len(), MAX_PAYNOW_REF_LEN);

        let non_ascii = build_paynow_reference("🎵家庭计划🎶", date, Some("小明"));
        assert_eq!(non_ascii, "CENVY-Apr26");
        assert!(non_ascii.len() <= MAX_PAYNOW_REF_LEN);
    }

    fn reader<'a>(user_id: &'a str, display_name: &'a str) -> QrReader<'a> {
        QrReader {
            user_id,
            display_name,
            balance_cents: 0,
            waiting_cents: 0,
        }
    }

    #[test]
    fn build_member_qr_artifact_payload_locks_prebill_share_and_embeds_ref() {
        let date = CivilDate::new(2026, 4, 1).expect("valid date");
        let proxy = PayNowProxy::parse("+6591234567").expect("valid proxy");
        let mut plan_record = PlanRecord {
            plan: Plan {
                id: "pln-1".to_string(),
                chat_id: "-1001".to_string(),
                name: "Spotify Family".to_string(),
                host_user_id: "10".to_string(),
                total_cents: 1500,
                cadence: Cadence::Monthly,
                anchor_day: 1,
                rounding_mode: RoundingMode::HostSafeCeil,
                host_participates: true,
                split_seats: Some(3),
                reminder_days: vec![3, 7, 10],
                next_bill_date: date,
                cycle_count: 0,
                status: PlanStatus::Active,
            },
            chat_title: Some("Flatmates".to_string()),
            paynow_proxy_type: paynow_qr::ProxyKind::Mobile,
            paynow_proxy_mask: "+65 **** 4567".to_string(),
            last_billed_date: None,
            topic_id: None,
            skipped_until: None,
        };

        let locked = build_member_qr_artifact(
            &plan_record,
            &[],
            &proxy,
            &reader("20", "Alice"),
            date,
            None,
        )
        .expect("locked pre-bill artifact");
        assert!(locked.payload.contains("03010"), "must set editable=0");
        assert!(locked.payload.contains("54045.00"), "must lock 5.00");
        assert!(
            locked.payload.contains("62290125SpotifyFamily-Apr26-Alice"),
            "payload missing ref TLV: {}",
            locked.payload
        );

        let mult_2x = build_member_qr_artifact(
            &plan_record,
            &[],
            &proxy,
            &reader("20", "Alice"),
            date,
            Some(2),
        )
        .expect("locked 2x artifact");
        assert!(mult_2x.payload.contains("03010"));
        assert!(mult_2x.payload.contains("540510.00"));

        // Host preview omits payer name from reference
        let host = build_member_qr_artifact(
            &plan_record,
            &[],
            &proxy,
            &reader("10", "HostName"),
            date,
            None,
        )
        .expect("host locked preview");
        assert!(host.payload.contains("03010"));
        assert!(host.payload.contains("62230119SpotifyFamily-Apr26"));

        // Fallback to editable=1 when split_seats is None and 0 billable members
        plan_record.plan.split_seats = None;
        let editable = build_member_qr_artifact(
            &plan_record,
            &[],
            &proxy,
            &reader("20", "Alice"),
            date,
            None,
        )
        .expect("editable fallback");
        assert!(editable.payload.contains("03011"), "must set editable=1");
        assert!(editable.payload.contains("SpotifyFamily-Apr26-Alice"));
    }
}
