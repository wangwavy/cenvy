use std::fmt;

/// Errors returned by deterministic ledger and calendar operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerError {
    InvalidDate,
    InvalidAnchorDay,
    InvalidAmount,
    InvalidMember,
    InvalidParticipants,
    DuplicatePendingClaim,
    ClaimNotPending,
    Unauthorized,
    ArithmeticOverflow,
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidDate => "invalid civil date (expected YYYY-MM-DD in 1970..=9999)",
            Self::InvalidAnchorDay => "invalid anchor day (expected 1..=31)",
            Self::InvalidAmount => "invalid monetary amount",
            Self::InvalidMember => "invalid member user ID",
            Self::InvalidParticipants => "invalid participant set",
            Self::DuplicatePendingClaim => "duplicate pending claim",
            Self::ClaimNotPending => "claim is not in pending state",
            Self::Unauthorized => "unauthorized ledger operation",
            Self::ArithmeticOverflow => "integer arithmetic overflow",
        };
        f.write_str(message)
    }
}

impl std::error::Error for LedgerError {}
