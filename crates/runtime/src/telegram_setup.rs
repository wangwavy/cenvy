//! One-time calls to Telegram: the bot's own name, its command menu, and its webhook.

use serde_json::{Value, json};
use telegram_bot::{BotError, TelegramApi, TelegramApiError};

use crate::error::RuntimeError;
use crate::logging::log;
use crate::polling::ALLOWED_UPDATES;
use crate::security::check_webhook_secret;

/// Validates a Telegram bot username (1..=64 ASCII letters, digits, or underscores).
pub(crate) fn is_valid_bot_username(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Asks Telegram for the bot's username, which every invite link is built from.
///
/// `configured` is used while Telegram cannot be reached, so the bot still starts without a
/// connection. A refused token is an error, because nothing would ever work.
pub async fn resolve_bot_username<A: TelegramApi>(
    api: &A,
    configured: Option<&str>,
) -> Result<String, RuntimeError> {
    match api.raw_call("getMe", &json!({})).await {
        Ok(me) => {
            let username = me["username"]
                .as_str()
                .filter(|name| is_valid_bot_username(name))
                .ok_or_else(|| {
                    RuntimeError::Io("Telegram returned an invalid bot username".to_owned())
                })?;
            if let Some(configured) = configured.filter(|name| !name.eq_ignore_ascii_case(username))
            {
                log(format_args!(
                    "BOT_USERNAME is {configured}, but this token belongs to @{username}. Using @{username}."
                ));
            }
            Ok(username.to_owned())
        }
        // Telegram answers 404 to a token that does not even look like one.
        Err(TelegramApiError {
            status_code: 401 | 404,
            ..
        }) => Err(RuntimeError::Config(
            "Telegram refused TELEGRAM_BOT_TOKEN. Copy it again from @BotFather.".to_owned(),
        )),
        Err(err) => match configured {
            Some(name) => {
                log(format_args!(
                    "could not ask Telegram for the bot's name, using @{name}: {err}"
                ));
                Ok(name.to_owned())
            }
            None => Err(RuntimeError::Io(format!(
                "could not ask Telegram for the bot's name. Check the connection, or set BOT_USERNAME. ({err})"
            ))),
        },
    }
}

/// Returns the commands shown in Telegram's command menu.
pub fn default_bot_commands() -> Value {
    json!([
        { "command": "start", "description": "Start Cenvy" },
        { "command": "newplan", "description": "Create a shared plan" },
        { "command": "status", "description": "View plans and balances" },
        { "command": "addmember", "description": "Add a friend to a plan (host)" },
        { "command": "credit", "description": "Log advance payment (host)" },
        { "command": "editplan", "description": "Edit, pause, or archive a plan" },
        { "command": "snooze", "description": "Pause reminders for 48h" },
        { "command": "export", "description": "Download group CSV" },
        { "command": "forget", "description": "Erase your data" },
        { "command": "cancel", "description": "Cancel current setup" },
        { "command": "help", "description": "Show commands" }
    ])
}

/// Puts the bot's commands in Telegram's command menu.
pub async fn register_bot_commands<A: TelegramApi>(api: &A) -> Result<(), RuntimeError> {
    api.raw_call(
        "setMyCommands",
        &json!({ "commands": default_bot_commands() }),
    )
    .await
    .map_err(BotError::from)?;
    Ok(())
}

/// Validates and registers the HTTPS webhook URL and secret token via `setWebhook`.
pub async fn register_webhook<A: TelegramApi>(
    api: &A,
    webhook_url: &str,
    secret_token: &str,
) -> Result<(), RuntimeError> {
    let trimmed_url = webhook_url.trim();
    let after_scheme = trimmed_url.strip_prefix("https://").unwrap_or("");
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if !trimmed_url.starts_with("https://")
        || host.is_empty()
        || authority.contains('@')
        || trimmed_url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(RuntimeError::Config(
            "webhook URL must start with https:// and include a valid host without whitespace"
                .to_owned(),
        ));
    }
    check_webhook_secret(secret_token)?;

    api.raw_call(
        "setWebhook",
        &json!({
            "url": trimmed_url,
            "secret_token": secret_token,
            "allowed_updates": ALLOWED_UPDATES
        }),
    )
    .await
    .map_err(BotError::from)?;
    Ok(())
}
