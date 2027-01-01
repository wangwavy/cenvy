#![cfg(feature = "native-server")]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use runtime::{generate_bank_test_qrs, load_env_file_if_present, parse_env_str};
use storage::ProxyCipher;

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const EXPECTED_FILES: [&str; 4] = [
    "01-fixed-with-ref-and-expiry.png",
    "02-fixed-with-ref-no-expiry.png",
    "03-fixed-no-ref.png",
    "04-editable-static.png",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cenvy-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn parse_env_str_handles_comments_export_quotes_and_base64_equals() {
    let content = concat!(
        "\r\n",
        "   # leading comment\r\n",
        "PLAIN = value \r\n",
        "export EXPORTED=hello world\r\n",
        "export   MULTI_SPACE=ok\r\n",
        "EXPORT_KEY=keep-name\r\n",
        "SINGLE='raw\\n\"text\"\\\\here'\r\n",
        "DOUBLE=\"line1\\nline2\\\"quoted\\\\slash\"\r\n",
        "PROXY_ENCRYPTION_KEY_B64=YWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXowMTIzNDU=\r\n",
        "NO_EQUALS_LINE\r\n",
        "=empty-key\r\n",
        "EMPTY_VAL=\r\n",
    );

    let parsed = parse_env_str(content);
    assert_eq!(
        parsed,
        vec![
            ("PLAIN".to_owned(), "value".to_owned()),
            ("EXPORTED".to_owned(), "hello world".to_owned()),
            ("MULTI_SPACE".to_owned(), "ok".to_owned()),
            ("EXPORT_KEY".to_owned(), "keep-name".to_owned()),
            ("SINGLE".to_owned(), r#"raw\n"text"\\here"#.to_owned()),
            (
                "DOUBLE".to_owned(),
                "line1\nline2\"quoted\\slash".to_owned()
            ),
            (
                "PROXY_ENCRYPTION_KEY_B64".to_owned(),
                "YWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXowMTIzNDU=".to_owned()
            ),
            ("EMPTY_VAL".to_owned(), String::new()),
        ]
    );
}

#[test]
fn parse_env_str_strips_leading_utf8_bom() {
    let content = "\u{FEFF}TELEGRAM_BOT_TOKEN=123456:ABC\nBOT_USERNAME=CenvyBot\n";
    let parsed = parse_env_str(content);
    assert_eq!(
        parsed,
        vec![
            ("TELEGRAM_BOT_TOKEN".to_owned(), "123456:ABC".to_owned()),
            ("BOT_USERNAME".to_owned(), "CenvyBot".to_owned()),
        ]
    );
}

#[test]
fn load_env_file_if_present_handles_missing_and_existing_files() {
    let temp = TempDirGuard::new("env-file");
    fs::create_dir_all(temp.path()).expect("create temp dir");

    let missing = temp.path().join("does-not-exist.env");
    assert_eq!(
        load_env_file_if_present(&missing).expect("missing file returns empty"),
        Vec::new()
    );

    let env_path = temp.path().join(".env");
    fs::write(
        &env_path,
        "export BOT_USERNAME=\"CenvyBot\"\nCRON_BATCH_LIMIT=15\n",
    )
    .expect("write env file");

    assert_eq!(
        load_env_file_if_present(&env_path).expect("existing file parses"),
        vec![
            ("BOT_USERNAME".to_owned(), "CenvyBot".to_owned()),
            ("CRON_BATCH_LIMIT".to_owned(), "15".to_owned()),
        ]
    );
}

#[test]
fn generate_bank_test_qrs_writes_four_valid_pngs_and_masks_mobile() {
    let temp = TempDirGuard::new("bank-qrs");
    let report = generate_bank_test_qrs("+65 9123 4567", temp.path()).expect("generate QRs");

    assert_eq!(report.proxy_mask, "+65 **** 4567");
    assert_eq!(report.out_dir, temp.path());
    assert_eq!(report.artifacts.len(), 4);

    for (artifact, expected_name) in report.artifacts.iter().zip(EXPECTED_FILES) {
        assert_eq!(artifact.filename, expected_name);
        assert_eq!(artifact.path, temp.path().join(expected_name));
        assert!(
            (1..=10).contains(&artifact.qr_version),
            "unexpected QR version {}",
            artifact.qr_version
        );
        assert_eq!(artifact.payload_crc.len(), 4);
        assert!(
            artifact
                .payload_crc
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'A'..=b'F')),
            "CRC should be uppercase hex: {}",
            artifact.payload_crc
        );

        let bytes = fs::read(&artifact.path).expect("read generated PNG");
        assert_eq!(bytes.len(), artifact.png_bytes_len);
        assert!(
            bytes.starts_with(PNG_MAGIC),
            "{expected_name} missing PNG magic header"
        );
    }

    let unique_crcs: BTreeSet<&str> = report
        .artifacts
        .iter()
        .map(|artifact| artifact.payload_crc.as_str())
        .collect();
    assert_eq!(
        unique_crcs.len(),
        4,
        "expected 4 distinct payload_crc values: {unique_crcs:?}"
    );

    for forbidden in ["91234567", "9123", "6591234567"] {
        assert!(
            !report.proxy_mask.contains(forbidden),
            "proxy_mask leaked {forbidden}"
        );
        assert!(
            !report.checklist.contains(forbidden),
            "checklist leaked {forbidden}"
        );
    }
    for bank in ["DBS digibank", "DBS PayLah!", "OCBC Digital", "UOB TMRW"] {
        assert!(
            report.checklist.contains(bank),
            "checklist missing bank {bank}"
        );
    }
}

