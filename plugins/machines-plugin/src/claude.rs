//! How Claude Code signs in on a machine: the user's subscription, the broker, or neither.
use crate::{
    credentials::{self, Slot},
    providers::Provider,
    put::Put,
    setup::{login, quote, remote},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bcode_claude_code::parse_setup_token as parse_token;
use bcode_machine_models::Machine;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, fmt::Write as _, io::Write as _, path::PathBuf};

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
    let Some(put) = Put::on(provider, machine)? else {
        let noted = Noted::read(provider, machine, None).await?;
        let settings = noted.settings.unwrap_or_default();
        let Some(settings) = updated(&settings, sign_in)? else {
            return Ok(());
        };
        let write = login(&write_command());
        let written = remote(provider, machine, &write, settings.as_bytes());
        return written.await.map(drop);
    };
    let me = &put.here.id;
    let mut elsewhere = None;
    for _ in 0..TRIES {
        let mut noted = Noted::read(provider, machine, None).await?;
        // Claude Code there may have looked elsewhere when it got the one before.
        let mut others = noted.all.iter().filter(|(path, _)| **path != noted.path);
        let is_elsewhere = others.any(|(_, all)| all.iter().any(|layer| layer.who == *me));
        let settings = noted.settings.clone().unwrap_or_default();
        if !any
            && let Some(own) = token_in(&settings)?
            && !credentials::is_from_here(Slot::Claude, &own)?
        {
            return Ok(());
        }
        let done = if *sign_in == SignIn::None && !any && noted.has(me) {
            noted.take_out(me)?;
            noted.write(&put, provider, machine, First::Settings).await
        } else if let Some(new) = updated(&settings, sign_in)? {
            noted.put(me, new);
            noted.write(&put, provider, machine, First::Record).await
        } else {
            Ok(true)
        };
        if done? {
            elsewhere = Some(is_elsewhere.then_some(noted.path));
            break;
        }
    }
    let Some(path) = elsewhere.ok_or(BUSY)? else {
        return Ok(());
    };
    for (kind, what) in undo_where(&put, provider, machine, |it| it != path).await? {
        if kind == "holds" {
            eprintln!("{}: {what} still holds a token from here", machine.name);
        }
    }
    Ok(())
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
/// record. What was there before comes back. Tells what became of each file, as the scripts there do.
///
/// # Errors
/// When settings there cannot be read any more, so that they stay as they are.
pub async fn undo(
    put: &Put,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Vec<(String, String)>, String> {
    undo_where(put, provider, machine, |_| true).await
}

/// The same with the files whose path is one of `these`. They are noted by it, as where Claude Code has
/// its settings may change.
async fn undo_where(
    put: &Put,
    provider: &Provider<'_>,
    machine: &Machine,
    these: impl Fn(&str) -> bool + Send + Sync,
) -> Result<Vec<(String, String)>, String> {
    let me = &put.here.id;
    let first = Noted::read(provider, machine, None).await?;
    let of_mine = first.all.iter().filter(|(path, layers)| {
        these(path.as_str()) && layers.iter().any(|layer| layer.who == *me)
    });
    let paths: Vec<_> = of_mine.map(|(path, _)| path.clone()).collect();
    let mut told = Vec::new();
    for path in &paths {
        let mut is_done = false;
        for _ in 0..TRIES {
            let mut noted = Noted::read(provider, machine, Some(path)).await?;
            let mine = noted.layers().iter().find(|layer| layer.who == *me);
            let Some(mine) = mine.cloned() else {
                is_done = true;
                break;
            };
            noted.take_out(me)?;
            // The owner may have written it to where nobody looks for it.
            if noted.is_top_gone && mine.is_held_in(noted.settings.as_deref())? {
                told.push(("holds".to_owned(), path.clone()));
                is_done = true;
                break;
            }
            is_done = noted.write(put, provider, machine, First::Settings).await?;
            if is_done {
                told.push(("lines".to_owned(), path.clone()));
                break;
            }
        }
        if !is_done {
            return Err(BUSY.to_owned());
        }
    }
    Ok(told)
}

/// Take a sign-in away that nobody noted, once the user said that it came from here.
pub async fn forget_older(
    put: &Put,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(), String> {
    for _ in 0..TRIES {
        let mut noted = Noted::read(provider, machine, None).await?;
        let settings = noted.settings.clone().unwrap_or_default();
        let Some(new) = updated(&settings, &SignIn::None)? else {
            return Ok(());
        };
        noted.settings = Some(new).filter(|new| new.trim() != "{}");
        if (noted.write(put, provider, machine, First::Settings)).await? {
            return Ok(());
        }
    }
    Err(BUSY.to_owned())
}

/// Have Claude Code there ask the broker, as the program `command` sets it up. That gets a copy of the
/// settings, as nobody can note before what it will write.
pub async fn connect(
    put: &Put,
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
) -> Result<(), String> {
    for _ in 0..TRIES {
        let mut noted = Noted::read(provider, machine, None).await?;
        let settings = noted.settings.clone().unwrap_or_default();
        let script = format!(
            "{}printf %s '{}' | base64 -d | on_copies {command}\necho '{MARK}'\n\
             if [ -e \"$T/stage/claude/settings.json\" ]; then base64 <\"$T/stage/claude/settings.json\"; fi\n",
            put.begins(),
            STANDARD.encode(&settings)
        );
        let output = remote(provider, machine, &login("sh -s"), script.as_bytes()).await?;
        let (_, new) = (output.rsplit_once(MARK)).ok_or("unexpected output from the machine")?;
        let new: String = new.split_whitespace().collect();
        let new = STANDARD.decode(new).map_err(|_| INVALID)?;
        let new = String::from_utf8(new).map_err(|_| INVALID)?;
        if new == settings {
            return Ok(());
        }
        noted.put(&put.here.id, new);
        if noted.write(put, provider, machine, First::Record).await? {
            return Ok(());
        }
    }
    Err(BUSY.to_owned())
}

/// How often settings are read again that somebody changed since.
const TRIES: usize = 5;
const BUSY: &str = "Claude Code's settings on the machine change all the time";

/// Prints where the settings are, and then them and what is noted of them, each with its sum, for
/// [`Noted::told`].
const READ_NOTED: &str = r#"echo "@$file"
for one in "$file" "$HOME/.config/bcode/machine/put/claude.json"; do
    if [ -e "$one" ]; then echo "+$(base64 <"$one" | tr -d '\n')"; echo "=$(cksum <"$one")"; else echo -; echo =none; fi
done"#;

fn read_noted() -> String {
    format!("echo '{MARK}'; {READ_NOTED}")
}

/// What one computer put into the settings of another one's Claude Code.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Layer {
    who: String,
    /// All of the settings as they were before, if there were any.
    before: Option<String>,
    /// All of them as this computer put them. When there are several, the last one may not be there yet.
    puts: Vec<String>,
}

/// Which of the two changes first there, so that the record never says less than what is there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum First {
    /// When something is put there.
    Record,
    /// When it is taken away.
    Settings,
}

