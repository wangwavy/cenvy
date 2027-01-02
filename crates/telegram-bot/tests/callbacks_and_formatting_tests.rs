use ledger_core::{Cadence, CivilDate, PlanStatus, ReminderTone};
#[cfg(feature = "reqwest-client")]
use telegram_bot::ReqwestTelegramClient;
use telegram_bot::{
    CallbackAction, CopyTextButton, EditMessageTextRequest, EphemeralMessageParameters, ForceReply,
    InlineKeyboardButton, InlineKeyboardMarkup, KeyboardButton, KeyboardButtonRequestUsers,
    LinkPreviewOptions, MemberBalanceDisplay, PlanStatusSummary, ReminderMember,
    ReplyKeyboardMarkup, ReplyKeyboardRemove, ReplyMarkup, SendMessageRequest,
    SendPhotoFileIdRequest, SharedUser, TelegramApiError, TelegramMessage, TelegramMessageEntity,
    TelegramUpdate, UsersShared, build_paynow_reference, decode_callback, encode_callback,
    escape_html, format_billing_card, format_reminder_text, format_sgd,
    format_sgt_timestamp_from_iso, format_status_text, parse_sgd_to_cents,
    percent_encode_url_component, telegram_share_url,
};

#[test]
fn callback_codec_roundtrips_all_twenty_three_variants_within_64_bytes() {
    let plan_id = "pln_AbCdEfGhIjKlMnOp".to_string(); // 20 bytes
    let claim_id = "clm_AbCdEfGhIjKlMnOp".to_string(); // 20 bytes
    let user_id = "123456789012".to_string(); // 12-digit Telegram user ID

    let cases = vec![
        CallbackAction::Join {
            plan_id: plan_id.clone(),
        },
        CallbackAction::Qr {
            plan_id: plan_id.clone(),
        },
        CallbackAction::Paid {
            plan_id: plan_id.clone(),
        },
        CallbackAction::ConfirmClaim {
            claim_id: claim_id.clone(),
        },
        CallbackAction::RejectClaim {
            claim_id: claim_id.clone(),
        },
        CallbackAction::BulkConfirm {
            plan_id: plan_id.clone(),
        },
        CallbackAction::Snooze {
            plan_id: plan_id.clone(),
        },
        CallbackAction::Setup {
            key: "cad".to_string(),
            value: "monthly".to_string(),
        },
        CallbackAction::Edit {
            plan_id: plan_id.clone(),
            field: "price".to_string(),
        },
        CallbackAction::Nav {
            target: "status".to_string(),
        },
        CallbackAction::ConfirmClaimStep2 {
            claim_id: claim_id.clone(),
        },
        CallbackAction::ConfirmClaimCustom {
            claim_id: claim_id.clone(),
        },
        CallbackAction::CancelClaim {
            claim_id: claim_id.clone(),
        },
        CallbackAction::AttachProof { claim_id },
        CallbackAction::BulkConfirmStep2 {
            plan_id: plan_id.clone(),
            claims: "0123abcd".to_string(),
        },
        CallbackAction::QrMultiple {
            plan_id: plan_id.clone(),
            mult: 12,
        },
        CallbackAction::PendingClaims {
            plan_id: plan_id.clone(),
        },
        CallbackAction::History {
            plan_id: plan_id.clone(),
        },
        CallbackAction::RemindNow {
            plan_id: plan_id.clone(),
        },
        CallbackAction::MemberAction {
            plan_id: plan_id.clone(),
            action: "pause".to_string(),
            user_id,
        },
        CallbackAction::LeavePlan {
            plan_id: plan_id.clone(),
        },
        CallbackAction::LeavePlanConfirm {
            plan_id: plan_id.clone(),
        },
        CallbackAction::OpenPlan { plan_id },
    ];

    let expected_prefixes = [
        "join:", "qr:", "paid:", "ok:", "no:", "bulk:", "snz:", "st:", "ed:", "nav:", "ok2:",
        "okd:", "can:", "prf:", "blk2:", "qrm:", "pnd:", "hist:", "rmd:", "mem:", "lv:", "lv2:",
        "pl:",
    ];

    assert_eq!(cases.len(), 23);
    assert_eq!(cases.len(), expected_prefixes.len());

    for (action, prefix) in cases.iter().zip(expected_prefixes.iter()) {
        let encoded = encode_callback(action).expect("valid action must encode");
        assert!(
            encoded.len() <= 64,
            "encoded callback `{encoded}` exceeded 64 bytes"
        );
        assert!(
            encoded.starts_with(prefix),
            "encoded `{encoded}` did not start with `{prefix}`"
        );
        let decoded = decode_callback(&encoded).expect("encoded callback must decode");
        assert_eq!(&decoded, action);
    }

    // Invalid QrMultiple multipliers (must be 2..=12)
    for bad_mult in [0u8, 1, 13, 255] {
        assert!(
            encode_callback(&CallbackAction::QrMultiple {
                plan_id: "pln-1".to_string(),
                mult: bad_mult,
            })
            .is_err(),
            "mult {bad_mult} must be rejected"
        );
        assert_eq!(decode_callback(&format!("qrm:pln-1:{bad_mult}")), None);
    }
    assert_eq!(decode_callback("qrm:pln-1:02"), None);
    assert_eq!(decode_callback("qrm:pln-1:+2"), None);
    assert_eq!(decode_callback("qrm:pln-1:abc"), None);
    assert_eq!(decode_callback("qrm:pln-1"), None);
    assert_eq!(decode_callback("qrm:pln-1:2:extra"), None);
    // PaidUpTo cents cap at 99_999_999; owed allows cumulative balances up to i64::MAX.
    assert!(decode_callback("pu:pln-1:99999999:99999999").is_some());
    assert_eq!(decode_callback("pu:pln-1:100000000:500"), None);
    assert_eq!(
        decode_callback("pu:pln-1:500:100000000"),
        Some(CallbackAction::PaidUpTo {
            plan_id: "pln-1".to_string(),
            cents: 500,
            owed: 100_000_000,
        })
    );
    assert_eq!(
        decode_callback(&format!("pu:pln-1:500:{}", (i64::MAX as u64) + 1)),
        None
    );
    assert!(
        encode_callback(&CallbackAction::PaidUpTo {
            plan_id: "pln-1".to_string(),
            cents: 100_000_000,
            owed: 500,
        })
        .is_err()
    );
    assert!(
        encode_callback(&CallbackAction::PaidUpTo {
            plan_id: "pln-1".to_string(),
            cents: 500,
            owed: (i64::MAX as u64) + 1,
        })
        .is_err()
    );
    assert!(decode_callback("pe:pln-1:99999999").is_some());
    assert_eq!(decode_callback("pe:pln-1:100000000"), None);

    // Invalid MemberAction encodings / decodings
    assert!(
        encode_callback(&CallbackAction::MemberAction {
            plan_id: "pln-1".to_string(),
            action: "rm:bad".to_string(),
            user_id: "123".to_string(),
        })
        .is_err()
    );
    assert_eq!(decode_callback("mem:pln-1:rm"), None);
    assert_eq!(decode_callback("mem:pln-1:rm:"), None);
    assert_eq!(decode_callback("mem:pln-1::123"), None);
    assert_eq!(decode_callback("mem:pln-1:rm:123:extra"), None);
}

