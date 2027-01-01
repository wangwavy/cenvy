use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use storage::{ProxyCipher, StorageError};

fn sample_key() -> [u8; 32] {
    [
        0x42, 0x19, 0x7a, 0xc3, 0x05, 0x8e, 0xd1, 0x2f, 0x9b, 0x64, 0xe0, 0x33, 0x51, 0xa8, 0x17,
        0xfd, 0x0c, 0x83, 0x4e, 0xb2, 0x69, 0xda, 0x11, 0x77, 0x28, 0x9f, 0x55, 0xce, 0x04, 0xab,
        0x3d, 0xe6,
    ]
}

#[test]
fn encrypt_uses_random_iv_and_hides_raw_proxy() {
    let cipher = ProxyCipher::from_raw_key(&sample_key());
    let proxy = "+6591234567";
    let chat_id = "chat_12345";

    let ct1 = cipher
        .encrypt(proxy, chat_id)
        .expect("encryption should succeed");
    let ct2 = cipher
        .encrypt(proxy, chat_id)
        .expect("second encryption should succeed");

    assert_ne!(ct1, ct2, "random 12-byte IV must make ciphertexts distinct");
    assert!(!ct1.contains("91234567"));
    assert!(!ct2.contains("91234567"));
}

#[test]
fn decrypt_round_trip_matches_plaintext() {
    let key = sample_key();
    let key_b64 = STANDARD.encode(key);
    let cipher = ProxyCipher::from_base64_key(&key_b64).expect("valid 32-byte key");

    let proxy = "+6598765432";
    let chat_id = "-10099887766";

    let encoded = cipher
        .encrypt(proxy, chat_id)
        .expect("encryption should succeed");
    let decrypted = cipher
        .decrypt(&encoded, chat_id)
        .expect("decryption should succeed");

    assert_eq!(decrypted, proxy);
}

#[test]
fn cross_chat_aad_mismatch_fails_with_crypto_error() {
    let cipher = ProxyCipher::from_raw_key(&sample_key());
    let encoded = cipher
        .encrypt("+6591234567", "chatA")
        .expect("encryption should succeed");

    let err = cipher
        .decrypt(&encoded, "chatB")
        .expect_err("cross-chat decrypt must fail");
    assert_eq!(err, StorageError::Crypto);
}

#[test]
fn tampered_ciphertext_returns_crypto_error() {
    let cipher = ProxyCipher::from_raw_key(&sample_key());
    let encoded = cipher
        .encrypt("+6591234567", "chatA")
        .expect("encryption should succeed");

    let mut raw = STANDARD.decode(&encoded).expect("valid base64");
    let last_idx = raw.len() - 1;
    raw[last_idx] ^= 0x01;
    let tampered = STANDARD.encode(raw);

    assert_eq!(
        cipher.decrypt(&tampered, "chatA"),
        Err(StorageError::Crypto)
    );
}

#[test]
fn truncated_payload_returns_crypto_error() {
    let cipher = ProxyCipher::from_raw_key(&sample_key());
    // 12-byte nonce + 15-byte tag/ct = 27 bytes (< 28 minimum)
    let too_short = STANDARD.encode([0u8; 27]);
    assert_eq!(
        cipher.decrypt(&too_short, "chatA"),
        Err(StorageError::Crypto)
    );

    let empty = STANDARD.encode([]);
    assert_eq!(cipher.decrypt(&empty, "chatA"), Err(StorageError::Crypto));
}

#[test]
fn invalid_base64_returns_crypto_error() {
    let cipher = ProxyCipher::from_raw_key(&sample_key());
    assert_eq!(
        cipher.decrypt("not-valid-base64!!!", "chatA"),
        Err(StorageError::Crypto)
    );
}

#[test]
fn wrong_key_lengths_and_invalid_key_base64_return_crypto_error() {
    for len in [0usize, 16, 31, 33, 64] {
        let key_b64 = STANDARD.encode(vec![0x11u8; len]);
        assert_eq!(
            ProxyCipher::from_base64_key(&key_b64).err(),
            Some(StorageError::Crypto),
            "key length {len} must fail"
        );
    }

    assert_eq!(
        ProxyCipher::from_base64_key("!!!invalid-b64!!!").err(),
        Some(StorageError::Crypto)
    );
}

#[test]
fn debug_output_is_redacted_and_leaks_no_key_bytes() {
    let key = sample_key();
    let cipher = ProxyCipher::from_raw_key(&key);
    let dbg = format!("{cipher:?}");

    assert_eq!(dbg, "ProxyCipher(<redacted>)");
    let key_b64 = STANDARD.encode(key);
    let key_hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    assert!(!dbg.contains(&key_b64));
    assert!(!dbg.contains(&key_hex));
}

#[test]
fn storage_error_implements_display_and_error() {
    let cases = [
        StorageError::Crypto,
        StorageError::UniqueViolation,
        StorageError::NotFound,
        StorageError::InvalidData("bad field".to_string()),
        StorageError::Database("sqlite busy".to_string()),
    ];

    for err in &cases {
        let msg = err.to_string();
        assert!(!msg.is_empty());
        let _: &dyn std::error::Error = err;
    }
}
