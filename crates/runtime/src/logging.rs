//! Messages from a bot that runs for months.

use std::fmt::Display;
use std::io::Write as _;

/// Writes a line to the log. When nobody can read the log any more, because its terminal closed or
/// the disk is full, the line is dropped. `eprintln!` would panic, and take the bot with it.
pub fn log(message: impl Display) {
    let _ = writeln!(std::io::stderr(), "[cenvy] {message}");
}
