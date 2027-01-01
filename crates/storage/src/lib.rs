#![forbid(unsafe_code)]

mod crypto;
mod error;

pub use crypto::ProxyCipher;
pub use error::StorageError;