#[test]
fn callback_codec_rejects_over_64_bytes_and_embedded_colons_and_empty_fields() {
    // 60-byte plan_id + "join:" (5 bytes) = 65 UTF-8 bytes
    let long_id = "a".repeat(60);
    assert!(encode_callback(&CallbackAction::Join { plan_id: long_id }).is_err());

    // Multi-byte UTF-8 boundary check: 20 x 3-byte chars = 60 bytes + "qr:" (3 bytes) = 63 bytes (ok)
    let ok_utf8 = "€".repeat(20);
    let encoded_ok = encode_callback(&CallbackAction::Qr {
        plan_id: ok_utf8.clone(),
    })
    .expect("63 UTF-8 bytes should fit");
    assert_eq!(encoded_ok.len(), 63);
    assert_eq!(
        decode_callback(&encoded_ok),
        Some(CallbackAction::Qr { plan_id: ok_utf8 })
    );

    // 21 x 3-byte chars = 63 bytes + "qr:" (3 bytes) = 66 bytes (reject)
    let too_long_utf8 = "€".repeat(21);
    assert!(
        encode_callback(&CallbackAction::Qr {
            plan_id: too_long_utf8
        })
        .is_err()
    );

    // Embedded colons must be rejected across all field positions
    assert!(
        encode_callback(&CallbackAction::Join {
            plan_id: "bad:id".to_string()
        })
        .is_err()
    );
    assert!(
        encode_callback(&CallbackAction::Setup {
            key: "k:1".to_string(),
            value: "v".to_string(),
        })
        .is_err()
    );
    assert!(
        encode_callback(&CallbackAction::Setup {
            key: "k".to_string(),
            value: "v:1".to_string(),
        })
        .is_err()
    );
    assert!(
        encode_callback(&CallbackAction::Edit {
            plan_id: "p:1".to_string(),
            field: "f".to_string(),
        })
        .is_err()
    );
    assert!(
        encode_callback(&CallbackAction::Edit {
            plan_id: "p".to_string(),
            field: "f:1".to_string(),
        })
        .is_err()
    );

    // Empty fields must be rejected
    assert!(
        encode_callback(&CallbackAction::Paid {
            plan_id: String::new()
        })
        .is_err()
    );
    assert!(
        encode_callback(&CallbackAction::Setup {
            key: String::new(),
            value: "v".to_string(),
        })
        .is_err()
    );

    // Invalid decode inputs
    assert_eq!(decode_callback(""), None);
    assert_eq!(decode_callback("unknown:123"), None);
    assert_eq!(decode_callback("join:"), None);
    assert_eq!(decode_callback("join:a:b"), None);
    assert_eq!(decode_callback("st:onlyone"), None);
    assert_eq!(decode_callback("st:a:b:c"), None);
    assert_eq!(decode_callback(&format!("join:{}", "x".repeat(60))), None);
}

