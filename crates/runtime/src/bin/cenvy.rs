#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use runtime::{
    DEFAULT_DB_PATH, RuntimeConfig, RuntimeError, build_native_app_with_client,
    check_webhook_secret, default_bot_commands, generate_bank_test_qrs, generate_random_secrets,
    load_env_file_if_present, log, parse_env_str, register_bot_commands, register_webhook,
    require_secret, resolve_bot_username, run_polling_loop, run_setup,
    start_native_server_with_client, telegram_api_url, validate_telegram_api_url,
    wait_for_bot_username,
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
  cenvy setup [--env <path>]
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
        "setup" => run_setup_command(rest),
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

fn run_setup_command(args: &[String]) -> Result<(), RuntimeError> {
    let mut env_path = PathBuf::from(DEFAULT_ENV_PATH);
    let mut i = 0;
    while i < args.len() {
        let Some(val) = take_flag_value(args, &mut i, "--env")? else {
            return Err(RuntimeError::Config(
                "unknown argument for setup (expected optional --env <path>)".to_owned(),
            ));
        };
        env_path = PathBuf::from(val);
    }
    let no_file = BTreeMap::new();
    let lookup = |key: &str| lookup_env(&no_file, key);
    let db_path = lookup("CENVY_DB_PATH").unwrap_or_else(|| DEFAULT_DB_PATH.to_owned());
    let api_url = telegram_api_url(lookup);
    validate_telegram_api_url(&api_url)?;
    run_async(async move {
        let check = async |token: &str| {
            let api = ReqwestTelegramClient::with_base_url(token, &api_url);
            resolve_bot_username(&api, None).await
        };
        let mut input = std::io::stdin().lock();
        let mut output = std::io::stdout();
        run_setup(
            &env_path,
            Path::new(&db_path),
            &mut input,
            &mut output,
            check,
        )
        .await
    })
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
    let mut config = load_runtime_config(env_path.as_deref(), false)?;
    check_webhook_secret(&config.webhook_secret)?;
    run_async(async move {
        let mut signals = ShutdownSignals::listen()?;
        let mut handle = tokio::select! {
            signal = signals.next() => return signal,
            handle = async {
                let (bot_username, api) = find_bot_username(&mut config).await?;
                let handle = start_native_server_with_client(&config, api, cron_secs).await?;
                log(format_args!(
                    "serving on http://{} (db={}, bot=@{bot_username}, cron={cron_secs}s)",
                    handle.local_addr,
                    full_path(&config.db_path)
                ));
                Ok::<_, RuntimeError>(handle)
            } => handle?,
        };
        let (signal_result, server_result) = tokio::select! {
            signal_result = signals.next() => {
                signals.exit_on_next();
                (signal_result, handle.shutdown().await)
            }
            server_result = handle.wait() => (Ok(()), server_result),
        };
        signal_result?;
        server_result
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
    let mut config = load_runtime_config(env_path.as_deref(), true)?;
    run_async(async move {
        let mut signals = ShutdownSignals::listen()?;
        let app = tokio::select! {
            signal = signals.next() => return signal,
            app = async {
                let (bot_username, api) = find_bot_username(&mut config).await?;
                let app = build_native_app_with_client(&config, api).await?;
                if let Err(err) = register_bot_commands(app.api()).await {
                    log(format_args!("warning: failed to register bot commands: {err}"));
                }
                log(format_args!(
                    "polling started (db={}, bot=@{bot_username}, timeout={timeout_secs}s, cron={cron_secs}s)",
                    full_path(&config.db_path)
                ));
                Ok::<_, RuntimeError>(app)
            } => app?,
        };

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let mut poll_task =
            tokio::spawn(run_polling_loop(app, timeout_secs, cron_secs, shutdown_rx));
        let (signal_result, poll_result) = tokio::select! {
            signal_result = signals.next() => {
                signals.exit_on_next();
                let _ = shutdown_tx.send(());
                (signal_result, poll_task.await)
            }
            poll_result = &mut poll_task => (Ok(()), poll_result),
        };
        signal_result?;
        poll_result.map_err(|err| RuntimeError::Io(format!("polling task join failed: {err}")))?
    })
}

/// Where a file is, however its path was written.
fn full_path(path: &str) -> String {
    let full = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
    full.display().to_string()
}

/// Settles what the bot is called before anything starts that builds links with it.
async fn find_bot_username(
    config: &mut RuntimeConfig,
) -> Result<(String, ReqwestTelegramClient), RuntimeError> {
    if config.db_path != ":memory:" && !Path::new(&config.db_path).exists() {
        // Somebody who starts it in another folder would wonder where their plans went.
        log(format_args!(
            "no database yet, starting a new one at {}",
            full_path(&config.db_path)
        ));
    }
    let api = ReqwestTelegramClient::with_base_url(&config.bot_token, &config.telegram_api_url);
    let bot_username = wait_for_bot_username(&api, config.bot_username.as_deref()).await?;
    config.bot_username = Some(bot_username.clone());
    Ok((bot_username, api))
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
    let lookup = |key: &str| lookup_env(&file_env, key);
    let bot_token = require_secret(&lookup, "TELEGRAM_BOT_TOKEN")?;
    let webhook_secret = require_secret(&lookup, "TELEGRAM_WEBHOOK_SECRET")?;
    let api_url = telegram_api_url(lookup);
    validate_telegram_api_url(&api_url)?;
    let api = ReqwestTelegramClient::with_base_url(bot_token, api_url);

    run_async(async move {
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
    let lookup = |key: &str| lookup_env(&file_env, key);
    let bot_token = require_secret(&lookup, "TELEGRAM_BOT_TOKEN")?;
    let api_url = telegram_api_url(lookup);
    validate_telegram_api_url(&api_url)?;
    let api = ReqwestTelegramClient::with_base_url(bot_token, api_url);
    run_async(async move {
        register_bot_commands(&api).await?;
        let count = default_bot_commands().as_array().map_or(0, Vec::len);
        println!("Registered {count} bot commands with Telegram.");
        Ok(())
    })
}

/// Ctrl+C and, on Unix, SIGTERM.
struct ShutdownSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    close: tokio::signal::windows::CtrlClose,
}

impl ShutdownSignals {
    /// Starts listening. From here on a signal no longer ends the process by itself.
    fn listen() -> Result<Self, RuntimeError> {
        let failed =
            |err| RuntimeError::Io(format!("failed to listen for shutdown signals: {err}"));
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt()).map_err(failed)?,
                terminate: signal(SignalKind::terminate()).map_err(failed)?,
            })
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{ctrl_c, ctrl_close};
            Ok(Self {
                interrupt: ctrl_c().map_err(failed)?,
                close: ctrl_close().map_err(failed)?,
            })
        }
    }

    async fn next(&mut self) -> Result<(), RuntimeError> {
        #[cfg(unix)]
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
        #[cfg(windows)]
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.close.recv() => {}
        }
        log("shutting down...");
        Ok(())
    }

    /// Lets a second signal end the process at once, for when shutting down takes too long.
    fn exit_on_next(mut self) {
        tokio::spawn(async move {
            let _ = self.next().await;
            std::process::exit(130);
        });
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

/// Looks a setting up in the environment, then in the file. An empty variable counts as not set.
fn lookup_env(file_env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| file_env.get(key).cloned())
}

fn load_runtime_config(
    env_path: Option<&Path>,
    is_polling: bool,
) -> Result<RuntimeConfig, RuntimeError> {
    let file_env = load_env_map(env_path)?;
    let has_token = lookup_env(&file_env, "TELEGRAM_BOT_TOKEN").is_some();
    if env_path.is_none() && !has_token && !Path::new(DEFAULT_ENV_PATH).exists() {
        let here = std::env::current_dir().unwrap_or_default();
        return Err(RuntimeError::Config(format!(
            "there is no .env in {}. Run `cenvy setup` to make one, or start cenvy in the folder that has it",
            here.display()
        )));
    }
    RuntimeConfig::from_lookup(|key| {
        if is_polling && key == "TELEGRAM_WEBHOOK_SECRET" {
            return Some(POLLING_UNUSED_SECRET.to_owned());
        }
        lookup_env(&file_env, key)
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