/// Claude Code's settings on a machine, with what is noted of them where there is a record.
#[derive(Debug, Default)]
struct Noted {
    /// Where they are.
    path: String,
    settings: Option<String>,
    /// What there is of these and any others, by their path. The last layer is the one in use.
    all: BTreeMap<String, Vec<Layer>>,
    /// The sums of both files, when they were read.
    sums: [String; 2],
    /// Whether what was in use was taken out.
    is_top_gone: bool,
}

impl Noted {
    /// The settings in use, or those at `path`.
    async fn read(
        provider: &Provider<'_>,
        machine: &Machine,
        path: Option<&str>,
    ) -> Result<Self, String> {
        let command = path.map_or_else(
            || shell(&read_noted()),
            |path| {
                let script = format!("file={}\n{}", quote(path), read_noted());
                format!("sh -c {}", quote(&script))
            },
        );
        let output = remote(provider, machine, &login(&command), &[]).await?;
        let (_, told) = (output.rsplit_once(MARK)).ok_or("unexpected output from the machine")?;
        Self::told(told)
    }

    /// The same from what the machine printed.
    fn told(told: &str) -> Result<Self, String> {
        let unexpected = || "unexpected output from the machine".to_owned();
        let mut lines = told.trim().lines();
        let mut next = |begins: &str| lines.next()?.strip_prefix(begins);
        let path = next("@").ok_or_else(unexpected)?.to_owned();
        let mut file = || -> Result<(Option<String>, String), String> {
            let line = next("").ok_or_else(unexpected)?;
            let text = match line.strip_prefix('+') {
                Some(text) => {
                    let text = STANDARD.decode(text.trim()).map_err(|_| unexpected())?;
                    Some(String::from_utf8(text).map_err(|_| INVALID)?)
                }
                None => None,
            };
            Ok((text, next("=").ok_or_else(unexpected)?.to_owned()))
        };
        let ((settings, sum), (all, sum_of_all)) = (file()?, file()?);
        let all = all.map_or_else(|| Ok(BTreeMap::new()), |text| serde_json::from_str(&text));
        Ok(Self {
            path,
            settings,
            all: all.map_err(|_| "the record of Claude Code's settings is damaged".to_owned())?,
            sums: [sum, sum_of_all],
            is_top_gone: false,
        })
    }

