use paynow_qr::{PayNowError, PayNowProxy, ProxyKind};

#[test]
fn parses_valid_mobile_variants_and_masks() {
    let cases = [
        ("9123 4567", "+6591234567", "+65 **** 4567"),
        ("65-8123-4567", "+6581234567", "+65 **** 4567"),
        ("+65 98765432", "+6598765432", "+65 **** 5432"),
        ("  +65-8000-0001  ", "+6580000001", "+65 **** 0001"),
        ("81234567", "+6581234567", "+65 **** 4567"),
        ("6591234567", "+6591234567", "+65 **** 4567"),
        ("(65) 9123.4567", "+6591234567", "+65 **** 4567"),
        ("0065 9123 4567", "+6591234567", "+65 **** 4567"),
        // As copied from a contact card and from a web page.
        (
            "\u{202A}+65\u{A0}9123\u{A0}4567\u{202C}",
            "+6591234567",
            "+65 **** 4567",
        ),
        ("9123\u{2011}4567\u{200B}", "+6591234567", "+65 **** 4567"),
    ];

    for (raw, expected_norm, expected_mask) in cases {
        let proxy = PayNowProxy::parse(raw).expect("valid mobile should parse");
        assert_eq!(proxy.kind(), ProxyKind::Mobile);
        assert_eq!(proxy.value(), expected_norm);
        assert_eq!(proxy.mask(), expected_mask);
    }
}

#[test]
fn parses_valid_uen_variants_and_masks() {
    let cases = [
        ("12345678a", "12345678A", "*****678A"),
        ("  12345678A01 ", "12345678A01", "*******8A01"),
        ("201912345a", "201912345A", "******345A"),
        ("199912345Z", "199912345Z", "******345Z"),
        ("t08ll1234a001", "T08LL1234A001", "*********A001"),
        ("S12AB3456C", "S12AB3456C", "******456C"),
        ("r99zz0000x1a", "R99ZZ0000X1A", "********0X1A"),
    ];

    for (raw, expected_norm, expected_mask) in cases {
        let proxy = PayNowProxy::parse(raw).expect("valid UEN should parse");
        assert_eq!(proxy.kind(), ProxyKind::Uen);
        assert_eq!(proxy.value(), expected_norm);
        assert_eq!(proxy.mask(), expected_mask);
    }
}

#[test]
fn rejects_invalid_proxies_without_leaking_input() {
    let invalid = [
        "61234567",
        "+6571234567",
        "9123456",
        "912345678",
        "+14155551234",
        "",
        "   ",
        "189912345A",
        "210012345A",
        "12345678A1234", // 4-char suffix (>3)
        "1234-5678A",    // hyphens not stripped from UEN
        "A08LL1234A",    // invalid prefix for other entity
        "T08LL1234A00!", // invalid suffix char
        "9123\u{00E9}567",
    ];

    for raw in invalid {
        let err = PayNowProxy::parse(raw).expect_err("invalid proxy must fail");
        assert_eq!(err, PayNowError::InvalidProxy);

        let display = err.to_string();
        let debug = format!("{err:?}");
        if !raw.trim().is_empty() {
            assert!(
                !display.contains(raw.trim()),
                "Display leaked raw input for {raw:?}: {display}"
            );
            assert!(
                !debug.contains(raw.trim()),
                "Debug leaked raw input for {raw:?}: {debug}"
            );
        }
    }
}

#[test]
fn debug_output_masks_mobile_and_uen() {
    let mobile = PayNowProxy::parse("9123 4567").expect("valid mobile");
    let mobile_dbg = format!("{mobile:?}");
    assert!(
        !mobile_dbg.contains("9123"),
        "Debug leaked mobile prefix: {mobile_dbg}"
    );
    assert!(
        mobile_dbg.contains("4567"),
        "Debug should show masked last 4 digits: {mobile_dbg}"
    );

    let uen = PayNowProxy::parse("201912345A").expect("valid UEN");
    let uen_dbg = format!("{uen:?}");
    assert!(
        !uen_dbg.contains("201912"),
        "Debug leaked UEN prefix: {uen_dbg}"
    );
    assert!(
        uen_dbg.contains("345A"),
        "Debug should show masked last 4 chars: {uen_dbg}"
    );
}

#[test]
fn error_implements_std_error_and_generic_display() {
    let errors = [
        PayNowError::InvalidProxy,
        PayNowError::InvalidAmount,
        PayNowError::InvalidExpiryDate,
        PayNowError::PayloadTooLong,
        PayNowError::EmptyQrInput,
        PayNowError::InvalidPngOptions,
    ];
    for err in errors {
        let _: &dyn std::error::Error = &err;
        assert!(!err.to_string().is_empty());
    }
}
