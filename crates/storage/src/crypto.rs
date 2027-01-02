use std::fmt;

use aes_gcm::aead::{Aead, OsRng, Payload};
use aes_gcm::{AeadCore, Aes256Gcm, KeyInit, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use zeroize::Zeroizing;

use crate::StorageError;

const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const GCM_TAG_LEN: usize = 16;

/// AES-256-GCM cipher for encrypting PayNow proxies bound to a specific chat ID via AAD.
#[derive(Clone)]
pub struct ProxyCipher {
    cipher: Aes256Gcm,
}

impl fmt::Debug for ProxyCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProxyCipher(<redacted>)")
    }
}

impl ProxyCipher {
    /// Constructs a [`ProxyCipher`] from a standard base64-encoded 32-byte key.
    pub fn from_base64_key(key_b64: &str) -> Result<Self, StorageError> {
        let decoded = Zeroizing::new(STANDARD.decode(key_b64).map_err(|_| StorageError::Crypto)?);
        let raw = Zeroizing::new(
            <[u8; KEY_LEN]>::try_from(decoded.as_slice()).map_err(|_| StorageError::Crypto)?,
        );
        Ok(Self::from_raw_key(&raw))
    }

    /// Constructs a [`ProxyCipher`] directly from a 32-byte key.
    pub fn from_raw_key(key: &[u8; KEY_LEN]) -> Self {
        Self {
            cipher: Aes256Gcm::new(key.into()),
        }
    }

    /// Encrypts `plaintext_proxy` with a fresh random 12-byte nonce and `chat:{chat_id}` AAD.
    ///
    /// Returns `base64(nonce[12] || ciphertext_with_tag)`.
    pub fn encrypt(&self, plaintext_proxy: &str, chat_id: &str) -> Result<String, StorageError> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let aad = chat_aad(chat_id);
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext_proxy.as_bytes(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| StorageError::Crypto)?;

        let mut packed = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        packed.extend_from_slice(nonce.as_slice());
        packed.extend_from_slice(&ciphertext);
        Ok(STANDARD.encode(packed))
    }

    /// Decrypts a payload produced by [`ProxyCipher::encrypt`] under the matching `chat_id`.
    pub fn decrypt(&self, encoded: &str, chat_id: &str) -> Result<String, StorageError> {
        let plaintext = self.decrypt_zeroizing(encoded, chat_id)?;
        Ok((*plaintext).clone())
    }

    /// Decrypts into a [`Zeroizing<String>`] without an intermediate unzeroized heap copy.
    pub(crate) fn decrypt_zeroizing(
        &self,
        encoded: &str,
        chat_id: &str,
    ) -> Result<Zeroizing<String>, StorageError> {
        let plaintext = self.decrypt_bytes(encoded, chat_id)?;
        let s = String::from_utf8(plaintext.to_vec()).map_err(|_| StorageError::Crypto)?;
        Ok(Zeroizing::new(s))
    }

    /// Authenticates and validates UTF-8 of `encoded` without leaving a plaintext `String` on heap.
    pub(crate) fn verify_ciphertext(
        &self,
        encoded: &str,
        chat_id: &str,
    ) -> Result<(), StorageError> {
        let plaintext = self.decrypt_bytes(encoded, chat_id)?;
        std::str::from_utf8(&plaintext).map_err(|_| StorageError::Crypto)?;
        Ok(())
    }

    fn decrypt_bytes(
        &self,
        encoded: &str,
        chat_id: &str,
    ) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        let decoded = STANDARD.decode(encoded).map_err(|_| StorageError::Crypto)?;
        if decoded.len() < NONCE_LEN + GCM_TAG_LEN {
            return Err(StorageError::Crypto);
        }

        let (nonce_bytes, ciphertext) = decoded.split_at(NONCE_LEN);
        let nonce = Nonce::from_slice(nonce_bytes);
        let aad = chat_aad(chat_id);
        let plaintext = self
            .cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| StorageError::Crypto)?;
        Ok(Zeroizing::new(plaintext))
    }
}

fn chat_aad(chat_id: &str) -> String {
    format!("chat:{chat_id}")
}
