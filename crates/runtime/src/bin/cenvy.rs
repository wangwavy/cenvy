#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use runtime::{
    RuntimeConfig, RuntimeError, build_native_app, default_bot_commands, generate_bank_test_qrs,
    generate_random_secrets, load_env_file_if_present, parse_env_str, register_bot_commands,
    register_webhook, run_polling_loop, start_native_server,
};
use telegram_bot::ReqwestTelegramClient;
use tokio::sync::oneshot;

const DEFAULT_ENV_PATH: &str = ".env";
const DEFAULT_CRON_SECS: u64 = 900;
const DEFAULT_POLL_TIMEOUT_SECS: u32 = 30;
const DEFAULT_TEST_QR_DIR: &str = "./tmp-test-qrs";
const POLLING_UNUSED_SECRET: &str = "polling-mode-unused";

const USAGE: &str = "\
cenvy - Singapore PayNow Telegram split-bill bot

USAGE:
  cenvy serve [--env <path>] [--cron-secs <u64>]
  cenvy poll [--env <path>] [--timeout <u32>] [--cron-secs <u64>]
  cenvy set-webhook <https-url> [--env <path>]
  cenvy set-commands [--env <path>]
  cenvy generate-test-qrs --mobile <+65xxxxxxxx> [--out <dir>]
  cenvy keygen
  cenvy --help | help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), RuntimeError> {
    let Some((command, rest)) = args.split_first() else {
        eprint!("{USAGE}");
        return Err(RuntimeError::Config("missing subcommand".to_owned()));
    };

    match command.as_str() {
        "--help" | "-h" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        "keygen" => {
            if !rest.is_empty() {
                return Err(RuntimeError::Config(
                    "keygen does not accept arguments".to_owned(),
                ));
            }
            let secrets = generate_random_secrets()?;
            println!(
                "PROXY_ENCRYPTION_KEY_B64={}",
                secrets.proxy_encryption_key_b64
            );
            println!("TELEGRAM_WEBHOOK_SECRET={}", secrets.webhook_secret_hex);
            Ok(())
        }
        "generate-test-qrs" => run_generate_test_qrs(rest),
        "serve" => run_serve(rest),
        "poll" => run_poll(rest),
        "set-webhook" => run_set_webhook(rest),
        "set-commands" => run_set_commands(rest),
        other => Err(RuntimeError::Config(format!(
            "unknown subcommand '{other}' (run `cenvy --help` for usage)"
        ))),
    }
}

fn run_generate_test_qrs(args: &[String]) -> Result<(), RuntimeError> {
    let mut mobile: Option<String> = None;
    let mut out_dir = PathBuf::from(DEFAULT_TEST_QR_DIR);
    let mut i = 0;

    while i < args.len() {
        if let Some(val) = take_flag_value(args, &mut i, "--mobile")? {
            mobile = Some(val);
        } else if let Some(val) = take_flag_value(args, &mut i, "--out")? {
            out_dir = PathBuf::from(val);
        } else {
            return Err(RuntimeError::Config(
                "unexpected argument for generate-test-qrs (expected --mobile <+65xxxxxxxx> and optional --out <dir>)"
                    .to_owned(),
            ));
        }
    }

    let mobile = mobile.ok_or_else(|| {
        RuntimeError::Config("missing required flag --mobile <+65xxxxxxxx>".to_owned())
    })?;
    let report = generate_bank_test_qrs(&mobile, &out_dir)?;

    println!("Generated 4 PayNow test QR PNGs for {}", report.proxy_mask);
    println!("Output directory: {}", report.out_dir.display());
    for artifact in &report.artifacts {
        println!(
            "  - {} ({}, {} bytes, QR v{}, CRC {})",
            artifact.filename,
            artifact.description,
            artifact.png_bytes_len,
            artifact.qr_version,
            artifact.payload_crc
        );
    }
    println!("\n{}", report.checklist);
    Ok(())
}

