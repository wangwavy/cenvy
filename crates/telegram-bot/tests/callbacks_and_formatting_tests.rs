use ledger_core::{
    Cadence, CivilDate, ExtractedReceipt, PlanStatus, ReceiptLineItem, ReminderTone,
};
#[cfg(feature = "http-client")]
use telegram_bot::ReqwestTelegramClient;
use telegram_bot::{
    CallbackAction, CopyTextButton, EphemeralMessageParameters, ForceReply, InlineKeyboardButton,
    InlineKeyboardMarkup, MemberBalanceDisplay, PlanStatusSummary, ReceiptVisionProvider,
    ReminderMember, ReplyMarkup, SendMessageRequest, TelegramApiError, TelegramMessage,
    TelegramUpdate, VisionError, decode_callback, encode_callback, escape_html,
    format_billing_card, format_reminder_text, format_sgd, format_status_text, parse_sgd_to_cents,
    percent_encode_url_component, telegram_share_url,
};

#[test]
fn callback_codec_roundtrips_all_eleven_variants_within_64_bytes() {
    let cases = vec![
        CallbackAction::Join {
            plan_id: "plan-123".to_string(),
        },
        CallbackAction::Qr {
            plan_id: "plan-123".to_string(),
        },
        CallbackAction::Paid {
            plan_id: "plan-123".to_string(),
        },
        CallbackAction::ConfirmClaim {
            claim_id: "clm-456".to_string(),
        },
        CallbackAction::RejectClaim {
            claim_id: "clm-456".to_string(),
        },
        CallbackAction::BulkConfirm {
            plan_id: "plan-123".to_string(),
        },
        CallbackAction::Snooze {
            plan_id: "plan-123".to_string(),
        },
        CallbackAction::Setup {
            key: "cad".to_string(),
            value: "monthly".to_string(),
        },
        CallbackAction::Edit {
            plan_id: "plan-123".to_string(),
            field: "price".to_string(),
        },
        CallbackAction::Nav {
            target: "status".to_string(),
        },
        CallbackAction::BillNow {
            plan_id: "plan-123".to_string(),
        },
    ];

    let expected_prefixes = [
        "join:", "qr:", "paid:", "ok:", "no:", "bulk:", "snz:", "st:", "ed:", "nav:", "bill:",
    ];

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
            amount_owed_cents: 525,
        },
        ReminderMember {
            user_id: "1002",
            display_name: r#"Charlie & "Co""#,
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
            balance_cents: 0,
            has_pending_claim: false,
        },
        MemberBalanceDisplay {
            user_id: "1002",
            display_name: "Bob & Co",
            balance_cents: 700,
            has_pending_claim: true,
        },
        MemberBalanceDisplay {
            user_id: "1003",
            display_name: "Cara",
            balance_cents: -350,
            has_pending_claim: false,
        },
    ];

    let card = format_billing_card("Family <Plan>", "2026-04", 2100, "+65 **** 4567", &members);
    assert!(card.contains("Family &lt;Plan&gt;"));
    assert!(card.contains("S$21.00"));
    assert!(card.contains("Alice &lt;Host&gt;"));
    assert!(card.contains("Bob &amp; Co"));
    assert!(card.contains("S$7.00"));
    assert!(card.contains("+65 **** 4567"));

    let status = format_status_text(&[PlanStatusSummary {
        plan_name: "Family <Plan>",
        status: PlanStatus::Active,
        cadence: Cadence::Monthly,
        total_cents: 2100,
        next_bill_date: CivilDate::new(2026, 5, 1).expect("valid date"),
        proxy_mask: "+65 **** 4567",
        members: &members,
    }]);
    assert!(status.contains("Family &lt;Plan&gt;"));
    assert!(status.contains("+65 **** 4567"));
    assert!(status.contains("Bob &amp; Co"));
    assert!(status.contains("S$7.00"));
    assert!(status.contains("S$3.50"));
}

#[cfg(feature = "http-client")]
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
    };
    assert!(err_429.is_rate_limited());
    assert!(!err_429.is_forbidden());

    let err_403 = TelegramApiError {
        status_code: 403,
        description: "Forbidden: bot was blocked by the user".to_string(),
        retry_after_sec: None,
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
    };
    let json = serde_json::to_value(&req).expect("serialize request");
    assert_eq!(json["ephemeral_message_parameters"]["receiver_user_id"], 7);
    assert_eq!(json["reply_markup"]["inline_keyboard"][0][0]["text"], "Pay");

    let force_reply = ReplyMarkup::ForceReply(ForceReply {
        force_reply: true,
        selective: true,
    });
    let fr_json = serde_json::to_value(&force_reply).expect("serialize force reply");
    assert_eq!(fr_json["force_reply"], true);
    assert_eq!(fr_json["selective"], true);

    // Verify Bot API 7.11+ CopyTextButton serialization and Telegram share URL encoding
    let copy_btn = InlineKeyboardButton::copy_text(
        "📋 Copy Invite Link",
        "https://t.me/CenvyBot?start=join_pln-1",
    );
    assert_eq!(
        copy_btn.copy_text,
        Some(CopyTextButton {
            text: "https://t.me/CenvyBot?start=join_pln-1".to_string(),
        })
    );
    let copy_json = serde_json::to_value(&copy_btn).expect("serialize copy_text button");
    assert_eq!(copy_json["text"], "📋 Copy Invite Link");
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

struct MockVisionProvider;

impl ReceiptVisionProvider for MockVisionProvider {
    async fn extract_receipt(
        &self,
        _image_bytes: &[u8],
        mime_type: &str,
    ) -> Result<ExtractedReceipt, VisionError> {
        if mime_type != "image/jpeg" {
            return Err(VisionError("unsupported mime".to_string()));
        }
        Ok(ExtractedReceipt {
            items: vec![ReceiptLineItem {
                name: "Laksa".to_string(),
                qty: 1,
                line_total_cents: 850,
            }],
            service_charge_cents: 85,
            gst_cents: 84,
            discount_cents: 0,
            reported_total_cents: 1019,
        })
    }
}

#[tokio::test]
async fn vision_provider_seam_extracts_receipt_or_returns_vision_error() {
    let provider = MockVisionProvider;
    let ok = provider
        .extract_receipt(b"jpeg-bytes", "image/jpeg")
        .await
        .expect("jpeg should succeed");
    assert_eq!(ok.reported_total_cents, 1019);

    let err = provider
        .extract_receipt(b"png-bytes", "image/png")
        .await
        .expect_err("png should fail");
    assert_eq!(err.to_string(), "unsupported mime");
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
}