#[test]
fn escape_html_escapes_all_special_characters() {
    assert_eq!(
        escape_html(r#"<script>&"alert"</script>"#),
        "&lt;script&gt;&amp;&quot;alert&quot;&lt;/script&gt;"
    );
    assert_eq!(escape_html("Netflix 4K & Chill"), "Netflix 4K &amp; Chill");
}

#[test]
fn format_sgd_and_parse_sgd_handle_exact_cents_and_edge_cases() {
    assert_eq!(format_sgd(0), "S$0.00");
    assert_eq!(format_sgd(350), "S$3.50");
    assert_eq!(format_sgd(2098), "S$20.98");
    assert_eq!(format_sgd(-705), "-S$7.05");
    assert_eq!(format_sgd(i64::MIN), "-S$92233720368547758.08");

    assert_eq!(parse_sgd_to_cents("20.98"), Some(2098));
    assert_eq!(parse_sgd_to_cents("S$20.98"), Some(2098));
    assert_eq!(parse_sgd_to_cents("$21"), Some(2100));
    assert_eq!(parse_sgd_to_cents("S$21"), Some(2100));
    assert_eq!(parse_sgd_to_cents("3.5"), Some(350));
    assert_eq!(parse_sgd_to_cents("0.01"), Some(1));
    assert_eq!(parse_sgd_to_cents("999999.99"), Some(99_999_999));

    assert_eq!(parse_sgd_to_cents("0"), None);
    assert_eq!(parse_sgd_to_cents("0.00"), None);
    assert_eq!(parse_sgd_to_cents("-5"), None);
    assert_eq!(parse_sgd_to_cents("1.234"), None);
    assert_eq!(parse_sgd_to_cents("abc"), None);
    assert_eq!(parse_sgd_to_cents("1000000.00"), None);
    assert_eq!(parse_sgd_to_cents("1."), None);
    assert_eq!(parse_sgd_to_cents(".50"), None);
}

#[test]
fn format_reminder_text_varies_by_tone_and_escapes_html_with_mentions() {
    let members = [
        ReminderMember {
            user_id: "1001",
            display_name: "Alice <Bob>",
            username: None,
            amount_owed_cents: 525,
        },
        ReminderMember {
            user_id: "1002",
            display_name: r#"Charlie & "Co""#,
            username: None,
            amount_owed_cents: 1050,
        },
    ];

    let gentle = format_reminder_text(
        "Netflix <4K> & Chill",
        "2026-04",
        ReminderTone::Gentle,
        &members,
        "+65 **** 4567",
    );
    let firm = format_reminder_text(
        "Netflix <4K> & Chill",
        "2026-04",
        ReminderTone::Firm,
        &members,
        "+65 **** 4567",
    );
    let final_msg = format_reminder_text(
        "Netflix <4K> & Chill",
        "2026-04",
        ReminderTone::Final,
        &members,
        "+65 **** 4567",
    );

    assert_ne!(gentle, firm);
    assert_ne!(firm, final_msg);
    assert_ne!(gentle, final_msg);

    for rendered in [&gentle, &firm, &final_msg] {
        assert!(rendered.contains("Netflix &lt;4K&gt; &amp; Chill"));
        assert!(rendered.contains(r#"<a href="tg://user?id=1001">Alice &lt;Bob&gt;</a>"#));
        assert!(
            rendered.contains(r#"<a href="tg://user?id=1002">Charlie &amp; &quot;Co&quot;</a>"#)
        );
        assert!(rendered.contains("S$5.25"));
        assert!(rendered.contains("S$10.50"));
        assert!(rendered.contains("+65 **** 4567"));
        assert!(!rendered.contains("<4K>"));
        assert!(!rendered.contains("<Bob>"));
    }
}

#[test]
fn billing_card_and_status_text_escape_html_and_render_masked_proxy() {
    let members = [
        MemberBalanceDisplay {
            user_id: "1001",
            display_name: "Alice <Host>",
            username: Some("alice_host"),
            balance_cents: 0,
            said_paid_cents: 0,
            has_ledger_activity: false,
            is_unreachable: true,
            is_paused: false,
        },
        MemberBalanceDisplay {
            user_id: "1002",
            display_name: "Bob & Co",
            username: None,
            balance_cents: 700,
            said_paid_cents: 700,
            has_ledger_activity: true,
            is_unreachable: false,
            is_paused: false,
        },
        MemberBalanceDisplay {
            user_id: "1003",
            display_name: "Cara",
            username: Some("@cara_sg"),
            balance_cents: -350,
            said_paid_cents: 0,
            has_ledger_activity: true,
            is_unreachable: true,
            is_paused: true,
        },
        MemberBalanceDisplay {
            user_id: "1004",
            display_name: "Dan",
            username: None,
            balance_cents: 0,
            said_paid_cents: 0,
            has_ledger_activity: true,
            is_unreachable: false,
            is_paused: false,
        },
        MemberBalanceDisplay {
            user_id: "1005",
            display_name: "Eve",
            username: None,
            balance_cents: 0,
            said_paid_cents: 0,
            has_ledger_activity: false,
            is_unreachable: true,
            is_paused: false,
        },
    ];

    let card = format_billing_card(
        "Family <Plan>",
        "2026-04",
        2100,
        "+65 **** 4567",
        &members,
        "1001",
    );
    assert!(card.contains("Family &lt;Plan&gt;"));
    assert!(card.contains("S$21.00"));
    assert!(card.contains("Alice &lt;Host&gt;"));
    assert!(card.contains("Bob &amp; Co"));
    assert!(card.contains("</a> — Host"));
    assert!(card.contains("— Owes <b>S$7.00</b> · says paid ⏳"));
    assert!(card.contains("— Credit <b>S$3.50</b> ⏸"));
    assert!(card.contains("Dan</a> — Paid"));
    assert!(card.contains("Eve</a> — Not billed yet"));
    assert!(card.contains("+65 **** 4567"));
    assert!(!card.contains("⚠️"));
    assert!(!card.contains("⚠"));

    let host_status = format_status_text(&[PlanStatusSummary {
        plan_name: "Family <Plan>",
        status: PlanStatus::Active,
        cadence: Cadence::Monthly,
        total_cents: 2100,
        next_bill_date: CivilDate::new(2026, 5, 1).expect("valid date"),
        proxy_mask: "+65 **** 4567",
        location_label: "Flatmates & Co + DM",
        per_person_cents: Some(700),
        active_slots: 2,
        split_seats: Some(3),
        latest_cycle_summary: Some("2026-04 (2 billed)"),
        host_user_id: "1001",
        is_for_host: true,
        members: &members,
    }]);
    assert!(host_status.contains("<b>Family &lt;Plan&gt;</b> · Monthly"));
    assert!(host_status.contains("<b>S$21.00</b> · S$7.00 each · 2 of 3 people"));
    assert!(host_status.contains("Next bill: 1 May 2026 · 📍 Flatmates &amp; Co + DM"));
    assert!(host_status.contains("Last bill: 2026-04 (2 billed)"));
    assert!(
        !host_status.contains("+65 **** 4567"),
        "/status omits PayNow mask (lives in Manage & QRs): {host_status}"
    );
    assert!(host_status.contains("Bob &amp; Co"));
    assert!(host_status.contains("— Owes <b>S$7.00</b> · says paid ⏳\n"));
    assert!(host_status.contains("— Credit <b>S$3.50</b> ⏸ ⚠️"));
    assert!(host_status.contains("Dan</a> — Paid ✅"));
    assert!(host_status.contains("Eve</a> — Not billed yet ⚠️"));
    assert!(
        host_status.contains("<i>⚠️ gets no bills or reminders. Open 👥 Members to fix it.</i>")
    );
    // Host's own row should show `Host` and not carry a registration badge.
    let alice_line = host_status
        .lines()
        .find(|l| l.contains("Alice &lt;Host&gt;"))
        .expect("alice line");
    assert!(alice_line.contains("— Host"));
    assert!(!alice_line.contains("⚠️"));

    // Non-host view omits registration badges and legend.
    let member_status = format_status_text(&[PlanStatusSummary {
        plan_name: "Family <Plan>",
        status: PlanStatus::Active,
        cadence: Cadence::Monthly,
        total_cents: 2100,
        next_bill_date: CivilDate::new(2026, 5, 1).expect("valid date"),
        proxy_mask: "+65 **** 4567",
        location_label: "DM only",
        per_person_cents: Some(700),
        active_slots: 2,
        split_seats: Some(3),
        latest_cycle_summary: None,
        host_user_id: "1001",
        is_for_host: false,
        members: &members,
    }]);
    assert!(member_status.contains("Next bill: 1 May 2026 · 📍 DM only"));
    assert!(!member_status.contains("⚠️"));
    assert!(!member_status.contains("⚠"));
}

#[cfg(feature = "reqwest-client")]
#[test]
fn reqwest_client_debug_redacts_bot_token() {
    let secret = "123456:ABC-DEF-SECRET-TOKEN";
    let client = ReqwestTelegramClient::new(secret);
    let debug_str = format!("{client:?}");
    assert!(!debug_str.contains(secret));
    assert!(!debug_str.contains("ABC-DEF-SECRET-TOKEN"));
    assert!(debug_str.contains("REDACTED"));
}

#[test]
fn telegram_api_models_and_errors_serialize() {
    let err_429 = TelegramApiError {
        status_code: 429,
        description: "Too Many Requests".to_string(),
        retry_after_sec: Some(12),
        migrate_to_chat_id: None,
    };
    assert!(err_429.is_rate_limited());
    assert!(!err_429.is_forbidden());

    let err_403 = TelegramApiError {
        status_code: 403,
        description: "Forbidden: bot was blocked by the user".to_string(),
        retry_after_sec: None,
        migrate_to_chat_id: None,
    };
    assert!(err_403.is_forbidden());
    assert!(!err_403.is_rate_limited());

    // Verify Bot API 10.5 JSON deserialization & request serialization
    let raw_update = r#"{
        "update_id": 99,
        "message": {
            "message_id": 42,
            "from": { "id": 7, "first_name": "Kai", "last_name": "Tan", "username": "kaitan" },
            "chat": { "id": -100123, "type": "supergroup", "title": "Home" },
            "text": "/status"
        }
    }"#;
    let update: TelegramUpdate = serde_json::from_str(raw_update).expect("valid update json");
    let msg = update.message.expect("message present");
    assert_eq!(msg.chat.chat_type, "supergroup");
    assert_eq!(msg.from.expect("from present").display_name(), "Kai Tan");

    let req = SendMessageRequest {
        message_thread_id: None,
        chat_id: None,
        text: "Private".to_string(),
        parse_mode: Some("HTML"),
        reply_to_message_id: None,
        reply_markup: Some(ReplyMarkup::InlineKeyboard(InlineKeyboardMarkup {
            inline_keyboard: vec![vec![InlineKeyboardButton {
                text: "Pay".to_string(),
                callback_data: Some("qr:p1".to_string()),
                url: None,
                copy_text: None,
            }]],
        })),
        ephemeral: Some(EphemeralMessageParameters {
            receiver_user_id: Some(7),
            callback_query_id: Some("cq-1".to_string()),
            replace_callback_query_message: Some(false),
        }),
        link_preview_options: Some(LinkPreviewOptions { is_disabled: true }),
    };
    let json = serde_json::to_value(&req).expect("serialize request");
    assert_eq!(json["ephemeral_message_parameters"]["receiver_user_id"], 7);
    assert_eq!(json["reply_markup"]["inline_keyboard"][0][0]["text"], "Pay");
    assert_eq!(json["link_preview_options"]["is_disabled"], true);

    let edit_req = EditMessageTextRequest {
        chat_id: "-100123".to_string(),
        message_id: 42,
        text: "Updated".to_string(),
        parse_mode: Some("HTML"),
        reply_markup: None,
        link_preview_options: Some(LinkPreviewOptions { is_disabled: true }),
    };
    let edit_json = serde_json::to_value(&edit_req).expect("serialize edit request");
    assert_eq!(edit_json["link_preview_options"]["is_disabled"], true);

    let default_req = SendMessageRequest::default();
    let default_json = serde_json::to_value(&default_req).expect("serialize default request");
    assert!(default_json.get("link_preview_options").is_none());

    let force_reply = ReplyMarkup::ForceReply(ForceReply {
        force_reply: true,
        selective: true,
    });
    let fr_json = serde_json::to_value(&force_reply).expect("serialize force reply");
    assert_eq!(fr_json["force_reply"], true);
    assert_eq!(fr_json["selective"], true);

    // Verify Bot API 7.11+ CopyTextButton serialization and Telegram share URL encoding
    let copy_btn =
        InlineKeyboardButton::copy_text("📋 Copy Invite", "https://t.me/CenvyBot?start=join_pln-1");
    assert_eq!(
        copy_btn.copy_text,
        Some(CopyTextButton {
            text: "https://t.me/CenvyBot?start=join_pln-1".to_string(),
        })
    );
    let copy_json = serde_json::to_value(&copy_btn).expect("serialize copy_text button");
    assert_eq!(copy_json["text"], "📋 Copy Invite");
    assert_eq!(
        copy_json["copy_text"]["text"],
        "https://t.me/CenvyBot?start=join_pln-1"
    );
    assert!(copy_json.get("callback_data").is_none());
    assert!(copy_json.get("url").is_none());

    assert_eq!(
        percent_encode_url_component("Family Plan & Co?a=1"),
        "Family%20Plan%20%26%20Co%3Fa%3D1"
    );
    assert_eq!(
        telegram_share_url(
            "https://t.me/CenvyBot?start=join_pln-1",
            "Join Family Plan on Cenvy"
        ),
        "https://t.me/share/url?url=https%3A%2F%2Ft.me%2FCenvyBot%3Fstart%3Djoin_pln-1&text=Join%20Family%20Plan%20on%20Cenvy"
    );
}

#[test]
fn ephemeral_telegram_message_deserializes_with_missing_message_id_and_is_bot() {
    let raw_ephemeral = r#"{
        "ephemeral_message_id": 987654,
        "from": { "id": 42, "is_bot": true, "first_name": "CenvyBot", "username": "CenvyBot" },
        "chat": { "id": -100123, "type": "supergroup", "title": "Home" },
        "text": "Private reply"
    }"#;
    let msg: TelegramMessage =
        serde_json::from_str(raw_ephemeral).expect("ephemeral message should deserialize");
    assert_eq!(msg.message_id, 0);
    assert_eq!(msg.ephemeral_message_id, Some(987654));
    assert!(msg.from.expect("from").is_bot);

    let raw_human = r#"{
        "message_id": 12,
        "from": { "id": 7, "first_name": "Kai" },
        "chat": { "id": 7, "type": "private" },
        "text": "hello"
    }"#;
    let human_msg: TelegramMessage =
        serde_json::from_str(raw_human).expect("normal message should deserialize");
    assert_eq!(human_msg.message_id, 12);
    assert_eq!(human_msg.ephemeral_message_id, None);
    assert!(!human_msg.from.expect("from").is_bot);
    assert!(human_msg.entities.is_empty());
    assert_eq!(human_msg.users_shared, None);
}

#[test]
fn telegram_update_deserializes_users_shared_entities_and_serializes_reply_keyboards() {
    let raw_users_shared = r#"{
        "update_id": 201,
        "message": {
            "message_id": 55,
            "from": { "id": 10, "first_name": "Host" },
            "chat": { "id": 10, "type": "private" },
            "users_shared": {
                "request_id": 42,
                "users": [
                    { "user_id": 20, "first_name": "Alice", "last_name": "Tan", "username": "alicetan" },
                    { "user_id": 21, "username": "bob_sg" },
                    { "user_id": 22 }
                ]
            }
        }
    }"#;
    let upd: TelegramUpdate =
        serde_json::from_str(raw_users_shared).expect("users_shared update should deserialize");
    let shared: UsersShared = upd
        .message
        .expect("message")
        .users_shared
        .expect("users_shared");
    assert_eq!(shared.request_id, 42);
    assert_eq!(shared.users.len(), 3);
    assert_eq!(shared.users[0].display_name(), "Alice Tan");
    assert_eq!(shared.users[1].display_name(), "@bob_sg");
    assert_eq!(shared.users[2].display_name(), "User 22");
    assert_eq!(
        SharedUser {
            user_id: 23,
            first_name: Some("  ".to_string()),
            last_name: Some(" Lim ".to_string()),
            username: None,
        }
        .display_name(),
        "Lim"
    );

    let raw_entities = r#"{
        "update_id": 202,
        "message": {
            "message_id": 56,
            "from": { "id": 10, "first_name": "Host" },
            "chat": { "id": -1001, "type": "supergroup" },
            "text": "/credit Alice 10",
            "entities": [
                { "type": "bot_command", "offset": 0, "length": 7 },
                {
                    "type": "text_mention",
                    "offset": 8,
                    "length": 5,
                    "user": { "id": 20, "first_name": "Alice" }
                }
            ]
        }
    }"#;
    let ent_upd: TelegramUpdate =
        serde_json::from_str(raw_entities).expect("entities update should deserialize");
    let entities: Vec<TelegramMessageEntity> = ent_upd.message.expect("message").entities;
    assert_eq!(entities.len(), 2);
    assert_eq!(entities[0].entity_type, "bot_command");
    assert_eq!(entities[0].user, None);
    assert_eq!(entities[1].entity_type, "text_mention");
    assert_eq!(entities[1].offset, 8);
    assert_eq!(entities[1].length, 5);
    assert_eq!(entities[1].user.as_ref().expect("user").id, 20);

    // ReplyKeyboardMarkup with request_users serialization
    let reply_kb = ReplyMarkup::ReplyKeyboard(ReplyKeyboardMarkup {
        keyboard: vec![vec![KeyboardButton {
            text: "Pick Members".to_string(),
            request_users: Some(KeyboardButtonRequestUsers {
                request_id: 7,
                user_is_bot: Some(false),
                max_quantity: Some(10),
                request_name: Some(true),
                request_username: Some(true),
            }),
        }]],
        resize_keyboard: Some(true),
        one_time_keyboard: Some(true),
        selective: Some(true),
    });
    let kb_json = serde_json::to_value(&reply_kb).expect("serialize ReplyKeyboardMarkup");
    assert_eq!(kb_json["keyboard"][0][0]["text"], "Pick Members");
    assert_eq!(kb_json["keyboard"][0][0]["request_users"]["request_id"], 7);
    assert_eq!(
        kb_json["keyboard"][0][0]["request_users"]["user_is_bot"],
        false
    );
    assert_eq!(
        kb_json["keyboard"][0][0]["request_users"]["max_quantity"],
        10
    );
    assert_eq!(kb_json["resize_keyboard"], true);
    assert_eq!(kb_json["one_time_keyboard"], true);
    assert_eq!(kb_json["selective"], true);

    // ReplyKeyboardRemove serialization
    let remove_kb = ReplyMarkup::ReplyKeyboardRemove(ReplyKeyboardRemove {
        remove_keyboard: true,
        selective: None,
    });
    let rm_json = serde_json::to_value(&remove_kb).expect("serialize ReplyKeyboardRemove");
    assert_eq!(rm_json["remove_keyboard"], true);
    assert!(rm_json.get("selective").is_none());

    // SendPhotoFileIdRequest serialization uses `"photo"` key
    let file_id_req = SendPhotoFileIdRequest {
        message_thread_id: None,
        chat_id: "10".to_string(),
        photo_file_id: "AgACAgUAAxkBAAIB".to_string(),
        caption: Some("Proof".to_string()),
        parse_mode: Some("HTML"),
        reply_markup: None,
    };
    let fid_json = serde_json::to_value(&file_id_req).expect("serialize SendPhotoFileIdRequest");
    assert_eq!(fid_json["chat_id"], "10");
    assert_eq!(fid_json["photo"], "AgACAgUAAxkBAAIB");
    assert_eq!(fid_json["caption"], "Proof");
    assert_eq!(fid_json["parse_mode"], "HTML");
    assert!(fid_json.get("reply_markup").is_none());
}