fn run_serve(args: &[String]) -> Result<(), RuntimeError> {
    let mut env_path: Option<PathBuf> = None;
    let mut cron_secs = DEFAULT_CRON_SECS;
    let mut i = 0;

    while i < args.len() {
        if let Some(val) = take_flag_value(args, &mut i, "--env")? {
            env_path = Some(PathBuf::from(val));
        } else if let Some(val) = take_flag_value(args, &mut i, "--cron-secs")? {
            cron_secs = parse_u64(&val, "--cron-secs")?;
        } else {
            return Err(RuntimeError::Config(
                "unknown argument for serve (expected optional --env <path> and --cron-secs <0|>=10>)"
                    .to_owned(),
            ));
        }
    }

    validate_cron_secs(cron_secs)?;
    let config = load_runtime_config(env_path.as_deref(), false)?;
    run_async(async move {
        let handle = start_native_server(&config, cron_secs).await?;
        println!(
            "[cenvy] serving on http://{} (db={}, bot=@{}, cron={}s)",
            handle.local_addr, config.db_path, config.bot_username, cron_secs
        );
        let signal_result = wait_for_shutdown_signal().await;
        if signal_result.is_ok() {
            println!("[cenvy] shutting down...");
        }
        let shutdown_result = handle.shutdown().await;
        signal_result?;
        shutdown_result
    })
}

fn run_poll(args: &[String]) -> Result<(), RuntimeError> {
    let mut env_path: Option<PathBuf> = None;
    let mut timeout_secs = DEFAULT_POLL_TIMEOUT_SECS;
    let mut cron_secs = DEFAULT_CRON_SECS;
    let mut i = 0;

    while i < args.len() {
        if let Some(val) = take_flag_value(args, &mut i, "--env")? {
            env_path = Some(PathBuf::from(val));
        } else if let Some(val) = take_flag_value(args, &mut i, "--timeout")? {
            timeout_secs = parse_u32(&val, "--timeout")?;
        } else if let Some(val) = take_flag_value(args, &mut i, "--cron-secs")? {
            cron_secs = parse_u64(&val, "--cron-secs")?;
        } else {
            return Err(RuntimeError::Config(
                "unknown argument for poll (expected optional --env <path>, --timeout <1..=50>, and --cron-secs <0|>=10>)"
                    .to_owned(),
            ));
        }
    }

    if !(1..=50).contains(&timeout_secs) {
        return Err(RuntimeError::Config(
            "invalid --timeout value: expected integer in 1..=50".to_owned(),
        ));
    }
    validate_cron_secs(cron_secs)?;
    let config = load_runtime_config(env_path.as_deref(), true)?;
    run_async(async move {
        let app = build_native_app(&config).await?;

        if let Err(err) = register_bot_commands(app.api()).await {
            eprintln!("[cenvy] warning: failed to register bot commands: {err}");
        }

        println!(
            "[cenvy] polling started (db={}, bot=@{}, timeout={}s, cron={}s)",
            config.db_path, config.bot_username, timeout_secs, cron_secs
        );

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let mut poll_task =
            tokio::spawn(run_polling_loop(app, timeout_secs, cron_secs, shutdown_rx));

        let result = tokio::select! {
            signal_result = wait_for_shutdown_signal() => {
                if signal_result.is_ok() {
                    println!("[cenvy] shutting down...");
                }
                let _ = shutdown_tx.send(());
                let poll_res = poll_task
                    .await
                    .map_err(|err| RuntimeError::Io(format!("polling task join failed: {err}")));
                signal_result?;
                poll_res
            }
            poll_result = &mut poll_task => {
                poll_result
                    .map_err(|err| RuntimeError::Io(format!("polling task join failed: {err}")))
            }
        };
        result?
    })
}

fn run_set_webhook(args: &[String]) -> Result<(), RuntimeError> {
    let mut webhook_url: Option<String> = None;
    let mut env_path: Option<PathBuf> = None;
    let mut i = 0;

    while i < args.len() {
        if let Some(val) = take_flag_value(args, &mut i, "--env")? {
            env_path = Some(PathBuf::from(val));
        } else if args[i].starts_with("--") {
            return Err(RuntimeError::Config(
                "unknown flag for set-webhook (expected <https-url> and optional --env <path>)"
                    .to_owned(),
            ));
        } else if webhook_url.is_none() {
            webhook_url = Some(args[i].clone());
            i += 1;
        } else {
            return Err(RuntimeError::Config(
                "unexpected extra argument for set-webhook (expected <https-url> and optional --env <path>)"
                    .to_owned(),
            ));
        }
    }

    let webhook_url = webhook_url.ok_or_else(|| {
        RuntimeError::Config("missing required argument <https-url> for set-webhook".to_owned())
    })?;
    let file_env = load_env_map(env_path.as_deref())?;
    let bot_token = require_env_var(&file_env, "TELEGRAM_BOT_TOKEN")?;
    let webhook_secret = require_env_var(&file_env, "TELEGRAM_WEBHOOK_SECRET")?;

    run_async(async move {
        let api = ReqwestTelegramClient::new(bot_token);
        register_webhook(&api, &webhook_url, &webhook_secret).await?;
        println!("Registered Telegram webhook at {}", webhook_url.trim());
        Ok(())
    })
}

