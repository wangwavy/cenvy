use std::error::Error;
use std::fmt;

/// Errors returned by storage and proxy encryption operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    /// Symmetric encryption, decryption, key decoding, or authentication failure.
    Crypto,
    /// Uniqueness constraint violation in persistent storage.
    UniqueViolation,
    /// Requested record was not found.
    NotFound,
    /// Stored or supplied data failed validation.
    InvalidData(String),
    /// Underlying database backend failure.
    Database(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Crypto => f.write_str("cryptographic operation failed"),
            Self::UniqueViolation => f.write_str("unique constraint violated"),
            Self::NotFound => f.write_str("record not found"),
            Self::InvalidData(msg) => write!(f, "invalid data: {msg}"),
            Self::Database(msg) => write!(f, "database error: {msg}"),
        }
    }
}

impl Error for StorageError {}
