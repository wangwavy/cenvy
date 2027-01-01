use std::fmt;

use crate::error::PayNowError;

/// Classification of a validated Singapore PayNow proxy identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyKind {
    Mobile,
    Uen,
}

/// A validated and normalized Singapore PayNow proxy (SG mobile or ACRA UEN).
///
/// Its [`fmt::Debug`] implementation redacts the identifier via [`PayNowProxy::mask`]
/// so raw mobile numbers and UENs are never exposed in logs or error traces.
#[derive(Clone, PartialEq, Eq)]
pub struct PayNowProxy {
    kind: ProxyKind,
    value: String,
}

impl fmt::Debug for PayNowProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PayNowProxy")
            .field("kind", &self.kind)
            .field("value", &self.mask())
            .finish()
    }
}

impl PayNowProxy {
    /// Parses and normalizes a Singapore mobile number or ACRA UEN.
    pub fn parse(input: &str) -> Result<Self, PayNowError> {
        if let Some(value) = parse_mobile(input) {
            return Ok(Self {
                kind: ProxyKind::Mobile,
                value,
            });
        }
        if let Some(value) = parse_uen(input) {
            return Ok(Self {
                kind: ProxyKind::Uen,
                value,
            });
        }
        Err(PayNowError::InvalidProxy)
    }

    /// Returns whether this proxy is a mobile number or an ACRA UEN.
    pub fn kind(&self) -> ProxyKind {
        self.kind
    }

    /// Returns the canonical normalized proxy string (`+65XXXXXXXX` or uppercased UEN).
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Returns a redacted representation suitable for display and logging.
    pub fn mask(&self) -> String {
        let len = self.value.len();
        let tail_start = len.saturating_sub(4);
        let tail = self.value.get(tail_start..).unwrap_or("");
        match self.kind {
            ProxyKind::Mobile => format!("+65 **** {tail}"),
            ProxyKind::Uen => {
                let mut masked = String::with_capacity(len);
                for _ in 0..tail_start {
                    masked.push('*');
                }
                masked.push_str(tail);
                masked
            }
        }
    }
}

fn parse_mobile(input: &str) -> Option<String> {
    let mut buf = [0u8; 11];
    let mut len = 0usize;

    for b in input.bytes() {
        if b.is_ascii_whitespace() || b == b'-' {
            continue;
        }
        if len == buf.len() {
            return None;
        }
        buf[len] = b;
        len += 1;
    }

    let stripped = &buf[..len];
    let local = match len {
        8 => stripped,
        10 if stripped.starts_with(b"65") => &stripped[2..],
        11 if stripped.starts_with(b"+65") => &stripped[3..],
        _ => return None,
    };

    if local.len() != 8
        || !matches!(local.first(), Some(b'8' | b'9'))
        || !local.iter().all(u8::is_ascii_digit)
    {
        return None;
    }

    let mut normalized = String::with_capacity(11);
    normalized.push_str("+65");
    for &b in local {
        normalized.push(b as char);
    }
    Some(normalized)
}

fn parse_uen(input: &str) -> Option<String> {
    let trimmed = input.trim_matches(|c: char| c.is_ascii_whitespace());
    let len = trimmed.len();
    if !trimmed.is_ascii() || !(9..=13).contains(&len) {
        return None;
    }

    let mut buf = [0u8; 13];
    for (dst, src) in buf.iter_mut().zip(trimmed.bytes()) {
        *dst = src.to_ascii_uppercase();
    }
    let candidate = &buf[..len];

    if !(is_business_uen(candidate)
        || is_local_company_uen(candidate)
        || is_other_entity_uen(candidate))
    {
        return None;
    }

    let mut normalized = String::with_capacity(len);
    for &b in candidate {
        normalized.push(b as char);
    }
    Some(normalized)
}

fn is_valid_uen_suffix(suffix: &[u8]) -> bool {
    suffix.len() <= 3
        && suffix
            .iter()
            .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
}

fn is_business_uen(bytes: &[u8]) -> bool {
    bytes.len() >= 9
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8].is_ascii_uppercase()
        && is_valid_uen_suffix(&bytes[9..])
}

fn is_local_company_uen(bytes: &[u8]) -> bool {
    bytes.len() >= 10
        && (bytes.starts_with(b"19") || bytes.starts_with(b"20"))
        && bytes[2..9].iter().all(u8::is_ascii_digit)
        && bytes[9].is_ascii_uppercase()
        && is_valid_uen_suffix(&bytes[10..])
}

fn is_other_entity_uen(bytes: &[u8]) -> bool {
    bytes.len() >= 10
        && matches!(bytes[0], b'T' | b'S' | b'R')
        && bytes[1..3].iter().all(u8::is_ascii_digit)
        && bytes[3..5].iter().all(u8::is_ascii_uppercase)
        && bytes[5..9].iter().all(u8::is_ascii_digit)
        && bytes[9].is_ascii_uppercase()
        && is_valid_uen_suffix(&bytes[10..])
}