    fn layers(&self) -> &[Layer] {
        self.all.get(&self.path).map_or(&[], Vec::as_slice)
    }

    /// Replace both there, unless somebody changed one since it was read. Returns whether that was done.
    async fn write(
        &mut self,
        put: &Put,
        provider: &Provider<'_>,
        machine: &Machine,
        first: First,
    ) -> Result<bool, String> {
        self.all.retain(|_, layers| !layers.is_empty());
        let record = |all: &BTreeMap<String, Vec<Layer>>| {
            serde_json::to_string(all)
                .map(|text| {
                    let text = STANDARD.encode(text);
                    format!("printf %s '{text}' | base64 -d | keep \"$P/claude.json\"\n")
                })
                .map_err(|error| error.to_string())
        };
        let [settings, noted] = &self.sums;
        let mut script = format!(
            "{}file={}\nsum() {{ if [ -e \"$1\" ]; then cksum <\"$1\"; else echo none; fi; }}\n\
             if [ \"$(sum \"$file\")\" != {} ] || [ \"$(sum \"$P/claude.json\")\" != {} ]; then echo '{CHANGED}'; exit 0; fi\n\
             rm -f \"$(real \"$file\").bcode-new\"\n",
            put.begins(),
            quote(&self.path),
            quote(settings),
            quote(noted),
        );
        if first == First::Record {
            script.push_str(&record(&self.all)?);
        }
        match &self.settings {
            Some(settings) => {
                let _ = write!(
                    script,
                    "printf %s '{}' | base64 -d >\"$T/settings\"\n\
                     cmp -s \"$T/settings\" \"$file\" || replace \"$file\" \"$T/settings\"\n",
                    STANDARD.encode(settings)
                );
            }
            None => script.push_str("rm -f \"$(real \"$file\")\"\n"),
        }
        // Only what was put last is there now.
        for layer in self.all.get_mut(&self.path).into_iter().flatten() {
            if layer.who == put.here.id && layer.puts.len() > 1 {
                layer.puts = layer.puts.split_off(layer.puts.len() - 1);
            }
        }
        script.push_str(&record(&self.all)?);
        // On standard input, where no other user of that computer can see it.
        let output = remote(provider, machine, &login("sh -s"), script.as_bytes()).await?;
        Ok(!output.lines().any(|line| line == CHANGED))
    }

    fn has(&self, who: &str) -> bool {
        self.layers().iter().any(|layer| layer.who == who)
    }

