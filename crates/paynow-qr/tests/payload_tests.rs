use paynow_qr::{
    PayNowError, PayNowPayloadOptions, PayNowProxy, build_paynow_payload, crc16_ccitt_false,
    format_crc16,
};

#[test]
fn crc16_ccitt_false_standard_check_value() {
    assert_eq!(crc16_ccitt_false(b"123456789"), 0x29B1);
    assert_eq!(crc16_ccitt_false(b""), 0xFFFF);
}

#[test]
fn format_crc16_pads_leading_zeros_and_uppercases() {
    assert_eq!(format_crc16(0x0000), "0000");
    assert_eq!(format_crc16(0x000F), "000F");
    assert_eq!(format_crc16(0x00AB), "00AB");
    assert_eq!(format_crc16(0x29B1), "29B1");
    assert_eq!(format_crc16(0xFFFF), "FFFF");
    assert_eq!(format_crc16(crc16_ccitt_false(b"123456789")), "29B1");
}

#[test]
fn dynamic_mobile_payload_matches_emvco_spec_and_crc() {
    let proxy = PayNowProxy::parse("+65 9123 4567").expect("valid mobile");
    let opts = PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: Some(350),
        editable: false,
        expiry_sgt: Some("20280229"),
        merchant_name: Some("Spotify Family 🎵"),
        reference: Some("SPOT-202701-ALICE!"),
    };

    let payload = build_paynow_payload(&opts).expect("valid dynamic payload");
    assert!(payload.is_ascii(), "payload must be pure ASCII: {payload}");

    assert!(payload.starts_with("000201010212"), "payload: {payload}");
    assert!(
        payload.contains("0009SG.PAYNOW010100211+659123456703010040820280229"),
        "missing expected MAI block in {payload}"
    );
    assert!(
        payload.contains("52040000530370254043.505802SG"),
        "missing expected tx fields in {payload}"
    );
    assert!(
        payload.contains("5914Spotify Family"),
        "missing sanitized merchant name in {payload}"
    );
    assert!(
        payload.contains("6009Singapore"),
        "missing merchant city in {payload}"
    );
    assert!(
        payload.contains("62210117SPOT-202701-ALICE"),
        "missing sanitized reference in {payload}"
    );

    assert!(payload.len() >= 8);
    let (body_with_crc_tag, crc_hex) = payload.split_at(payload.len() - 4);
    assert!(
        body_with_crc_tag.ends_with("6304"),
        "missing 6304 tag before CRC: {payload}"
    );
    let expected_crc = format!("{:04X}", crc16_ccitt_false(body_with_crc_tag.as_bytes()));
    assert_eq!(crc_hex, expected_crc);
}

#[test]
fn static_payload_sanitizes_merchant_fallback_and_caps_reference() {
    let proxy = PayNowProxy::parse("81234567").expect("valid mobile");
    let long_ref = "A".repeat(40);
    let opts = PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: None,
        editable: false,
        expiry_sgt: None,
        merchant_name: Some("🎉🎉🎉"),
        reference: Some(&long_ref),
    };

    let payload = build_paynow_payload(&opts).expect("valid static payload");
    assert!(payload.starts_with("000201010211"), "payload: {payload}");
    assert!(
        payload.contains("03011"),
        "amount_cents: None must force editable=1 in {payload}"
    );
    assert!(
        payload.contains("5902NA"),
        "emoji-only merchant must fall back to NA in {payload}"
    );
    let expected_ref = format!("62290125{}", "A".repeat(25));
    assert!(
        payload.contains(&expected_ref),
        "reference must cap at 25 chars in {payload}"
    );
}

#[test]
fn uen_proxy_editable_amount_and_omitted_reference() {
    let proxy = PayNowProxy::parse("201912345a").expect("valid UEN");
    let opts = PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: Some(1),
        editable: true,
        expiry_sgt: Some("20000229"),
        merchant_name: None,
        reference: Some("   !@#$   "),
    };

    let payload = build_paynow_payload(&opts).expect("valid UEN payload");
    assert!(
        payload.contains("26490009SG.PAYNOW010120210201912345A03011040820000229"),
        "unexpected UEN MAI block in {payload}"
    );
    assert!(
        payload.contains("54040.01"),
        "missing 0.01 amount in {payload}"
    );
    assert!(
        payload.contains("5902NA"),
        "missing default NA in {payload}"
    );
    assert!(
        payload.contains("6009Singapore6304"),
        "empty sanitized reference must omit tag 62 in {payload}"
    );

    let (body_with_crc_tag, crc_hex) = payload.split_at(payload.len() - 4);
    assert_eq!(
        crc_hex,
        format!("{:04X}", crc16_ccitt_false(body_with_crc_tag.as_bytes()))
    );
}