#[test]
fn generate_bank_test_qrs_rejects_invalid_or_non_mobile_proxies_without_leaking_input() {
    let temp = TempDirGuard::new("bank-qrs-invalid");
    for bad in ["12345", "+6561234567", "T19LL0001A", "not-a-number"] {
        let err = generate_bank_test_qrs(bad, temp.path()).expect_err("invalid input must fail");
        let msg = err.to_string();
        assert!(
            !msg.contains(bad),
            "error message should not echo raw input {bad}: {msg}"
        );
    }
}

#[test]
fn cenvy_cli_help_and_keygen_work() {
    let bin = env!("CARGO_BIN_EXE_cenvy");

    let help = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run cenvy --help");
    assert!(help.status.success(), "help failed: {:?}", help.status);
    let help_stdout = String::from_utf8(help.stdout).expect("utf8 help");
    for subcmd in [
        "serve",
        "poll",
        "set-webhook",
        "set-commands",
        "generate-test-qrs",
        "keygen",
    ] {
        assert!(
            help_stdout.contains(subcmd),
            "help output missing {subcmd}: {help_stdout}"
        );
    }

    let keygen = Command::new(bin)
        .arg("keygen")
        .output()
        .expect("run cenvy keygen");
    assert!(
        keygen.status.success(),
        "keygen failed: {:?}",
        keygen.status
    );
    let keygen_stdout = String::from_utf8(keygen.stdout).expect("utf8 keygen");
    let entries = parse_env_str(&keygen_stdout);

    let key_b64 = entries
        .iter()
        .find(|(k, _)| k == "PROXY_ENCRYPTION_KEY_B64")
        .map(|(_, v)| v.as_str())
        .expect("missing PROXY_ENCRYPTION_KEY_B64");
    ProxyCipher::from_base64_key(key_b64).expect("generated key must be valid AES-256 base64 key");

    let secret = entries
        .iter()
        .find(|(k, _)| k == "TELEGRAM_WEBHOOK_SECRET")
        .map(|(_, v)| v.as_str())
        .expect("missing TELEGRAM_WEBHOOK_SECRET");
    assert_eq!(secret.len(), 64);
    assert!(
        secret
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
        "webhook secret must be 64 lowercase hex chars"
    );

    let unknown = Command::new(bin)
        .arg("does-not-exist")
        .output()
        .expect("run unknown command");
    assert!(!unknown.status.success(), "unknown subcommand must fail");
}