fn run_set_commands(args: &[String]) -> Result<(), RuntimeError> {
    let mut env_path: Option<PathBuf> = None;
    let mut i = 0;

    while i < args.len() {
        if let Some(val) = take_flag_value(args, &mut i, "--env")? {
            env_path = Some(PathBuf::from(val));
        } else {
            return Err(RuntimeError::Config(
                "unknown argument for set-commands (expected optional --env <path>)".to_owned(),
            ));
        }
    }

    let file_env = load_env_map(env_path.as_deref())?;
    let bot_token = require_env_var(&file_env, "TELEGRAM_BOT_TOKEN")?;
    run_async(async move {
        let api = ReqwestTelegramClient::new(bot_token);
        register_bot_commands(&api).await?;
        let count = default_bot_commands().as_array().map_or(0, Vec::len);
        println!("Registered {count} bot commands with Telegram.");
        Ok(())
    })
}

async fn wait_for_shutdown_signal() -> Result<(), RuntimeError> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut terminate = signal(SignalKind::terminate())
            .map_err(|err| RuntimeError::Io(format!("failed to listen for SIGTERM: {err}")))?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                res.map_err(|err| RuntimeError::Io(format!("failed to listen for Ctrl+C: {err}")))
            }
            _ = terminate.recv() => Ok(()),
        }
    }

    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .map_err(|err| RuntimeError::Io(format!("failed to listen for Ctrl+C: {err}")))
    }
}

fn load_env_map(env_path: Option<&Path>) -> Result<BTreeMap<String, String>, RuntimeError> {
    let entries = match env_path {
        Some(path) => {
            let content = std::fs::read_to_string(path).map_err(|err| {
                RuntimeError::Io(format!("failed to read env file {}: {err}", path.display()))
            })?;
            parse_env_str(&content)
        }
        None => load_env_file_if_present(Path::new(DEFAULT_ENV_PATH))?,
    };
    Ok(entries.into_iter().collect())
}

fn lookup_env(file_env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .or_else(|| file_env.get(key).cloned())
}

fn require_env_var(file_env: &BTreeMap<String, String>, key: &str) -> Result<String, RuntimeError> {
    lookup_env(file_env, key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RuntimeError::Config(format!("missing or empty required env var {key}")))
}

fn load_runtime_config(
    env_path: Option<&Path>,
    allow_missing_webhook_secret: bool,
) -> Result<RuntimeConfig, RuntimeError> {
    let file_env = load_env_map(env_path)?;

    RuntimeConfig::from_lookup(|key| {
        let value = lookup_env(&file_env, key);
        if allow_missing_webhook_secret && key == "TELEGRAM_WEBHOOK_SECRET" {
            value
                .filter(|v| !v.trim().is_empty())
                .or_else(|| Some(POLLING_UNUSED_SECRET.to_owned()))
        } else {
            value
        }
    })
}

fn run_async<F>(future: F) -> Result<(), RuntimeError>
where
    F: Future<Output = Result<(), RuntimeError>>,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| RuntimeError::Io(format!("failed to initialize async runtime: {err}")))?;
    runtime.block_on(future)
}

fn take_flag_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<Option<String>, RuntimeError> {
    let current = &args[*index];
    if current == flag {
        let Some(next) = args.get(*index + 1) else {
            return Err(RuntimeError::Config(format!("missing value for {flag}")));
        };
        *index += 2;
        return Ok(Some(next.clone()));
    }

    if let Some(rest) = current.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
        *index += 1;
        return Ok(Some(rest.to_owned()));
    }

    Ok(None)
}

fn validate_cron_secs(cron_secs: u64) -> Result<(), RuntimeError> {
    if cron_secs != 0 && cron_secs < 10 {
        return Err(RuntimeError::Config(
            "invalid --cron-secs value: expected 0 (disabled) or >= 10".to_owned(),
        ));
    }
    Ok(())
}

fn parse_u64(raw: &str, flag: &str) -> Result<u64, RuntimeError> {
    raw.parse::<u64>()
        .map_err(|_| RuntimeError::Config(format!("invalid integer value for {flag}")))
}

fn parse_u32(raw: &str, flag: &str) -> Result<u32, RuntimeError> {
    raw.parse::<u32>()
        .map_err(|_| RuntimeError::Config(format!("invalid integer value for {flag}")))
}