#[test]
fn paynow_reference_embeds_plan_month_and_payer_within_25_ascii_bytes() {
    let apr = CivilDate::new(2026, 4, 15).expect("valid date");
    let dec = CivilDate::new(2026, 12, 1).expect("valid date");
    let jan = CivilDate::new(2005, 1, 9).expect("valid date");

    let assert_valid_ref = |r: &str| {
        assert!(r.len() <= 25, "ref `{r}` exceeded 25 bytes ({})", r.len());
        assert!(
            r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "ref `{r}` contains invalid char"
        );
    };

    // Normal ASCII plan + short payer
    let normal = build_paynow_reference("Spotify Family", apr, Some("Alice"));
    assert_valid_ref(&normal);
    assert_eq!(normal, "SpotifyFamily-Apr26-Alice");

    // Long plan + long payer -> payer capped at 8, plan gets at least 10
    let long = build_paynow_reference(
        "Super Ultra Mega Family Streaming Bundle 2026",
        apr,
        Some("Bartholomew Tan"),
    );
    assert_valid_ref(&long);
    assert_eq!(long.len(), 25);
    assert_eq!(long, "SuperUltra-Apr26-Bartholo");

    // Emoji / Unicode plan & payer
    let emoji_both = build_paynow_reference("🎵家庭计划🎶", dec, Some("小明"));
    assert_valid_ref(&emoji_both);
    assert_eq!(emoji_both, "CENVY-Dec26");

    let emoji_plan_ascii_payer = build_paynow_reference("🎵家庭计划🎶", dec, Some("Wei Jie!"));
    assert_valid_ref(&emoji_plan_ascii_payer);
    assert_eq!(emoji_plan_ascii_payer, "CENVY-Dec26-WeiJie");

    // Host preview (no payer)
    let host_preview = build_paynow_reference("Netflix 4K", jan, None);
    assert_valid_ref(&host_preview);
    assert_eq!(host_preview, "Netflix4K-Jan05");
}

