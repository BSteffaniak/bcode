//! How Claude Code signs in on a machine: the user's subscription, the broker, or neither.
use crate::{
    credentials::{self, Slot},
    providers::Provider,
    setup::{login, remote},
};
use bcode_claude_code::parse_setup_token as parse_token;
use bcode_machine_models::Machine;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{io::Write as _, path::PathBuf};

const TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// Separates the settings from what a login shell prints first.
pub const MARK: &str = "--- claude settings ---";
/// Prints that and the settings.
const READ: &str = "echo '--- claude settings ---'; if [ -e \"$file\" ]; then cat \"$file\"; fi";
/// Comes before what Claude Code has of its own.
const OWN: &str = "--- claude sign-ins ---";
/// What it signs in with before it looks for a token.
const KEYS: [&str; 2] = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];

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
pub fn token_file() -> PathBuf {
    directory().join("claude-token")
}

/// Where the credentials for machines are saved.
#[cfg(not(test))]
pub fn directory() -> PathBuf {
    bcode_config::default_config_dir()
}

/// Tests leave the user's own alone.
#[cfg(test)]
pub fn directory() -> PathBuf {
    crate::record::directory().with_file_name("config")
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

pub fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    bcode_confined_fs::create_private_dir_all(directory)?;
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
    apply_over(provider, machine, sign_in, true).await
}

/// The same for a machine that may be a computer which the user already had. Without `any`, a token
/// that it did not get from here stays there, and nothing takes its place.
pub async fn apply_over(
    provider: &Provider<'_>,
    machine: &Machine,
    sign_in: &SignIn,
    any: bool,
) -> Result<(), String> {
    let output = remote(provider, machine, &login(&read_command()), &[]).await?;
    let Some((_, settings)) = output.rsplit_once(MARK) else {
        return Err("unexpected output from the machine".to_owned());
    };
    if provider.info.existing
        && !any
        && let Some(own) = token_in(settings)?
        && !credentials::is_from_here(Slot::Claude, &own)?
    {
        return Ok(());
    }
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

/// Whether Claude Code signs in with something of its own there: what `/login` keeps, or a token, a key
/// or a program that gives one, which Bcode did not put there. A sign-in from here would go over it.
///
/// # Errors
/// When the machine does not tell.
pub async fn has_own(provider: &Provider<'_>, machine: &Machine) -> Result<bool, String> {
    let output = remote(provider, machine, &login(&own_command()), &[]).await?;
    let told = output.rsplit_once(MARK).and_then(|(before, settings)| {
        let (_, found) = before.rsplit_once(OWN)?;
        Some((found, settings))
    });
    let (found, settings) = told.ok_or("unexpected output from the machine")?;
    if !found.trim().is_empty() || names_own(settings)? {
        return Ok(true);
    }
    token_in(settings)?.map_or(Ok(false), |token| {
        credentials::is_from_here(Slot::Claude, &token).map(|is_from_here| !is_from_here)
    })
}

/// Whether Claude Code's settings name a key, or a program that gives one, which is not the broker's.
fn names_own(settings: &str) -> Result<bool, String> {
    let settings = parsed(settings)?;
    let has = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .is_some_and(|it| !it.is_empty())
    };
    let variables = settings.get("env");
    let names_key = (KEYS.iter()).any(|name| has(variables.and_then(|all| all.get(name))));
    Ok(names_key || (has(settings.get("apiKeyHelper")) && !is_brokered(&settings)))
}

/// Print a line for each sign-in of its own that Claude Code has there beside its settings, and then
/// these. No secret is printed that is not in the settings.
fn own_command() -> String {
    // What Bcode put into the environment is not the computer's own.
    let variables = [&KEYS[..], &[TOKEN]].concat().join(" ");
    let look = format!(
        r#"echo '{OWN}'
ours="$HOME/.config/bcode/machine/environment"
tr -d '
' 2>/dev/null <"${{file%/*}}/.credentials.json" |
    grep -q '"claudeAiOauth" *: *{{[^}}]*"accessToken" *: *"[^"]' && echo login
grep -q '"primaryApiKey" *: *"[^"]' "${{CLAUDE_CONFIG_DIR:-$HOME}}/.claude.json" 2>/dev/null && echo key
for name in {variables}; do
    eval "value=\${{$name:-}}"
    [ -z "$value" ] || grep -q "^export $name=" "$ours" 2>/dev/null || echo "$name"
done
if [ "$(uname)" = Darwin ]; then
    of=""
    [ -z "${{CLAUDE_CONFIG_DIR:-}}" ] ||
        of="-$(printf %s "$CLAUDE_CONFIG_DIR" | shasum -a 256 | cut -c1-8)"
    for name in "Claude Code-credentials$of" "Claude Code$of"; do
        security find-generic-password -s "$name" >/dev/null 2>&1 && echo keychain
    done
fi
"#
    );
    shell(&format!("{{ {look}}} 2>/dev/null; {READ}"))
}

pub fn read_command() -> String {
    shell(READ)
}

fn write_command() -> String {
    shell(
        "umask 077 && mkdir -p \"${file%/*}\" && cat >\"$file.new\" && mv \"$file.new\" \"$file\"",
    )
}

/// The token in Claude Code's settings.
pub fn token_in(settings: &str) -> Result<Option<String>, String> {
    let settings = parsed(settings)?;
    let token = settings.get("env").and_then(|all| all.get(TOKEN));
    Ok(token.and_then(Value::as_str).map(str::to_owned))
}

fn parsed(settings: &str) -> Result<Map<String, Value>, String> {
    if settings.trim().is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_str(settings)
        .map_err(|_| "Claude Code's settings on the machine are not valid".to_owned())
}

/// Whether the program that gives a key is that of the broker, which Bcode put there.
fn is_brokered(settings: &Map<String, Value>) -> bool {
    let helper = settings.get("apiKeyHelper").and_then(Value::as_str);
    helper.is_some_and(|helper| helper.contains("'auth-broker' 'token'"))
}

fn shell(script: &str) -> String {
    let script = format!("file=\"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/settings.json\"; {script}");
    format!("sh -c {}", crate::setup::quote(&script))
}

/// The settings with this sign-in and none of the others made here, or nothing when they are
/// right already.
fn updated(settings: &str, sign_in: &SignIn) -> Result<Option<String>, String> {
    let before = parsed(settings)?;
    let mut after = before.clone();
    let mut variables = match after.remove("env") {
        None => Map::new(),
        Some(Value::Object(variables)) => variables,
        Some(_) => return Err("Claude Code's settings on the machine are not valid".to_owned()),
    };
    variables.remove(TOKEN);
    // A key helper outranks the token.
    if is_brokered(&after) && *sign_in != SignIn::Broker {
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
