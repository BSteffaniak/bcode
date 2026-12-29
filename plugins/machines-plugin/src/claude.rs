//! How Claude Code signs in on a machine: the user's subscription, the broker, or neither.
use crate::{
    credentials::{self, Slot},
    providers::Provider,
    put::Put,
    setup::{login, remote},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bcode_claude_code::parse_setup_token as parse_token;
use bcode_machine_models::Machine;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{fmt::Write as _, io::Write as _, path::PathBuf};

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
    let put = Put::on(provider, machine)?;
    let mut noted = Noted::read(provider, machine).await?;
    let settings = noted.settings.clone().unwrap_or_default();
    if put.is_some()
        && !any
        && let Some(own) = token_in(&settings)?
        && !credentials::is_from_here(Slot::Claude, &own)?
    {
        return Ok(());
    }
    if let Some(put) = &put {
        let me = &put.here.id;
        if *sign_in == SignIn::None && !any && noted.has(me) {
            noted.take_out(me)?;
        } else if let Some(new) = updated(&settings, sign_in)? {
            noted.put(me, Some(new));
        } else {
            return Ok(());
        }
        return noted.write(put, provider, machine).await;
    }
    let Some(settings) = updated(&settings, sign_in)? else {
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
    let told = output.rsplit_once(MARK).and_then(|(before, noted)| {
        let (_, found) = before.rsplit_once(OWN)?;
        Some((found, noted))
    });
    let (found, noted) = told.ok_or("unexpected output from the machine")?;
    let mut noted = Noted::told(noted)?;
    // One of its own may be under what came from here since.
    if let Some(put) = Put::on(provider, machine)? {
        noted.take_out(&put.here.id)?;
    }
    let settings = noted.settings.unwrap_or_default();
    if !found.trim().is_empty() || names_own(&settings)? {
        return Ok(true);
    }
    token_in(&settings)?.map_or(Ok(false), |token| {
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
/// these with what is noted of them. No other secret is printed.
fn own_command() -> String {
    // What Bcode put into the environment is not the computer's own.
    let variables = [&KEYS[..], &[TOKEN]].concat().join(" ");
    let look = format!(
        r#"echo '{OWN}'
ours="$HOME/.config/bcode/machine/environment"
tr -d '\n' 2>/dev/null <"${{file%/*}}/.credentials.json" |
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
    shell(&format!("{{ {look}}} 2>/dev/null; {}", read_noted()))
}

/// Take what this computer put into Claude Code's settings out again, on a computer that keeps a
/// record. What was there before comes back. Returns whether there was anything.
///
/// # Errors
/// When the settings there cannot be read any more, so that they stay as they are.
pub async fn undo(put: &Put, provider: &Provider<'_>, machine: &Machine) -> Result<bool, String> {
    let mut noted = Noted::read(provider, machine).await?;
    if !noted.has(&put.here.id) {
        return Ok(false);
    }
    noted.take_out(&put.here.id)?;
    noted.write(put, provider, machine).await?;
    Ok(true)
}

/// Take a sign-in away that nobody noted, once the user said that it came from here.
pub async fn forget_older(
    put: &Put,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(), String> {
    let mut noted = Noted::read(provider, machine).await?;
    let settings = noted.settings.clone().unwrap_or_default();
    if let Some(new) = updated(&settings, &SignIn::None)? {
        noted.settings = Some(new).filter(|new| new.trim() != "{}");
        noted.write(put, provider, machine).await?;
    }
    Ok(())
}

/// Note that Bcode there is about to have Claude Code ask the broker.
pub async fn before_connecting(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let Some(put) = Put::on(provider, machine)? else {
        return Ok(());
    };
    let mut noted = Noted::read(provider, machine).await?;
    noted.put(&put.here.id, None);
    noted.write(&put, provider, machine).await
}

/// Note what it wrote.
pub async fn after_connecting(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let Some(put) = Put::on(provider, machine)? else {
        return Ok(());
    };
    let mut noted = Noted::read(provider, machine).await?;
    let now = noted.settings.clone();
    if let Some(layer) = noted.layers.last_mut().filter(|it| it.who == put.here.id) {
        layer.put = now;
        noted.tidy();
        noted.write(&put, provider, machine).await?;
    }
    Ok(())
}

/// Prints the settings and what is noted of them, for [`Noted::told`].
fn read_noted() -> String {
    format!(
        "echo '{MARK}'; for one in \"$file\" \"$HOME/.config/bcode/machine/put/claude.json\"; do \
         if [ -e \"$one\" ]; then echo \"+$(base64 <\"$one\" | tr -d '\\n')\"; else echo -; fi; done"
    )
}

/// What one computer put into the settings of another one's Claude Code.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Layer {
    who: String,
    /// All of the settings as they were before, if there were any.
    before: Option<String>,
    /// All of them as they were then. Absent while Bcode there writes them, to ask the broker.
    put: Option<String>,
}

/// Claude Code's settings on a machine, with what is noted of them where there is a record.
#[derive(Debug, Default)]
struct Noted {
    settings: Option<String>,
    /// The last one is the one in use.
    layers: Vec<Layer>,
}

impl Noted {
    async fn read(provider: &Provider<'_>, machine: &Machine) -> Result<Self, String> {
        let command = shell(&read_noted());
        let output = remote(provider, machine, &login(&command), &[]).await?;
        let (_, told) = (output.rsplit_once(MARK)).ok_or("unexpected output from the machine")?;
        Self::told(told)
    }

    /// The same from what the machine printed.
    fn told(told: &str) -> Result<Self, String> {
        let unexpected = || "unexpected output from the machine".to_owned();
        let mut files = told
            .trim()
            .lines()
            .map(|line| match line.strip_prefix('+') {
                Some(text) => {
                    let text = STANDARD.decode(text.trim()).map_err(|_| unexpected())?;
                    String::from_utf8(text)
                        .map(Some)
                        .map_err(|_| INVALID.to_owned())
                }
                None => Ok(None),
            });
        let settings = files.next().ok_or_else(unexpected)??;
        let layers = files.next().ok_or_else(unexpected)??;
        let layers = layers.map_or_else(|| Ok(Vec::new()), |text| serde_json::from_str(&text));
        Ok(Self {
            settings,
            layers: layers
                .map_err(|_| "the record of Claude Code's settings is damaged".to_owned())?,
        })
    }

    /// The record first, so that it never misses anything.
    async fn write(
        &self,
        put: &Put,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<(), String> {
        let layers = serde_json::to_string(&self.layers).map_err(|error| error.to_string())?;
        let mut script = format!(
            "{}{FILE}\nprintf %s '{}' | base64 -d >\"$P/claude.new\"\nmv \"$P/claude.new\" \"$P/claude.json\"\n",
            put.begins(),
            STANDARD.encode(layers)
        );
        match &self.settings {
            Some(settings) => {
                let _ = write!(
                    script,
                    "parents \"$file\"\n[ ! -e \"$file\" ] || cp -p \"$file\" \"$file.new\"\n\
                     printf %s '{}' | base64 -d >\"$file.new\"\n\
                     if [ -L \"$file\" ]; then cat \"$file.new\" >\"$file\"; rm -f \"$file.new\"; \
                     else mv \"$file.new\" \"$file\"; fi\n",
                    STANDARD.encode(settings)
                );
            }
            None => script.push_str("rm -f \"$file\"\n"),
        }
        // On standard input, where no other user of that computer can see it.
        remote(provider, machine, &login("sh -s"), script.as_bytes())
            .await
            .map(drop)
    }

    fn has(&self, who: &str) -> bool {
        self.layers.iter().any(|layer| layer.who == who)
    }

    /// Have the settings be these, or whatever Bcode there writes next, as put by this computer. What
    /// their owner changed meanwhile is theirs.
    fn put(&mut self, who: &str, new: Option<String>) {
        let now = self.settings.clone();
        if let Some(mine) = self.layers.last_mut().filter(|layer| layer.who == who) {
            if now != mine.put {
                let own = now.as_deref().map(|now| mine.undone(now));
                if let Some(Ok(own)) = own {
                    mine.before = own;
                }
            }
            mine.put.clone_from(&new);
        } else {
            self.splice(who);
            self.layers.push(Layer {
                who: who.to_owned(),
                before: now,
                put: new.clone(),
            });
        }
        if new.is_some() {
            self.settings = new;
            self.tidy();
        }
    }

    /// Forget the only layer when it changed nothing.
    fn tidy(&mut self) {
        if let [one] = &self.layers[..]
            && one.put.is_some()
            && one.put == one.before
        {
            self.layers.clear();
        }
    }

    /// Take out a layer that is not the last: the next one came in its place.
    fn splice(&mut self, who: &str) {
        let Some(at) = self.layers.iter().position(|layer| layer.who == who) else {
            return;
        };
        let mine = self.layers.remove(at);
        if let Some(next) = self.layers.get_mut(at)
            && let Some(Ok(before)) = next.before.as_deref().map(|before| mine.undone(before))
        {
            next.before = before;
        }
    }

    fn take_out(&mut self, who: &str) -> Result<(), String> {
        if let Some(mine) = self.layers.last().filter(|layer| layer.who == who) {
            if let Some(now) = &self.settings {
                self.settings = mine.undone(now)?;
            }
            self.layers.pop();
        } else {
            self.splice(who);
        }
        Ok(())
    }
}

impl Layer {
    /// These settings without what this layer put in them. All else in them is their owner's.
    fn undone(&self, settings: &str) -> Result<Option<String>, String> {
        if self.put.as_deref() == Some(settings) {
            return Ok(self.before.clone());
        }
        let mut now = parsed(settings)?;
        let before = parsed(self.before.as_deref().unwrap_or_default())?;
        let put = self.put.as_deref().map(parsed).transpose()?;
        let is_brokered = is_brokered(&now);
        for (table, name) in [
            (None, "apiKeyHelper"),
            (Some("env"), "ANTHROPIC_BASE_URL"),
            (Some("env"), TOKEN),
        ] {
            let of = |all: &Map<String, Value>| {
                let from = table.map_or_else(|| all.get(name), |table| all.get(table)?.get(name));
                from.cloned()
            };
            let is_ours = put.as_ref().map_or(is_brokered && name != TOKEN, |put| {
                of(put) == of(&now) && of(put) != of(&before)
            });
            if !is_ours {
                continue;
            }
            let inner = match table {
                Some(table) => {
                    let inner = now.entry(table).or_insert_with(|| Map::new().into());
                    inner.as_object_mut().ok_or(INVALID)?
                }
                None => &mut now,
            };
            match of(&before) {
                Some(value) => drop(inner.insert(name.to_owned(), value)),
                None => drop(inner.remove(name)),
            }
        }
        if !before.contains_key("env") && now.get("env") == Some(&Map::new().into()) {
            now.remove("env");
        }
        if now.is_empty() && self.before.is_none() {
            return Ok(None);
        }
        serde_json::to_string_pretty(&now)
            .map(Some)
            .map_err(|error| error.to_string())
    }
}

pub fn read_command() -> String {
    shell(READ)
}

fn write_command() -> String {
    shell(
        "umask 077 && mkdir -p \"${file%/*}\" && cat >\"$file.new\" && mv \"$file.new\" \"$file\"",
    )
}

/// Where Claude Code has its settings.
const FILE: &str = "file=\"${CLAUDE_CONFIG_DIR:-$HOME/.claude}/settings.json\"";
const INVALID: &str = "Claude Code's settings on the machine are not valid";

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
    serde_json::from_str(settings).map_err(|_| INVALID.to_owned())
}

/// Whether the program that gives a key is that of the broker, which Bcode put there.
fn is_brokered(settings: &Map<String, Value>) -> bool {
    let helper = settings.get("apiKeyHelper").and_then(Value::as_str);
    helper.is_some_and(|helper| helper.contains("'auth-broker' 'token'"))
}

fn shell(script: &str) -> String {
    let script = format!("{FILE}; {script}");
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
        Some(_) => return Err(INVALID.to_owned()),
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
    fn a_layer_takes_out_only_what_it_put_there() {
        let own = json!({"model": "opus", "env": {"CLAUDE_CODE_OAUTH_TOKEN": "its own"}});
        let ours = json!({"model": "opus", "env": {"CLAUDE_CODE_OAUTH_TOKEN": "ours"}});
        let layer = |before: Option<&Value>, put: Option<&Value>| Layer {
            who: "me".to_owned(),
            before: before.map(Value::to_string),
            put: put.map(Value::to_string),
        };
        let undone = |layer: &Layer, now: &Value| {
            let undone = layer.undone(&now.to_string()).expect("settings");
            undone.map(|text| serde_json::from_str::<Value>(&text).expect("JSON"))
        };
        let replaced = layer(Some(&own), Some(&ours));
        assert_eq!(undone(&replaced, &ours), Some(own.clone()));
        assert_eq!(undone(&layer(None, Some(&ours)), &ours), None);
        // What the owner changed since is theirs, and the rest still goes.
        let mut now = ours;
        now["model"] = json!("haiku");
        let mut expected = own.clone();
        expected["model"] = json!("haiku");
        assert_eq!(undone(&replaced, &now), Some(expected));
        now["env"][TOKEN] = json!("another");
        assert_eq!(undone(&replaced, &now), Some(now.clone()));
        // Bcode there was cut off, so nobody noted what it wrote.
        let cut_off = layer(Some(&own), None);
        let mut now = own.clone();
        now["apiKeyHelper"] = json!("'bcode' 'auth-broker' 'token' '--device' 'x'");
        now["env"]["ANTHROPIC_BASE_URL"] = json!("https://broker");
        assert_eq!(undone(&cut_off, &now), Some(own.clone()));
        now["env"][TOKEN] = json!("another");
        let mut expected = own.clone();
        expected["env"][TOKEN] = json!("another");
        assert_eq!(undone(&cut_off, &now), Some(expected));
        assert_eq!(undone(&cut_off, &own), Some(own));
        assert!(replaced.undone("{").is_err());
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
