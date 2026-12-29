//! How machines can use the accounts of `OpenCode` on this computer.
//!
//! Earlier versions keep them in `auth.json`. Version 2 has a database that only its own commands may
//! change, takes over an `auth.json` when it has no database yet, and moves accounts with
//! `auth export` and `auth import`: <https://opencode.ai/v2/docs/cli/providers>. It renews OAuth
//! accounts where they are used, so that copies of those end each other.
use crate::OpenCodeHarnessPlugin;
use bcode_machine_models::{
    PlacedFile,
    agent::{
        self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackRequest,
        PackedSettings, PackedSignIn, SettingsRequest, SignInOffer, SignInState, SignInWay,
    },
};
use bmux_plugin_sdk::author::{self, Call};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt::Write as _,
    future::{Future, ready},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

const HARNESS: &str = "opencode";
/// The sign-ins: accounts with a key, also of `OpenCode` Go, and those that are renewed.
const KEYS: &str = "opencode-keys";
const ACCOUNTS: &str = "opencode-accounts";
/// How long its program may take. Whoever asks for the sign-ins waits for 10 seconds.
const LIMIT: Duration = Duration::from_secs(8);
/// Reads, imports and signs out the accounts of a machine.
const ACCOUNTS_THERE: &str = include_str!("machine_accounts.sh");
/// Settings that say how an agent works and name nothing of this computer.
const SHARED: [&str; 3] = ["model", "small_model", "default_agent"];

/// Where `OpenCode` is on this computer.
struct Here {
    program: PathBuf,
    /// Its data directory.
    data: PathBuf,
    /// Its configuration directory.
    config: PathBuf,
    /// Variables for the program, beside those of this process.
    environment: Vec<(&'static str, OsString)>,
}

/// What is known of the accounts of one integration.
struct Account {
    /// Whether it has a key that stays the same.
    is_key: bool,
    /// Differs with another key.
    mark: String,
}

/// By integration.
type Accounts = BTreeMap<String, Account>;

fn failed(error: impl std::fmt::Display) -> author::Error {
    author::Error::service("sign_in_failed", error.to_string())
}

impl Here {
    fn of_user() -> author::Result<Self> {
        let home = std::env::home_dir().ok_or_else(|| failed("the home directory is unknown"))?;
        let directory = |name: &str, usual: &str| {
            std::env::var_os(name)
                .map_or_else(|| home.join(usual), PathBuf::from)
                .join("opencode")
        };
        Ok(Self {
            program: "opencode".into(),
            data: directory("XDG_DATA_HOME", ".local/share"),
            config: directory("XDG_CONFIG_HOME", ".config"),
            environment: Vec::new(),
        })
    }

    fn has_database(&self) -> bool {
        self.data.join("opencode.db").exists()
    }