#[test]
fn cenvy_cli_generate_test_qrs_writes_files_and_redacts_phone() {
    let bin = env!("CARGO_BIN_EXE_cenvy");
    let temp = TempDirGuard::new("cli-qrs");

    let output = Command::new(bin)
        .args([
            "generate-test-qrs",
            "--mobile",
            "+6591234567",
            "--out",
            &temp.path().display().to_string(),
        ])
        .output()
        .expect("run cenvy generate-test-qrs");

    assert!(
        output.status.success(),
        "generate-test-qrs failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    assert!(stdout.contains("+65 **** 4567"));
    assert!(!stdout.contains("91234567"));
    assert!(!stdout.contains("9123"));

    for expected_name in EXPECTED_FILES {
        let bytes = fs::read(temp.path().join(expected_name)).expect("read CLI-generated PNG");
        assert!(bytes.starts_with(PNG_MAGIC));
    }
}

#[test]
fn cenvy_cli_generate_test_qrs_malformed_args_never_echo_mobile() {
    let bin = env!("CARGO_BIN_EXE_cenvy");

    for args in [
        ["generate-test-qrs", "+6591234567"],
        ["generate-test-qrs", "--mobil=+6591234567"],
    ] {
        let output = Command::new(bin)
            .args(args)
            .output()
            .expect("run malformed cenvy generate-test-qrs");
        assert!(
            !output.status.success(),
            "malformed args {args:?} must fail"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        for forbidden in ["+6591234567", "91234567"] {
            assert!(
                !stdout.contains(forbidden) && !stderr.contains(forbidden),
                "malformed args {args:?} leaked {forbidden} in stdout/stderr"
            );
        }
    }
}

#[test]
fn cenvy_cli_explicit_missing_env_fails_and_minimal_commands_skip_proxy_key() {
    let bin = env!("CARGO_BIN_EXE_cenvy");
    let temp = TempDirGuard::new("cli-env-checks");
    fs::create_dir_all(temp.path()).expect("create temp dir");
    let missing_env = temp.path().join("missing.env").display().to_string();

    for args in [
        vec!["serve", "--env", missing_env.as_str()],
        vec!["poll", "--env", missing_env.as_str()],
        vec!["set-commands", "--env", missing_env.as_str()],
        vec![
            "set-webhook",
            "https://cenvy.example/webhook",
            "--env",
            missing_env.as_str(),
        ],
    ] {
        let output = Command::new(bin)
            .args(&args)
            .env_remove("TELEGRAM_BOT_TOKEN")
            .env_remove("TELEGRAM_WEBHOOK_SECRET")
            .env_remove("PROXY_ENCRYPTION_KEY_B64")
            .output()
            .expect("run cenvy with missing --env");
        assert!(!output.status.success(), "args {args:?} must fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("failed to read env file"),
            "expected missing --env IO error for {args:?}, got: {stderr}"
        );
    }

    let empty_env = temp.path().join("empty.env");
    fs::write(&empty_env, "").expect("write empty env");
    let set_commands = Command::new(bin)
        .args(["set-commands", "--env", &empty_env.display().to_string()])
        .env_remove("TELEGRAM_BOT_TOKEN")
        .env_remove("TELEGRAM_WEBHOOK_SECRET")
        .env_remove("PROXY_ENCRYPTION_KEY_B64")
        .output()
        .expect("run set-commands");
    assert!(!set_commands.status.success());
    let cmd_stderr = String::from_utf8_lossy(&set_commands.stderr);
    assert!(cmd_stderr.contains("TELEGRAM_BOT_TOKEN"));
    assert!(!cmd_stderr.contains("PROXY_ENCRYPTION_KEY_B64"));

    let token_only_env = temp.path().join("token-only.env");
    fs::write(&token_only_env, "TELEGRAM_BOT_TOKEN=123456:TEST\n").expect("write token-only env");
    let set_webhook = Command::new(bin)
        .args([
            "set-webhook",
            "https://cenvy.example/webhook",
            "--env",
            &token_only_env.display().to_string(),
        ])
        .env_remove("TELEGRAM_BOT_TOKEN")
        .env_remove("TELEGRAM_WEBHOOK_SECRET")
        .env_remove("PROXY_ENCRYPTION_KEY_B64")
        .output()
        .expect("run set-webhook");
    assert!(!set_webhook.status.success());
    let hook_stderr = String::from_utf8_lossy(&set_webhook.stderr);
    assert!(hook_stderr.contains("TELEGRAM_WEBHOOK_SECRET"));
    assert!(!hook_stderr.contains("PROXY_ENCRYPTION_KEY_B64"));
}

#[test]
fn cenvy_cli_rejects_invalid_timeout_cron_secs_and_never_echoes_unknown_args() {
    let bin = env!("CARGO_BIN_EXE_cenvy");

    let bad_timeout = Command::new(bin)
        .args(["poll", "--timeout", "99"])
        .output()
        .expect("run poll --timeout 99");
    assert!(!bad_timeout.status.success());
    assert!(String::from_utf8_lossy(&bad_timeout.stderr).contains("--timeout"));

    for subcmd in ["serve", "poll"] {
        let bad_cron = Command::new(bin)
            .args([subcmd, "--cron-secs", "5"])
            .output()
            .expect("run invalid --cron-secs");
        assert!(!bad_cron.status.success());
        assert!(String::from_utf8_lossy(&bad_cron.stderr).contains("--cron-secs"));
    }

    let secret_like = "SUPER_SECRET_PASTED_TOKEN_XYZ";
    for args in [
        vec!["serve", secret_like],
        vec!["poll", secret_like],
        vec!["set-commands", secret_like],
        vec!["set-webhook", "https://cenvy.example/webhook", secret_like],
        vec!["set-webhook", "--bad-secret-flag"],
    ] {
        let output = Command::new(bin)
            .args(&args)
            .output()
            .expect("run unknown arg");
        assert!(!output.status.success(), "args {args:?} must fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains(secret_like) && !stderr.contains("--bad-secret-flag"),
            "args {args:?} leaked unknown argument in stderr: {stderr}"
        );
    }
}

#[test]
fn wrangler_toml_stays_on_workers_free_without_secrets() {
    let wrangler_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("wrangler.toml");
    let contents = fs::read_to_string(&wrangler_path).expect("read crates/runtime/wrangler.toml");
    let lower = contents.to_ascii_lowercase();

    assert!(contents.contains("*/15 * * * *"));
    assert!(contents.contains(r#"BOT_USERNAME = "CenvyBot""#));
    assert!(contents.contains(r#"migrations_dir = "../storage/migrations""#));

    for forbidden in ["durable_objects", "queues", "workflows"] {
        assert!(
            !lower.contains(forbidden),
            "wrangler.toml must not reference {forbidden}"
        );
    }
    assert!(
        !contents.contains("TELEGRAM_BOT_TOKEN"),
        "wrangler.toml must not contain TELEGRAM_BOT_TOKEN"
    );
}