#[test]
fn format_sgt_timestamp_from_iso_handles_utc_midnight_month_end_leap_day_and_fallbacks() {
    // UTC midnight rollover: 16:33Z + 8h = next day 00:33 SGT
    assert_eq!(
        format_sgt_timestamp_from_iso("2027-01-01T16:33:00Z"),
        "2 Jan 00:33"
    );
    // Month-end rollover (non-leap Feb -> Mar)
    assert_eq!(
        format_sgt_timestamp_from_iso("2026-02-28T20:15:00Z"),
        "1 Mar 04:15"
    );
    // Leap-year rollover (2028-02-28 20:00Z -> 29 Feb 04:00 SGT)
    assert_eq!(
        format_sgt_timestamp_from_iso("2028-02-28T20:00:00Z"),
        "29 Feb 04:00"
    );
    // Year-end rollover (31 Dec 16:00Z -> 1 Jan 00:00 SGT)
    assert_eq!(
        format_sgt_timestamp_from_iso("2026-12-31T16:00:00Z"),
        "1 Jan 00:00"
    );
    // Same-day morning SGT & 16-char prefix without seconds
    assert_eq!(
        format_sgt_timestamp_from_iso("2026-04-01T01:05:00Z"),
        "1 Apr 09:05"
    );
    assert_eq!(
        format_sgt_timestamp_from_iso("2026-04-01T01:05"),
        "1 Apr 09:05"
    );
    // Malformed / short / non-ASCII inputs fall back cleanly with zero panics
    assert_eq!(format_sgt_timestamp_from_iso("bad"), "bad");
    assert_eq!(
        format_sgt_timestamp_from_iso("2026-13-40T99:99:00Z"),
        "2026-13-40T99:99"
    );
    assert_eq!(format_sgt_timestamp_from_iso("🎵🎵🎵🎵🎵🎵"), "🎵🎵🎵🎵");
    assert_eq!(format_sgt_timestamp_from_iso("a🎵🎵🎵🎵🎵"), "a🎵🎵🎵🎵🎵");

    // Reminders mention people by user ID even when they have a username, because only that
    // notifies them
    let with_user = [ReminderMember {
        user_id: "1001",
        display_name: "Matty",
        username: Some("matthew_sg"),
        amount_owed_cents: 450,
    }];
    let reminder = format_reminder_text(
        "Spotify",
        "Jan 2027",
        ReminderTone::Gentle,
        &with_user,
        "+65 **** 4567",
    );
    assert!(
        reminder.contains(r#"<a href="tg://user?id=1001">Matty</a>"#),
        "{reminder}"
    );
    assert!(reminder.contains("(Jan 2027)"), "{reminder}");
}
