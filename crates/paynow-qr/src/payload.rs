use std::fmt::Write;

use crate::error::PayNowError;
use crate::proxy::{PayNowProxy, ProxyKind};

const MAX_FIELD_LEN: usize = 99;
const MAX_MERCHANT_OR_REF_LEN: usize = 25;
const MIN_AMOUNT_CENTS: u64 = 1;
const MAX_AMOUNT_CENTS: u64 = 99_999_999;

const CRC16_TABLE: [u16; 256] = build_crc16_table();

const fn build_crc16_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// Options for building an EMVCo Singapore PayNow QR payload string.
#[derive(Debug, Clone)]
pub struct PayNowPayloadOptions<'a> {
    pub proxy: &'a PayNowProxy,
    pub amount_cents: Option<u64>,
    pub editable: bool,
    pub expiry_sgt: Option<&'a str>,
    pub merchant_name: Option<&'a str>,
    pub reference: Option<&'a str>,
}

/// Computes CRC-16/CCITT-FALSE (poly `0x1021`, init `0xFFFF`, no reflection, no final XOR).
pub fn crc16_ccitt_false(input: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in input {
        let idx = ((crc >> 8) ^ u16::from(byte)) as usize;
        crc = (crc << 8) ^ CRC16_TABLE[idx];
    }
    crc
}

/// Formats a CRC-16 value as a zero-padded 4-character uppercase hexadecimal string.
pub fn format_crc16(crc: u16) -> String {
    format!("{crc:04X}")
}

/// Builds a complete EMVCo-compliant PayNow QR payload terminated with Tag `63` CRC-16.
pub fn build_paynow_payload(opts: &PayNowPayloadOptions<'_>) -> Result<String, PayNowError> {
    let mut payload = String::with_capacity(200);

    // 00: Payload Format Indicator, 01: Point of Initiation Method ("12" dynamic, "11" static)
    push_tlv(&mut payload, "00", "01")?;
    let initiation_method = if opts.amount_cents.is_some() {
        "12"
    } else {
        "11"
    };
    push_tlv(&mut payload, "01", initiation_method)?;

    // 26: Merchant Account Information (PayNow)
    let mai = build_paynow_mai(opts)?;
    push_tlv(&mut payload, "26", &mai)?;

    // 52: Merchant Category Code, 53: Transaction Currency (SGD = 702)
    push_tlv(&mut payload, "52", "0000")?;
    push_tlv(&mut payload, "53", "702")?;

    // 54: Transaction Amount (optional)
    if let Some(cents) = opts.amount_cents {
        if !(MIN_AMOUNT_CENTS..=MAX_AMOUNT_CENTS).contains(&cents) {
            return Err(PayNowError::InvalidAmount);
        }
        let amount = format!("{}.{:02}", cents / 100, cents % 100);
        push_tlv(&mut payload, "54", &amount)?;
    }

    // 58: Country Code
    push_tlv(&mut payload, "58", "SG")?;

    // 59: Merchant Name (default "NA")
    let merchant_name = opts
        .merchant_name
        .map(|name| sanitize_ascii(name, true, MAX_MERCHANT_OR_REF_LEN))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "NA".to_owned());
    push_tlv(&mut payload, "59", &merchant_name)?;

    // 60: Merchant City
    push_tlv(&mut payload, "60", "Singapore")?;

    // 62: Additional Data Field Template (Tag 01 Bill/Reference Number)
    if let Some(raw_ref) = opts.reference {
        let sanitized_ref = sanitize_ascii(raw_ref, false, MAX_MERCHANT_OR_REF_LEN);
        if !sanitized_ref.is_empty() {
            let mut additional = String::with_capacity(4 + sanitized_ref.len());
            push_tlv(&mut additional, "01", &sanitized_ref)?;
            push_tlv(&mut payload, "62", &additional)?;
        }
    }

    // 63: CRC-16 over everything up to and including "6304"
    payload.push_str("6304");
    let crc = crc16_ccitt_false(payload.as_bytes());
    let _ = write!(payload, "{crc:04X}");

    Ok(payload)
}

fn build_paynow_mai(opts: &PayNowPayloadOptions<'_>) -> Result<String, PayNowError> {
    let mut mai = String::with_capacity(64);
    push_tlv(&mut mai, "00", "SG.PAYNOW")?;

    let proxy_type = match opts.proxy.kind() {
        ProxyKind::Mobile => "0",
        ProxyKind::Uen => "2",
    };
    push_tlv(&mut mai, "01", proxy_type)?;
    push_tlv(&mut mai, "02", opts.proxy.value())?;

    let editable_flag = if opts.amount_cents.is_none() || opts.editable {
        "1"
    } else {
        "0"
    };
    push_tlv(&mut mai, "03", editable_flag)?;

    if let Some(expiry) = opts.expiry_sgt {
        validate_expiry_sgt(expiry)?;
        push_tlv(&mut mai, "04", expiry)?;
    }

    Ok(mai)
}

fn push_tlv(out: &mut String, tag: &str, value: &str) -> Result<(), PayNowError> {
    let len = value.len();
    if len > MAX_FIELD_LEN {
        return Err(PayNowError::PayloadTooLong);
    }
    let _ = write!(out, "{tag}{len:02}{value}");
    Ok(())
}

fn sanitize_ascii(input: &str, allow_space: bool, max_len: usize) -> String {
    let cap = max_len.min(MAX_MERCHANT_OR_REF_LEN);
    let mut buf = [0u8; MAX_MERCHANT_OR_REF_LEN];
    let mut len = 0usize;

    for b in input.bytes() {
        if len == cap {
            break;
        }
        let allowed = b.is_ascii_alphanumeric()
            || matches!(b, b'.' | b'_' | b'-')
            || (allow_space && b == b' ');
        if !allowed {
            continue;
        }
        if allow_space && len == 0 && b == b' ' {
            continue;
        }
        buf[len] = b;
        len += 1;
    }

    if allow_space {
        while len > 0 && buf[len - 1] == b' ' {
            len -= 1;
        }
    }

    std::str::from_utf8(&buf[..len])
        .map(str::to_owned)
        .unwrap_or_default()
}

fn validate_expiry_sgt(s: &str) -> Result<(), PayNowError> {
    let bytes = s.as_bytes();
    if bytes.len() != 8 || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(PayNowError::InvalidExpiryDate);
    }

    let year = parse_ascii_u32(&bytes[0..4]);
    let month = parse_ascii_u32(&bytes[4..6]);
    let day = parse_ascii_u32(&bytes[6..8]);

    if year < 1900 || !(1..=12).contains(&month) {
        return Err(PayNowError::InvalidExpiryDate);
    }

    let max_day = days_in_month(year, month);
    if !(1..=max_day).contains(&day) {
        return Err(PayNowError::InvalidExpiryDate);
    }

    Ok(())
}

fn parse_ascii_u32(bytes: &[u8]) -> u32 {
    let mut acc = 0u32;
    for &b in bytes {
        acc = acc * 10 + u32::from(b - b'0');
    }
    acc
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}