    /// Have the settings be these, as put by this computer. What their owner changed meanwhile is theirs.
    fn put(&mut self, who: &str, new: String) {
        let now = self.settings.replace(new.clone());
        let is_last = (self.layers().last()).is_some_and(|layer| layer.who == who);
        if !is_last {
            self.splice(who);
        }
        let layers = self.all.entry(self.path.clone()).or_default();
        if is_last && let Some(mine) = layers.last_mut() {
            if now.as_ref() != mine.puts.last()
                && let Some(Ok(own)) = now.as_deref().map(|now| mine.undone(now))
            {
                mine.before = own;
            }
            mine.puts.push(new);
        } else {
            layers.push(Layer {
                who: who.to_owned(),
                before: now,
                puts: vec![new],
            });
        }
        // The only one is needless when it changes nothing.
        if let [one] = &layers[..]
            && one.puts.len() == 1
            && one.puts.last() == one.before.as_ref()
        {
            layers.clear();
        }
    }

    /// Take out a layer that is not the last: the next one came in its place.
    fn splice(&mut self, who: &str) {
        let Some(layers) = self.all.get_mut(&self.path) else {
            return;
        };
        let Some(at) = layers.iter().position(|layer| layer.who == who) else {
            return;
        };
        let mine = layers.remove(at);
        if let Some(next) = layers.get_mut(at)
            && let Some(Ok(before)) = next.before.as_deref().map(|before| mine.undone(before))
        {
            next.before = before;
        }
    }

    fn take_out(&mut self, who: &str) -> Result<(), String> {
        let last = self.layers().last().filter(|layer| layer.who == who);
        if let Some(mine) = last.cloned() {
            if let Some(now) = &self.settings {
                self.settings = mine.undone(now)?;
            }
            self.all.entry(self.path.clone()).or_default().pop();
            self.is_top_gone = true;
        } else {
            self.splice(who);
        }
        Ok(())
    }
}

impl Layer {
    /// Whether a token that this layer put there, and nobody had there before, is in these settings.
    fn is_held_in(&self, settings: Option<&str>) -> Result<bool, String> {
        let Some(settings) = settings else {
            return Ok(false);
        };
        let before = self.before.as_deref().unwrap_or_default();
        for put in &self.puts {
            if let Some(token) = token_in(put)?
                && settings.contains(&token)
                && !before.contains(&token)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// These settings without what this layer put in them. All else in them is their owner's.
    fn undone(&self, settings: &str) -> Result<Option<String>, String> {
        if self.puts.iter().any(|put| put == settings) {
            return Ok(self.before.clone());
        }
        let mut now = parsed(settings)?;
        let before = parsed(self.before.as_deref().unwrap_or_default())?;
        let puts = self.puts.iter().map(|put| parsed(put));
        let puts = puts.collect::<Result<Vec<_>, _>>()?;
        let mut is_changed = false;
        for (table, name) in [
            (None, "apiKeyHelper"),
            (Some("env"), "ANTHROPIC_BASE_URL"),
            (Some("env"), TOKEN),
        ] {
            let of = |all: &Map<String, Value>| {
                let from = table.map_or_else(|| all.get(name), |table| all.get(table)?.get(name));
                from.cloned()
            };
            let there = of(&now);
            let is_put = there.is_some() && puts.iter().any(|put| of(put) == there);
            if !is_put || there == of(&before) {
                continue;
            }
            is_changed = true;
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
        if !is_changed {
            // Not even its form is anybody else's to change.
            return Ok(Some(settings.to_owned()));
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
/// Says that somebody changed a file since it was read.
const CHANGED: &str = "--- changed ---";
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
    format!("sh -c {}", quote(&script))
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
            puts: put.iter().map(ToString::to_string).collect(),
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
        // Cut off before the second one was there, or before it was noted that the first one is gone.
        let mut cut_off = replaced.clone();
        let mut newer = own.clone();
        newer["env"][TOKEN] = json!("newer");
        cut_off.puts.push(newer.to_string());
        for mut there in [replaced.puts[0].parse::<Value>().expect("JSON"), newer] {
            there["model"] = json!("haiku");
            let mut expected = own.clone();
            expected["model"] = json!("haiku");
            assert_eq!(undone(&cut_off, &there), Some(expected));
        }
        // What has nothing of it stays as it is written.
        let text = "{ \"model\":  \"opus\" }";
        assert_eq!(cut_off.undone(text), Ok(Some(text.to_owned())));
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