    /// The accounts in `auth.json`, for a version without a database.
    fn file(&self) -> Option<Map<String, Value>> {
        let text = std::fs::read_to_string(self.data.join("auth.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// What its program prints. A server of its own is started for that and ends with it.
    async fn ask(&self, arguments: &[&str]) -> author::Result<Vec<u8>> {
        let mut command = tokio::process::Command::new(&self.program);
        command
            .arg("--standalone")
            .args(arguments)
            .envs(self.environment.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(LIMIT, command.output()).await;
        let output = output.map_err(|_| failed("OpenCode did not answer"))?;
        let output = output.map_err(|_| failed("OpenCode did not run"))?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(failed("OpenCode did not tell its accounts"))
        }
    }

    /// The accounts, or nothing when that cannot be found out.
    async fn accounts(&self) -> Option<Accounts> {
        if self.has_database() {
            let answer = self.ask(&["auth", "list", "--format", "json"]).await.ok()?;
            return listed(&serde_json::from_slice(&answer).ok()?);
        }
        let Some(file) = self.file() else {
            let is_there = self.data.join("auth.json").exists();
            return (!is_there).then(Accounts::new);
        };
        let accounts = file.into_iter().map(|(name, account)| {
            let is_key = is_key(&account);
            let mark = if is_key {
                digest(&account.to_string())
            } else {
                // The rest changes when it is renewed.
                format!(
                    "{name} {}",
                    account["accountId"].as_str().unwrap_or_default()
                )
            };
            (name, Account { is_key, mark })
        });
        Some(accounts.collect())
    }
}

/// Tells two texts apart, and nothing about them.
fn digest(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().take(4).fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Whether an account has a key. One of an unknown kind counts as one that is renewed, which is not
/// copied by itself.
fn is_key(account: &Value) -> bool {
    let kind = account["type"]
        .as_str()
        .or_else(|| account["method"].as_str());
    matches!(kind, Some("api" | "key" | "api-key" | "api_key"))
}

/// The integrations in a list that have an account. What is not understood is no list.
fn listed(answer: &Value) -> Option<Accounts> {
    let list = answer.as_array().or_else(|| answer["data"].as_array())?;
    let mut accounts = Accounts::new();
    for integration in list {
        let name = integration["id"].as_str()?;
        let of = |key: &str| integration[key].as_array().map(Vec::as_slice);
        let connected = of("connections").or_else(|| of("credentials"))?;
        // A variable of the environment is no account.
        let connected =
            (connected.iter()).filter(|one| one["type"].as_str() != Some("environment"));
        let connected: Vec<_> = connected.collect();
        if connected.is_empty() {
            continue;
        }
        let is_key = connected.iter().all(|one| is_key(one));
        // The list has no secrets, and names each account.
        let mark = if is_key {
            digest(&integration.to_string())
        } else {
            // The rest may change when they are renewed.
            let of = |one: &&Value| {
                let part = |key: &str| one[key].as_str().unwrap_or_default().to_owned();
                format!("{} {}", part("id"), part("label"))
            };
            let each: Vec<_> = connected.iter().map(of).collect();
            format!("{name} {}", each.join(" "))
        };
        accounts.insert(name.to_owned(), Account { is_key, mark });
    }
    Some(accounts)
}

/// Whether this can be an argument and part of a file's name.
fn is_plain(name: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    !name.is_empty() && !name.starts_with(['-', '.']) && name.bytes().all(plain)
}

/// The sign-in of the accounts with a key, or of the others. `is_missed` tells that an agent without
/// it may lack something, and `in_file` that `OpenCode` here has no database.
fn found(accounts: Option<&Accounts>, keys: bool, is_missed: bool, in_file: bool) -> FoundSignIn {
    let chosen = || {
        let all = accounts.into_iter().flatten();
        all.filter(|(_, account)| account.is_key == keys)
    };
    let names: Vec<_> = chosen().map(|(name, _)| name.as_str()).collect();
    let state = match accounts {
        None => SignInState::Unknown,
        Some(_) if names.is_empty() => SignInState::SignedOut,
        Some(_) => SignInState::SignedIn,
    };
    let risk = if keys {
        "Whoever gets the keys can use them until you delete them where they were made"
    } else {
        "OpenCode renews them where they are used, which can sign out OpenCode on this computer and \
         on other machines"
    };
    let names = names.join(", ");
    let marks: Vec<_> = chosen().map(|(_, account)| &*account.mark).collect();
    FoundSignIn {
        name: if keys { KEYS } else { ACCOUNTS }.to_owned(),
        title: if keys {
            "Keys of OpenCode".to_owned()
        } else {
            "Accounts of OpenCode that it renews".to_owned()
        },
        harnesses: is_missed.then(|| HARNESS.to_owned()).into_iter().collect(),
        state,
        reason: accounts
            .is_none()
            .then(|| "OpenCode did not tell its accounts".to_owned()),
        account: (!names.is_empty()).then(|| names.clone()),
        ends_at: None,
        fingerprint: (!names.is_empty()).then(|| digest(&marks.join(","))),
        sign_in: Some("opencode auth login".to_owned()),
        sign_in_there: None,
        ways: vec![SignInOffer {
            way: SignInWay::Copy,
            risk: Some(risk.to_owned()),
            exclusive: !keys,
            // One file cannot be placed twice, and taking one back would take both.
            missing: (in_file && !keys && has(accounts, true) && has(accounts, false)).then(|| {
                "OpenCode on this computer keeps them in one file with its keys; a newer version \
                 does not"
                    .to_owned()
            }),
            fix: None,
            credential: None,
        }],
    }
}

/// Whether there are any with a key, or any of the others.
fn has(accounts: Option<&Accounts>, keys: bool) -> bool {
    let mut all = accounts.into_iter().flatten();
    all.any(|(_, account)| account.is_key == keys)
}

/// Both are always told, so that a machine loses one that is gone here. With one of them, nobody
/// misses the other, and without any, only a key.
fn find(accounts: Option<&Accounts>, in_file: bool) -> FoundSignIns {
    let (keys, renewed) = (has(accounts, true), has(accounts, false));
    FoundSignIns {
        sign_ins: vec![
            found(accounts, true, keys || !renewed, in_file),
            found(accounts, false, renewed, in_file),
        ],
    }
}

const CHECK: &str = "command -v opencode >/dev/null || exit 3\n\
                     opencode auth list >/dev/null 2>&1\n";

/// Where a machine has it. Placing notes that, as the variable may change until the sign-in is taken back.
const THERE: &str = "d=\"${XDG_DATA_HOME:-$HOME/.local/share}/opencode\"\n\
                     if [ -s \"$SIGN_IN_DIRECTORY/data\" ]; then\n\
                     d=$(cat \"$SIGN_IN_DIRECTORY/data\")\nexport XDG_DATA_HOME=\"${d%/*}\"\nfi\n";
const NOTE_THERE: &str = "printf '%s\\n' \"$d\" >\"$SIGN_IN_DIRECTORY/data\" || exit 1\n";

/// Signs out of the database there what came from here, by one command for each integration, and
/// nothing that the user connected. It fails when one may still be in it.
fn sign_out(each: impl IntoIterator<Item = String>) -> String {
    let mut script =
        format!("{THERE}[ -e \"$d/opencode.db\" ] || exit 0\n{ACCOUNTS_THERE}\nbad=0\n");
    for command in each {
        let _ = writeln!(script, "{command} || bad=1");
    }
    script.push_str("exit $bad\n");
    script
}

async fn pack(here: &Here, request: &PackRequest) -> author::Result<PackedSignIn> {
    let keys = match &*request.name {
        KEYS => true,
        ACCOUNTS => false,
        _ => return Err(failed("OpenCode has no such sign-in")),
    };
    if request.way != SignInWay::Copy {
        return Err(failed("OpenCode cannot be signed in this way"));
    }
    let accounts = here.accounts().await;
    let accounts = accounts.ok_or_else(|| failed("OpenCode did not tell its accounts"))?;
    let accounts = accounts.into_iter();
    let names: Vec<_> = accounts
        .filter(|(_, account)| account.is_key == keys)
        .map(|(name, _)| name)
        .collect();
    if names.is_empty() {
        return Err(failed("OpenCode has no such accounts here"));
    }
    if !names.iter().all(|name| is_plain(name)) {
        return Err(failed("OpenCode has an account with an unexpected name"));
    }
    let directory = Path::new(&request.directory);
    let mut script = if here.has_database() {
        exported(here, &names, directory).await?
    } else {
        filed(here, &names, directory)?
    };
    script.check = Some(CHECK.to_owned());
    Ok(script)
}

/// The accounts of a database, moved as `OpenCode` documents it.
async fn exported(here: &Here, names: &[String], directory: &Path) -> author::Result<PackedSignIn> {
    let mut place =
        format!("set -e\ncommand -v opencode >/dev/null\n{THERE}{NOTE_THERE}{ACCOUNTS_THERE}\n");
    for name in names {
        let account = here.ask(&["auth", "export", name]).await?;
        std::fs::write(directory.join(format!("{name}.json")), account).map_err(failed)?;
        let _ = writeln!(place, "import {name}");
    }
    Ok(PackedSignIn {
        place,
        remove: sign_out(names.iter().map(|name| format!("sign_out {name}"))),
        check: None,
        renew_by: None,
    })
}

/// The secrets of an account, one line for each as JSON has it.
fn secrets(account: &Value) -> String {
    let all = ["key", "refresh", "access", "token"].into_iter();
    let all = all.filter_map(|name| account[name].as_str().filter(|text| !text.is_empty()));
    all.fold(String::new(), |mut lines, secret| {
        let json = Value::from(secret).to_string();
        let _ = writeln!(lines, "{}", json.trim_matches('"'));
        lines
    })
}

/// The accounts of `auth.json`, which a version with a database takes over when it has none yet.
fn filed(here: &Here, names: &[String], directory: &Path) -> author::Result<PackedSignIn> {
    let mut accounts = here
        .file()
        .ok_or_else(|| failed("OpenCode has no accounts here"))?;
    accounts.retain(|name, _| names.contains(name));
    let text = serde_json::to_string(&accounts).map_err(failed)?;
    std::fs::write(directory.join("auth.json"), text).map_err(failed)?;
    let file = PlacedFile {
        name: "auth.json",
        target: "${XDG_DATA_HOME:-$HOME/.local/share}/opencode/auth.json",
        identity: None,
    };
    let place = format!(
        "{THERE}if [ -e \"$d/opencode.db\" ]; then\n\
         echo 'OpenCode there has a database, and the one here has none; update the one here' >&2\n\
         exit 1\nfi\n{NOTE_THERE}{}",
        file.place()
    );
    let mut commands = Vec::new();
    for (name, account) in &accounts {
        // Only this tells the account later from one that the user connected.
        let secrets = secrets(account);
        let changes = if is_key(account) && !secrets.is_empty() {
            ""
        } else {
            " changes"
        };
        std::fs::write(directory.join(format!("{name}.known")), secrets).map_err(failed)?;
        commands.push(format!("taken_over {name}{changes}"));
    }
    Ok(PackedSignIn {
        place,
        remove: file.remove() + &sign_out(commands),
        check: None,
        renew_by: None,
    })
}

/// A provider that the user added, without its key and headers.
fn shared_provider(provider: &Value) -> Option<Value> {
    let mut shared = Map::new();
    for name in ["name", "npm", "models"] {
        if let Some(value) = provider.get(name) {
            shared.insert(name.to_owned(), value.clone());
        }
    }
    // An address can hold a password or a token too.
    if let Some(address) = provider["options"]["baseURL"].as_str()
        && !address.contains(['@', '?', '{'])
    {
        shared.insert(
            "options".to_owned(),
            serde_json::json!({ "baseURL": address }),
        );
    }
    let models = shared.get_mut("models").and_then(Value::as_object_mut);
    for model in models.into_iter().flat_map(|models| models.values_mut()) {
        if let Some(model) = model.as_object_mut() {
            model.retain(|name, _| ["name", "id", "limit", "reasoning"].contains(&&**name));
        }
    }
    (!shared.is_empty()).then(|| shared.into())
}

/// Write what machines may know of the settings: the models that are used, and those that the user
/// added.
fn shared_settings(here: &Here, directory: &Path) -> author::Result<PackedSettings> {
    let read = |name: &str| std::fs::read_to_string(here.config.join(name)).ok();
    let settings = read("opencode.json").or_else(|| read("opencode.jsonc"));
    // One with comments is not read.
    let settings = settings.and_then(|text| serde_json::from_str::<Map<String, Value>>(&text).ok());
    let settings = settings.unwrap_or_default();
    let mut shared = Map::new();
    for name in SHARED {
        if let Some(value) = settings.get(name).filter(|value| value.is_string()) {
            shared.insert(name.to_owned(), value.clone());
        }
    }
    let providers = settings.get("provider").and_then(Value::as_object);
    let providers: Map<_, _> = (providers.into_iter().flatten())
        .filter_map(|(name, provider)| Some((name.clone(), shared_provider(provider)?)))
        .collect();
    if !providers.is_empty() {
        shared.insert("provider".to_owned(), providers.into());
    }
    if shared.is_empty() {
        return Ok(PackedSettings { packed: None });
    }
    let text = serde_json::to_string_pretty(&shared).map_err(failed)?;
    std::fs::write(directory.join("opencode.json"), text).map_err(failed)?;
    let file = PlacedFile {
        name: "opencode.json",
        target: "${XDG_CONFIG_HOME:-$HOME/.config}/opencode/opencode.json",
        identity: None,
    };
    Ok(PackedSettings {
        packed: Some(PackedSignIn {
            place: file.place(),
            remove: file.remove(),
            check: None,
            renew_by: None,
        }),
    })
}

impl agent::v1::AgentSignIn for OpenCodeHarnessPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<AgentDescription>> + Send {
        ready(Ok(AgentDescription {
            programs: vec![AgentProgram {
                harness: HARNESS.to_owned(),
                title: "OpenCode".to_owned(),
                there: "command -v opencode".to_owned(),
                // https://opencode.ai/v2/docs. It installs outside the usual places.
                install: Some(
                    "set -e\nscript=$(curl -fsSL https://opencode.ai/v2/install)\n\
                     printf '%s\\n' \"$script\" | bash\n\
                     if ! command -v opencode && [ -x \"$HOME/.opencode/bin/opencode\" ]; then\n\
                     mkdir -p \"$HOME/.local/bin\"\n\
                     ln -sf \"$HOME/.opencode/bin/opencode\" \"$HOME/.local/bin/opencode\"\nfi"
                        .to_owned(),
                ),
                by_hand: Some("https://opencode.ai/v2/docs says how to install it".to_owned()),
            }],
        }))
    }

    async fn find(&self, _cx: &Call) -> author::Result<FoundSignIns> {
        let here = Here::of_user()?;
        Ok(find(here.accounts().await.as_ref(), !here.has_database()))
    }

    async fn pack(&self, _cx: &Call, request: PackRequest) -> author::Result<PackedSignIn> {
        pack(&Here::of_user()?, &request).await
    }

    fn settings(
        &self,
        _cx: &Call,
        request: SettingsRequest,
    ) -> impl Future<Output = author::Result<PackedSettings>> + Send {
        ready(
            Here::of_user().and_then(|here| shared_settings(&here, Path::new(&request.directory))),
        )
    }
}

#[cfg(all(test, unix))]
#[path = "machine_sign_in_tests.rs"]
mod tests;