#[test]
fn max_amount_formats_correctly() {
    let proxy = PayNowProxy::parse("+6591234567").expect("valid mobile");
    let opts = PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: Some(99_999_999),
        editable: false,
        expiry_sgt: None,
        merchant_name: Some("  Alice_Store-1.0  "),
        reference: None,
    };

    let payload = build_paynow_payload(&opts).expect("max amount valid");
    assert!(payload.contains("5409999999.99"), "payload: {payload}");
    assert!(
        payload.contains("5915Alice_Store-1.0"),
        "payload: {payload}"
    );
}

#[test]
fn rejects_invalid_amounts() {
    let proxy = PayNowProxy::parse("+6591234567").expect("valid mobile");
    for amount in [0, 100_000_000] {
        let opts = PayNowPayloadOptions {
            proxy: &proxy,
            amount_cents: Some(amount),
            editable: false,
            expiry_sgt: None,
            merchant_name: None,
            reference: None,
        };
        assert_eq!(
            build_paynow_payload(&opts),
            Err(PayNowError::InvalidAmount),
            "amount {amount} should be rejected"
        );
    }
}

#[test]
fn rejects_invalid_expiry_dates() {
    let proxy = PayNowProxy::parse("+6591234567").expect("valid mobile");
    let invalid_dates = [
        "20270229", // 2027 is not a leap year
        "19000229", // 1900 is divisible by 100, not 400
        "18991231", // year < 1900
        "20270230",
        "20270431",
        "20271301",
        "20270001",
        "20270100",
        "2027010",
        "202701010",
        "abcdefgh",
    ];

    for expiry in invalid_dates {
        let opts = PayNowPayloadOptions {
            proxy: &proxy,
            amount_cents: Some(100),
            editable: false,
            expiry_sgt: Some(expiry),
            merchant_name: None,
            reference: None,
        };
        assert_eq!(
            build_paynow_payload(&opts),
            Err(PayNowError::InvalidExpiryDate),
            "expiry {expiry} should be rejected"
        );
    }
}

#[test]
fn sanitizes_very_long_mixed_emoji_inputs_without_unbounded_growth() {
    let proxy = PayNowProxy::parse("+6591234567").expect("valid mobile");

    // 100 KB of emoji + leading spaces + valid merchant text + huge trailing garbage
    let mut long_merchant = "🎉🚀".repeat(12_500);
    long_merchant.push_str("   Kopi  O-1.5_SG   ");
    long_merchant.push_str(&"🔥".repeat(12_500));

    let mut long_ref = "💎".repeat(10_000);
    long_ref.push_str(" !@# INV_2027-01.ALPHA.BETA.GAMMA ");
    long_ref.push_str(&"Z".repeat(50_000));

    let opts = PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: Some(450),
        editable: false,
        expiry_sgt: None,
        merchant_name: Some(&long_merchant),
        reference: Some(&long_ref),
    };

    let payload = build_paynow_payload(&opts).expect("long dirty inputs should sanitize cleanly");
    assert!(
        payload.contains("5914Kopi  O-1.5_SG"),
        "expected trimmed sanitized merchant name in {payload}"
    );
    assert!(
        payload.contains("62290125INV_2027-01.ALPHA.BETA.GA"),
        "expected 25-byte sanitized reference in {payload}"
    );

    // Also confirm Copy on PayNowError works ergonomically
    let err = PayNowError::InvalidAmount;
    let err_copy = err;
    assert_eq!(err, err_copy);
}

#[test]
fn expiry_without_amount_uses_dynamic_initiation_method_12() {
    let proxy = PayNowProxy::parse("+6591234567").expect("valid mobile");
    let payload = build_paynow_payload(&PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: None,
        editable: true,
        expiry_sgt: Some("20301231"),
        merchant_name: None,
        reference: None,
    })
    .expect("payload with expiry");
    assert!(
        payload.starts_with("000201010212"),
        "expected dynamic initiation 010212 when expiry is set: {payload}"
    );
}
