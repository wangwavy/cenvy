use std::io::ErrorKind;
use std::path::Path;

use crate::error::RuntimeError;

/// Parses `.env`-formatted text into `(key, value)` pairs without mutating the process environment.
///
/// Trims each line, skips blank lines and `#` comments, strips an optional `export ` prefix,
/// splits on the first `=`, trims keys and values, and unquotes matching `'...'` or `"..."` values.
/// Inside double quotes, `\n`, `\"`, and `\\` escapes are decoded. A `#` after a space starts a
/// comment, unless it is inside quotes.
pub fn parse_env_str(content: &str) -> Vec<(String, String)> {
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut entries = Vec::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let without_export = match trimmed.strip_prefix("export") {
            Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
            _ => trimmed,
        };

        let Some((raw_key, raw_value)) = without_export.split_once('=') else {
            continue;
        };

        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }

        let value = unquote_env_value(strip_comment(raw_value));
        entries.push((key.to_owned(), value));
    }

    entries
}

/// Reads and parses a `.env` file if it exists, returning an empty `Vec` when not found.
///
/// Does not mutate the process environment (Rust 2024 forbids safe `std::env::set_var`).
pub fn load_env_file_if_present(path: &Path) -> Result<Vec<(String, String)>, RuntimeError> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(parse_env_str(&content)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(RuntimeError::Io(format!(
            "failed to read env file {}: {err}",
            path.display()
        ))),
    }
}

/// Trims a value and cuts a comment off its end.
fn strip_comment(raw: &str) -> &str {
    let value = raw.trim();
    if value.starts_with('#') && raw.starts_with(char::is_whitespace) {
        return "";
    }
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
    let value_end = match quote {
        // Comments can only begin after the closing quote. If unclosed, keep the whole value.
        Some(quote) => {
            let mut escaped = false;
            let Some((at, _)) = value.char_indices().skip(1).find(|&(_, c)| {
                let closes = c == quote && !escaped;
                escaped = c == '\\' && !escaped && quote == '"';
                closes
            }) else {
                return value;
            };
            at
        }
        None => 0,
    };
    let is_comment = |at: usize| value[..at].ends_with(char::is_whitespace);
    value[value_end..]
        .match_indices('#')
        .map(|(at, _)| value_end + at)
        .find(|&at| is_comment(at))
        .map_or(value, |at| value[..at].trim_end())
}

fn unquote_env_value(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return value[1..value.len() - 1].to_owned();
    }

    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }

    value.to_owned()
}
