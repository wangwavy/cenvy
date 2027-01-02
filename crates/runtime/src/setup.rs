//! `cenvy setup`: asks for the bot's token, makes the keys, and writes them to `.env`.

use std::io::{BufRead, ErrorKind, Write};
use std::path::Path;

use crate::config::generate_random_secrets;
use crate::error::RuntimeError;

/// Tries before giving up on a token that Telegram refuses.
const MAX_TOKEN_TRIES: usize = 3;

/// Writes a new `.env` at `env_path`, and never touches one that is there already.
///
/// `check` asks Telegram what the bot with a token is called. `db_path` is where the database will
/// be. If one exists, a new key could not read its PayNow details.
pub async fn run_setup<R, W, C>(
    env_path: &Path,
    db_path: &Path,
    input: &mut R,
    output: &mut W,
    check: C,
) -> Result<(), RuntimeError>
where
    R: BufRead,
    W: Write,
    C: AsyncFn(&str) -> Result<String, RuntimeError>,
{
    let env_name = env_path.display();
    if std::fs::read_to_string(env_path).is_ok_and(|text| text.contains("REPLACE_WITH_")) {
        return Err(RuntimeError::Config(format!(
            "{env_name} is a copy of the example that isn't filled in. Delete it, then run `cenvy setup` again"
        )));
    }
    if env_path.exists() {
        return Err(RuntimeError::Config(format!(
            "{env_name} exists already, so nothing was changed. Start the bot with `cenvy poll`"
        )));
    }
    if db_path.exists() {
        return Err(RuntimeError::Config(format!(
            "{} is here, but its .env is not. Only the key in that file can read the saved PayNow details, so bring it back, or move the database away to start fresh",
            db_path.display()
        )));
    }

    say(
        output,
        "Open @BotFather in Telegram, send /newbot, and follow its questions.",
    )?;
    let (token, username) = ask_for_token(input, output, check).await?;

    let secrets = generate_random_secrets()?;
    if let Some(ref name) = username
        && !crate::telegram_setup::is_valid_bot_username(name)
    {
        return Err(RuntimeError::Io(
            "Telegram returned an invalid bot username".to_owned(),
        ));
    }
    let username_line = username
        .as_ref()
        .map_or_else(String::new, |name| format!("BOT_USERNAME={name}\n"));
    let content = format!(
        "# Made by `cenvy setup`. Keep a copy somewhere safe, and never share it.\n\
         TELEGRAM_BOT_TOKEN={token}\n\
         {username_line}\
         # Encrypts saved PayNow details. Without it they can't be read again.\n\
         PROXY_ENCRYPTION_KEY_B64={}\n\
         # Only `cenvy serve` needs this one.\n\
         TELEGRAM_WEBHOOK_SECRET={}\n",
        secrets.proxy_encryption_key_b64, secrets.webhook_secret_hex,
    );
    write_private_file(env_path, &content)
        .map_err(|err| RuntimeError::Io(format!("could not write {env_name}: {err}")))?;

    say(output, &format!("\nSaved {env_name}. Keep a copy of it."))?;
    say(output, "Start the bot with: cenvy poll")?;
    if let Some(name) = username {
        say(
            output,
            &format!("Then open https://t.me/{name} and tap Start."),
        )?;
    }
    Ok(())
}

/// Asks until Telegram accepts a token. Returns it with the bot's name, which is missing if
/// Telegram could not be reached.
async fn ask_for_token<R, W, C>(
    input: &mut R,
    output: &mut W,
    check: C,
) -> Result<(String, Option<String>), RuntimeError>
where
    R: BufRead,
    W: Write,
    C: AsyncFn(&str) -> Result<String, RuntimeError>,
{
    let mut refused = 0;
    say(output, "Paste the token it gives you:")?;
    while refused < MAX_TOKEN_TRIES {
        let mut line = String::new();
        let read = input
            .read_line(&mut line)
            .map_err(|err| RuntimeError::Io(format!("could not read the token: {err}")))?;
        if read == 0 {
            break;
        }
        // The whole message from BotFather may have been pasted, line by line.
        let Some(token) = find_token(&line) else {
            if !line.trim().is_empty() {
                say(
                    output,
                    "No token in that line. It is a number, a colon, and 35 letters or digits:",
                )?;
            }
            continue;
        };
        match check(token).await {
            Ok(name) => return Ok((token.to_owned(), Some(name))),
            Err(RuntimeError::Config(_)) => {
                refused += 1;
                if refused < MAX_TOKEN_TRIES {
                    say(output, "Telegram refused that token. Paste it again:")?;
                } else {
                    say(output, "Telegram refused that token.")?;
                }
            }
            Err(err) => {
                say(
                    output,
                    &format!(
                        "Telegram could not be reached, so the token is saved unchecked. ({err})"
                    ),
                )?;
                return Ok((token.to_owned(), None));
            }
        }
    }
    Err(RuntimeError::Config(
        "no working token, so nothing was saved. Run `cenvy setup` again when you have one"
            .to_owned(),
    ))
}

/// Finds a bot token among the words of a line.
fn find_token(line: &str) -> Option<&str> {
    let is_secret_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    line.split(|c: char| c != ':' && !is_secret_char(c))
        .find(|word| {
            word.split_once(':').is_some_and(|(id, secret)| {
                let is_id = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
                is_id && secret.len() >= 30 && secret.chars().all(is_secret_char)
            })
        })
}

fn say<W: Write>(output: &mut W, text: &str) -> Result<(), RuntimeError> {
    writeln!(output, "{text}")
        .and_then(|()| output.flush())
        .map_err(|err| RuntimeError::Io(format!("could not write to the terminal: {err}")))
}

/// Creates a file that only its owner can read, where the system has such permissions. Fails if
/// the file exists.
fn write_private_file(path: &Path, content: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    let written = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err() {
        // Half a file would only stop the next try.
        drop(file);
        if let Err(err) = std::fs::remove_file(path)
            && err.kind() != ErrorKind::NotFound
        {
            return Err(err);
        }
    }
    written
}
