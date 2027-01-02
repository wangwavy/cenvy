use std::error::Error;
use std::fmt;

use storage::StorageError;
use telegram_bot::BotError;

/// Unified error type returned by runtime configuration, security, and orchestration operations.
#[derive(Debug)]
pub enum RuntimeError {
    Config(String),
    Storage(StorageError),
    /// The database failed before any work on an update began, so it can safely come again.
    NotStarted(StorageError),
    Bot(BotError),
    Io(String),
    Random(String),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::Storage(err) | Self::NotStarted(err) => write!(f, "storage error: {err}"),
            Self::Bot(err) => write!(f, "bot error: {err}"),
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
            Self::Random(msg) => write!(f, "randomness error: {msg}"),
        }
    }
}

impl Error for RuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage(err) | Self::NotStarted(err) => Some(err),
            Self::Bot(err) => Some(err),
            Self::Config(_) | Self::Io(_) | Self::Random(_) => None,
        }
    }
}

impl From<StorageError> for RuntimeError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl From<BotError> for RuntimeError {
    fn from(err: BotError) -> Self {
        Self::Bot(err)
    }
}
