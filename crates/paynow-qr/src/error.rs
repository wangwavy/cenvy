use std::fmt;

/// Errors returned by PayNow proxy, payload, and QR rendering operations.
///
/// Error messages intentionally never echo raw proxy identifiers or user inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayNowError {
    InvalidProxy,
    InvalidAmount,
    InvalidExpiryDate,
    PayloadTooLong,
    EmptyQrInput,
    InvalidPngOptions,
}

impl fmt::Display for PayNowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidProxy => {
                "invalid PayNow proxy (expected Singapore mobile number or ACRA UEN)"
            }
            Self::InvalidAmount => "invalid PayNow transaction amount",
            Self::InvalidExpiryDate => "invalid PayNow expiry date",
            Self::PayloadTooLong => "PayNow payload exceeds maximum length",
            Self::EmptyQrInput => "QR input payload cannot be empty",
            Self::InvalidPngOptions => "invalid PNG rendering options",
        };
        f.write_str(message)
    }
}

impl std::error::Error for PayNowError {}
