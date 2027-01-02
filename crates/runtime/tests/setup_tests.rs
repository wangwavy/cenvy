//! `cenvy setup`, without a terminal and without Telegram.

use std::path::{Path, PathBuf};
use std::process::Command;

use runtime::{RuntimeConfig, RuntimeError, load_env_file_if_present, run_setup};

const TOKEN: &str = "123456:ABCdefGHIjklMNOpqrSTUvwxYZ_0123456789";

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("cenvy-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("folder");
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn set_up(
    folder: &Folder,
    typed: &str,
    check: impl AsyncFn(&str) -> Result<String, RuntimeError>,
) -> (Result<(), RuntimeError>, String) {
    let mut output = Vec::new();
    let result = run_setup(
        &folder.file(".env"),
        &folder.file("cenvy.db"),
        &mut typed.as_bytes(),
        &mut output,
        check,
    )
    .await;
    (result, String::from_utf8(output).expect("text"))
}

fn config_of(env_path: &Path) -> RuntimeConfig {
    let entries = load_env_file_if_present(env_path).expect("env file");
    let lookup = |key: &str| {
        let found = entries.iter().find(|(name, _)| name == key);
        found.map(|(_, value)| value.clone())
    };
    RuntimeConfig::from_lookup(lookup).expect("a config the bot can start with")
}

async fn accept(_: &str) -> Result<String, RuntimeError> {
    Ok("MyBot".to_owned())
}

#[tokio::test]
async fn one_answer_is_enough_to_start_the_bot() {
    let folder = Folder::new("one-answer");
    let (result, said) = set_up(&folder, &format!("  {TOKEN}\r\n"), accept).await;
    result.expect("set up");
    let config = config_of(&folder.file(".env"));
    assert_eq!(config.bot_token, TOKEN);
    assert_eq!(config.bot_username.as_deref(), Some("MyBot"));
    assert_eq!(config.webhook_secret.len(), 64);
    assert!(said.contains("cenvy poll") && said.contains("https://t.me/MyBot"));
    assert!(!said.contains(TOKEN), "the token is not repeated: {said}");
}

#[tokio::test]
async fn a_wrong_token_is_asked_for_again_and_never_saved() {
    let folder = Folder::new("wrong-token");
    let refuse = async |_: &str| Err(RuntimeError::Config("refused".to_owned()));
    let (result, said) = set_up(&folder, &format!("hello\n{TOKEN}\n{TOKEN}\n"), refuse).await;
    assert!(result.is_err());
    assert!(said.contains("No token in that line") && said.contains("refused that token"));
    assert!(!folder.file(".env").exists());

    let (result, _) = set_up(&folder, "", accept).await;
    assert!(result.is_err(), "no input at all");
    assert!(!folder.file(".env").exists());
}

#[tokio::test]
async fn the_whole_message_from_botfather_can_be_pasted() {
    let folder = Folder::new("whole-message");
    let pasted = format!(
        "Done! Congratulations on your new bot.\n\nUse this token to access the HTTP API:\n\
         `{TOKEN}`\nKeep your token secure.\n"
    );
    set_up(&folder, &pasted, accept).await.0.expect("set up");
    assert_eq!(config_of(&folder.file(".env")).bot_token, TOKEN);
}

#[tokio::test]
async fn a_copied_example_is_pointed_out() {
    let folder = Folder::new("example");
    let example = include_str!("../../../.env.example");
    std::fs::write(folder.file(".env"), example).expect("env");
    let (result, _) = set_up(&folder, &format!("{TOKEN}\n"), accept).await;
    let problem = result.expect_err("not filled in").to_string();
    assert!(problem.contains("copy of the example"), "{problem}");
}

#[tokio::test]
async fn setup_works_without_a_connection() {
    let folder = Folder::new("offline");
    let offline = async |_: &str| Err(RuntimeError::Io("no connection".to_owned()));
    let (result, said) = set_up(&folder, &format!("{TOKEN}\n"), offline).await;
    result.expect("set up");
    assert!(said.contains("saved unchecked"), "{said}");
    assert_eq!(config_of(&folder.file(".env")).bot_username, None);
}

#[tokio::test]
async fn an_existing_key_or_database_is_never_replaced() {
    let folder = Folder::new("existing");
    std::fs::write(folder.file(".env"), "TELEGRAM_BOT_TOKEN=mine").expect("env");
    let (result, _) = set_up(&folder, &format!("{TOKEN}\n"), accept).await;
    assert!(result.is_err());
    let kept = std::fs::read_to_string(folder.file(".env")).expect("env");
    assert_eq!(kept, "TELEGRAM_BOT_TOKEN=mine");

    std::fs::remove_file(folder.file(".env")).expect("remove");
    std::fs::write(folder.file("cenvy.db"), "data").expect("db");
    let (result, _) = set_up(&folder, &format!("{TOKEN}\n"), accept).await;
    let problem = result.expect_err("the old key is needed").to_string();
    assert!(problem.contains("PayNow"), "{problem}");
    assert!(!folder.file(".env").exists());
}

#[test]
fn starting_in_the_wrong_folder_says_so() {
    let folder = Folder::new("wrong-folder");
    let run = Command::new(env!("CARGO_BIN_EXE_cenvy"))
        .arg("poll")
        .current_dir(&folder.0)
        .env_remove("TELEGRAM_BOT_TOKEN")
        .output()
        .expect("run");
    let said = String::from_utf8_lossy(&run.stderr).into_owned();
    assert!(!run.status.success());
    assert!(
        said.contains("there is no .env in") && said.contains("cenvy setup"),
        "{said}"
    );
}
