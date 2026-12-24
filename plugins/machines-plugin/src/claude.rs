//! How Claude Code signs in on a machine: the user's subscription, the broker, or neither.
use crate::{
    providers::Provider,
    setup::{login, remote},
};
use bcode_machine_models::Machine;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{io::Write as _, path::PathBuf};

const TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// What `claude setup-token` prints starts with this. An API key does not.
const TOKEN_PREFIX: &str = "sk-ant-oat";
/// Shorter ones were cut off while copying.
const TOKEN_LENGTH: usize = 80;
/// Separates the settings from what a login shell prints first.
const MARK: &str = "--- claude settings ---";

/// What Claude Code uses on a machine.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeSignIn {
    /// The token saved by `bcode machine claude-token`, on your Claude subscription.
    Subscription,
    /// The broker's Claude credential.
    Broker,
    /// Nothing. Sign in on the machine.
    None,
}

/// The saved token's file. Machines get a copy; the broker never does.
fn token_file() -> PathBuf {
    bcode_config::default_config_dir().join("claude-token")
}

/// The saved token, if there is one.
pub fn saved_token() -> Result<Option<String>, String> {
    let path = token_file();
    match std::fs::read_to_string(&path) {
        Ok(text) => parse_token(&text)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

fn parse_token(text: &str) -> Result<String, String> {
    let token = text.trim();
    let whole = token.len() >= TOKEN_LENGTH
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
    if token.starts_with(TOKEN_PREFIX) && whole {
        Ok(token.to_owned())
    } else {
        Err(format!(
            "this is not a whole token from `claude setup-token`, which starts with {TOKEN_PREFIX}"
        ))
    }
}

/// Make a token with Claude Code, unless one is piped in, and save it for new machines.
pub async fn save_token() -> Result<(), String> {
    use std::io::IsTerminal as _;
    let text = if std::io::stdin().is_terminal() {
        // It signs in with the browser and prints the token. This never reads its output.
        let status = tokio::process::Command::new("claude")
            .arg("setup-token")
            .status()
            .await
            .map_err(|error| format!("could not run claude: {error}"))?;
        if !status.success() {
            return Err("claude setup-token did not finish".to_owned());
        }
        rpassword::prompt_password("Paste the token (input hidden): ")
    } else {
        std::io::read_to_string(std::io::stdin())
    }
    .map_err(|error| error.to_string())?;
    let token = parse_token(&text)?;
    let path = token_file();
    write_private(&path, &token)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    println!("New machines use your Claude subscription.");
    Ok(())
}

/// Forget the saved token. Machines that have it keep it.
pub fn forget_token() -> Result<(), String> {
    match std::fs::remove_file(token_file()) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

pub fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(directory)?;
    // Only the owner can read a named temporary file, also once it has its final name.
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(text.as_bytes())?;
    file.persist(path)?;
    Ok(())
}

/// A choice whose credential is known to exist.
#[derive(Debug, Eq, PartialEq)]
pub enum SignIn {
    Subscription(String),
    Broker,
    None,
}

/// Settle how a machine signs in. Without a choice, a saved token comes before the broker, and
/// with neither the machine's settings are left alone.
pub fn choose(
    choice: Option<ClaudeSignIn>,
    token: Option<String>,
    broker: bool,
) -> Result<Option<SignIn>, String> {
    let sign_in = match (choice, token) {
        (Some(ClaudeSignIn::None), _) => SignIn::None,
        (Some(ClaudeSignIn::Broker), _) if !broker => {
            return Err("the broker settings name no credential for Claude Code".to_owned());
        }
        (Some(ClaudeSignIn::Broker), _) => SignIn::Broker,
        (Some(ClaudeSignIn::Subscription), None) => {
            return Err(
                "no Claude subscription token is saved; run `bcode machine claude-token` first"
                    .to_owned(),
            );
        }
        (_, Some(token)) => SignIn::Subscription(token),
        (None, None) if broker => SignIn::Broker,
        (None, None) => return Ok(None),
    };
    Ok(Some(sign_in))
}

/// Put the choice in Claude Code's own settings on the machine, where it works the same whether
/// Bcode or the user starts it. A copied machine loses the sign-in it came with.
pub async fn apply(
    provider: &Provider<'_>,
    machine: &Machine,
    sign_in: &SignIn,
) -> Result<(), String> {
    let output = remote(provider, machine, &login(&read_command()), &[]).await?;
    let Some((_, settings)) = output.rsplit_once(MARK) else {
        return Err("unexpected output from the machine".to_owned());
    };
    let Some(settings) = updated(settings, sign_in)? else {
        return Ok(());
    };
    remote(
        provider,
        machine,
        &login(&write_command()),
        settings.as_bytes(),
    )
    .await
    .map(drop)
}

fn read_command() -> String {
    shell(&format!(
        "echo '{MARK}'; if [ -e \"$file\" ]; then cat \"$file\"; fi"
    ))
}

fn write_command() -> String {
    shell(
        "umask 077 && mkdir -p \"${file%/*}\" && cat >\"$file.new\" && mv \"$file.new\" \"$file\"",
    )
}

fn shell(script: &str) -> String {
    let script = format!("file=\"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/settings.json\"; {script}");
    format!("sh -c {}", crate::setup::quote(&script))
}

/// The settings with this sign-in and none of the others made here, or nothing when they are
/// right already.
fn updated(settings: &str, sign_in: &SignIn) -> Result<Option<String>, String> {
    let before: Map<String, Value> = if settings.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str(settings)
            .map_err(|_| "Claude Code's settings on the machine are not valid".to_owned())?
    };
    let mut after = before.clone();
    let mut variables = match after.remove("env") {
        None => Map::new(),
        Some(Value::Object(variables)) => variables,
        Some(_) => return Err("Claude Code's settings on the machine are not valid".to_owned()),
    };
    variables.remove(TOKEN);
    // A key helper outranks the token.
    let brokered = after
        .get("apiKeyHelper")
        .and_then(Value::as_str)
        .is_some_and(|helper| helper.contains("'auth-broker' 'token'"));
    if brokered && *sign_in != SignIn::Broker {
        after.remove("apiKeyHelper");
        variables.remove("ANTHROPIC_BASE_URL");
    }
    if let SignIn::Subscription(token) = sign_in {
        variables.insert(TOKEN.into(), token.as_str().into());
    }
    if !variables.is_empty() {
        after.insert("env".into(), variables.into());
    }
    if after == before {
        return Ok(None);
    }
    serde_json::to_string_pretty(&after)
        .map(Some)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn token() -> String {
        format!("sk-ant-oat01-{}", "a".repeat(95))
    }

    fn apply_to(settings: &Value, sign_in: &SignIn) -> Option<Value> {
        let updated = updated(&settings.to_string(), sign_in).expect("settings")?;
        Some(serde_json::from_str(&updated).expect("json"))
    }

    #[test]
    fn a_saved_token_comes_first_and_a_choice_needs_its_credential() {
        let saved = || Some(token());
        let subscription = Ok(Some(SignIn::Subscription(token())));
        assert_eq!(choose(None, saved(), true), subscription);
        assert_eq!(choose(None, None, true), Ok(Some(SignIn::Broker)));
        assert_eq!(choose(None, None, false), Ok(None));
        let broker = Some(ClaudeSignIn::Broker);
        assert_eq!(choose(broker, saved(), true), Ok(Some(SignIn::Broker)));
        assert!(choose(broker, saved(), false).is_err());
        assert!(choose(Some(ClaudeSignIn::Subscription), None, true).is_err());
        assert_eq!(
            choose(Some(ClaudeSignIn::None), saved(), true),
            Ok(Some(SignIn::None))
        );
    }

    #[test]
    fn only_whole_subscription_tokens_are_saved() {
        assert_eq!(parse_token(&format!(" {}\n", token())), Ok(token()));
        let key = format!("sk-ant-api03-{}", "a".repeat(95));
        let split = format!("{}\n{}", token(), "a".repeat(9));
        for text in ["", "sk-ant-oat01-short", &key, &split] {
            assert!(parse_token(text).is_err(), "{text}");
        }
    }

    #[test]
    fn changing_the_sign_in_leaves_the_users_settings() {
        let subscription = SignIn::Subscription(token());
        let own = json!({"model": "opus", "env": {"EDITOR": "vi"}});
        let signed_in = json!({
            "model": "opus", "env": {"EDITOR": "vi", "CLAUDE_CODE_OAUTH_TOKEN": token()}
        });
        assert_eq!(apply_to(&own, &subscription), Some(signed_in.clone()));
        assert_eq!(apply_to(&signed_in, &subscription), None);
        for other in [SignIn::None, SignIn::Broker] {
            assert_eq!(apply_to(&signed_in, &other), Some(own.clone()));
            assert_eq!(apply_to(&own, &other), None);
        }
        let brokered = json!({
            "apiKeyHelper": "'bcode' 'auth-broker' 'token' '--device' 'x'",
            "env": {"ANTHROPIC_BASE_URL": "https://broker"}
        });
        assert_eq!(apply_to(&brokered, &SignIn::Broker), None);
        assert_eq!(apply_to(&brokered, &SignIn::None), Some(json!({})));
        let helper = json!({"apiKeyHelper": "my-helper"});
        assert_eq!(apply_to(&helper, &SignIn::None), None);
        assert_eq!(updated("", &SignIn::None), Ok(None));
        assert!(updated("[]", &subscription).is_err());
        assert!(updated("{\"env\":1}", &subscription).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn settings_on_the_machine_are_read_and_replaced_privately() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().expect("home");
        let run = |command: &str, input: &str| {
            let mut child = std::process::Command::new("sh")
                .args(["-c", command])
                .env("HOME", home.path())
                .env_remove("CLAUDE_CONFIG_DIR")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("shell");
            let mut stdin = child.stdin.take().expect("input");
            stdin.write_all(input.as_bytes()).expect("write");
            drop(stdin);
            let output = child.wait_with_output().expect("wait");
            assert!(output.status.success());
            String::from_utf8(output.stdout).expect("text")
        };
        assert_eq!(run(&read_command(), "").trim(), MARK);
        run(&write_command(), "{\"a\":1}");
        assert_eq!(run(&read_command(), ""), format!("{MARK}\n{{\"a\":1}}"));
        let file = home.path().join(".claude/settings.json");
        let mode = std::fs::metadata(file).expect("file").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let saved = home.path().join("config/claude-token");
        write_private(&saved, "secret").expect("save");
        let mode = std::fs::metadata(saved)
            .expect("saved")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
