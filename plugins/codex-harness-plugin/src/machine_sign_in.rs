//! How machines can use the sign-in of Codex on this computer.
//!
//! Codex keeps it in `auth.json`. That of `ChatGPT` has a refresh token that changes with its use, so
//! that `OpenAI` advises against one file on several machines:
//! <https://learn.chatgpt.com/docs/auth/ci-cd-auth>. An API key does not change.
use crate::CodexHarnessPlugin;
use base64::Engine as _;
use bcode_machine_models::{
    NOTED_AT, PlacedFile, REPLACE,
    agent::{
        self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackRequest,
        PackedSettings, PackedSignIn, SettingsRequest, SignInOffer, SignInState, SignInWay,
    },
    agent_check::{self, SignInCheck, SignInChecks},
};
use bmux_plugin_sdk::author::{self, Call};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    fmt::Write as _,
    future::{Future, ready},
    io::ErrorKind,
    path::{Path, PathBuf},
};

const HARNESS: &str = "codex";
/// The name of the sign-in.
const NAME: &str = "codex";
const TARGET: &str = "${CODEX_HOME:-$HOME/.codex}/auth.json";
/// Settings that say how an agent works and name nothing of this computer.
const SHARED: [&str; 4] = [
    "model",
    "model_reasoning_effort",
    "model_reasoning_summary",
    "model_verbosity",
];

/// The sign-in in `auth.json`.
enum Kept {
    ApiKey(String),
    ChatGpt {
        /// Tells accounts apart, and is in the file for as long as it is of this one.
        id: String,
        email: Option<String>,
    },
}

fn failed(error: impl std::fmt::Display) -> author::Error {
    author::Error::service("sign_in_failed", error.to_string())
}

/// Codex's directory.
fn home() -> author::Result<PathBuf> {
    let own = std::env::var_os("CODEX_HOME").map(PathBuf::from);
    own.or_else(|| std::env::home_dir().map(|home| home.join(".codex")))
        .ok_or_else(|| failed("the home directory is unknown"))
}

/// The address in an identity token. It is shown to its owner and proves nothing.
fn email(token: &str) -> Option<String> {
    let claims = token.split('.').nth(1)?;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .ok()?;
    let claims: Value = serde_json::from_slice(&claims).ok()?;
    claims["email"].as_str().map(str::to_owned)
}

fn kept(auth: &str) -> Option<Kept> {
    let auth: Value = serde_json::from_str(auth).ok()?;
    let tokens = &auth["tokens"];
    if tokens["refresh_token"].is_string() {
        return Some(Kept::ChatGpt {
            id: tokens["account_id"].as_str()?.to_owned(),
            email: tokens["id_token"].as_str().and_then(email),
        });
    }
    let key = auth["OPENAI_API_KEY"].as_str()?;
    Some(Kept::ApiKey(key.to_owned()))
}

/// The settings of Codex. Without any, or when they cannot be read, there are none.
fn settings(home: &Path) -> toml::Table {
    let text = std::fs::read_to_string(home.join("config.toml")).unwrap_or_default();
    text.parse().unwrap_or_default()
}

fn found(home: &Path) -> FoundSignIn {
    let mut found = FoundSignIn {
        name: NAME.to_owned(),
        title: "Codex sign-in".to_owned(),
        harnesses: vec![HARNESS.to_owned()],
        state: SignInState::SignedOut,
        reason: None,
        account: None,
        ends_at: None,
        fingerprint: None,
        sign_in: Some("codex login".to_owned()),
        // https://learn.chatgpt.com/docs/auth: for a computer without a browser.
        sign_in_there: Some("codex login --device-auth".to_owned()),
        ways: Vec::new(),
    };
    let offer = |way, risk: Option<&str>, exclusive| SignInOffer {
        way,
        risk: risk.map(str::to_owned),
        exclusive,
        missing: None,
        fix: None,
        credential: None,
    };
    found.ways.push(offer(SignInWay::Relay, None, false));
    let auth = match std::fs::read_to_string(home.join("auth.json")) {
        Ok(auth) => auth,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let store = settings(home);
            let store = store.get("cli_auth_credentials_store");
            if matches!(
                store.and_then(toml::Value::as_str),
                Some("keyring" | "auto")
            ) {
                found.state = SignInState::Unknown;
                found.reason = Some(
                    "Codex keeps it in the keychain, from which nothing is copied; \
                     `cli_auth_credentials_store = \"file\"` in its settings and another \
                     `codex login` change that"
                        .to_owned(),
                );
            }
            return found;
        }
        Err(_) => {
            found.state = SignInState::Unknown;
            found.reason = Some("auth.json of Codex cannot be read".to_owned());
            return found;
        }
    };
    let Some(kept) = kept(&auth) else {
        found.state = SignInState::Unknown;
        found.reason = Some("auth.json of Codex is not understood".to_owned());
        return found;
    };
    found.state = SignInState::SignedIn;
    let (identity, copy) = match kept {
        Kept::ApiKey(key) => {
            "OpenAI API key of Codex".clone_into(&mut found.title);
            let risk = "Whoever gets the key can use it until you delete it at OpenAI";
            (key, offer(SignInWay::Copy, Some(risk), false))
        }
        Kept::ChatGpt { id, email } => {
            "ChatGPT sign-in of Codex".clone_into(&mut found.title);
            found.account = email;
            let risk = "Codex renews it where it is used, which can sign out Codex on this \
                        computer and on other machines. OpenAI advises against several copies";
            (id, offer(SignInWay::Copy, Some(risk), true))
        }
    };
    let digest = Sha256::digest(identity.as_bytes());
    let digest = digest.iter().take(4);
    found.fingerprint = Some(digest.fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    }));
    found.ways.push(copy);
    found
}

fn check() -> String {
    "command -v codex >/dev/null || exit 3\ncodex login status >/dev/null 2>&1\n".to_owned()
}

fn relayed(credential: &str) -> author::Result<PackedSignIn> {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    if credential.is_empty() || !credential.bytes().all(plain) {
        return Err(failed("the broker's credential has an unexpected name"));
    }
    Ok(PackedSignIn {
        place: format!(
            "t=\"${{CODEX_HOME:-$HOME/.codex}}/config.toml\"\n\
             printf '%s\\n' \"$t\" >\"$SIGN_IN_DIRECTORY/placed\" || exit 1\n\
             [ -e \"$t\" ] || : >\"$SIGN_IN_DIRECTORY/made\"\n\
             bcode auth-broker connect --device \"$BROKER_DEVICE\" --codex '{credential}'\n"
        ),
        // The lines that connecting adds, with the empty one after them. What else is there stays.
        remove: format!(
            r#"{REPLACE}{NOTED_AT}t="${{CODEX_HOME:-$HOME/.codex}}/config.toml"
noted_at "$SIGN_IN_DIRECTORY/placed"
ours='^(model_provider = "bcode-broker"|model_providers\.bcode-broker\.)'
grep -qE "$ours" "$t" 2>/dev/null || exit 0
umask 077
{{ grep -vE "$ours" "$t" || :; }} | sed -e '1{{' -e '/^$/d' -e '}}' | replace "$t" || exit 1
[ ! -e "$SIGN_IN_DIRECTORY/made" ] || [ -s "$t" ] || rm -f "$t"
"#
        ),
        check: Some(
            "command -v codex >/dev/null || exit 3\n\
             bcode auth-broker token --device \"$BROKER_DEVICE\" >/dev/null 2>&1\n"
                .to_owned(),
        ),
        renew_by: None,
    })
}

fn copied(home: &Path, directory: &Path) -> author::Result<PackedSignIn> {
    let auth = std::fs::read_to_string(home.join("auth.json")).map_err(failed)?;
    let kept = kept(&auth).ok_or_else(|| failed("Codex is not signed in here"))?;
    let write = |name: &str, text: &str| std::fs::write(directory.join(name), text).map_err(failed);
    let identity = match kept {
        Kept::ApiKey(key) => {
            let only = json!({ "auth_mode": "apikey", "OPENAI_API_KEY": key });
            write("auth.json", &only.to_string())?;
            None
        }
        Kept::ChatGpt { id, .. } => {
            write("auth.json", &auth)?;
            write("account", &id)?;
            Some("account")
        }
    };
    let file = PlacedFile {
        name: "auth.json",
        target: TARGET,
        identity,
    };
    Ok(PackedSignIn {
        place: file.place(),
        remove: file.remove(),
        check: Some(check()),
        renew_by: None,
    })
}

/// Write what machines may know of the settings, as lines that can stand before all others.
fn shared_settings(home: &Path, directory: &Path) -> author::Result<PackedSettings> {
    let settings = settings(home);
    let mut lines = String::new();
    for name in SHARED {
        if let Some(value) = settings.get(name).and_then(toml::Value::as_str) {
            let value = toml::Value::from(value);
            writeln!(lines, "{name} = {value}").map_err(failed)?;
        }
    }
    if lines.is_empty() {
        return Ok(PackedSettings { packed: None });
    }
    std::fs::write(directory.join("config.toml"), lines).map_err(failed)?;
    let names = SHARED.join("|");
    Ok(PackedSettings {
        packed: Some(PackedSignIn {
            place: format!(
                "set -e\n{REPLACE}f=\"$SIGN_IN_DIRECTORY/config.toml\"\n\
                 t=\"${{CODEX_HOME:-$HOME/.codex}}/config.toml\"\n\
                 if grep -qE '^({names})[ =]' \"$t\" 2>/dev/null; then exit 0; fi\n\
                 umask 077\nmkdir -p \"${{t%/*}}\"\n[ -e \"$t\" ] || : >\"$f.made\"\nprintf '%s\\n' \"$t\" >\"$f.placed\"\n\
                 {{ cat \"$f\"; [ ! -e \"$t\" ] || cat \"$t\"; }} | replace \"$t\"\n"
            ),
            remove: format!(
                "{REPLACE}{NOTED_AT}f=\"$SIGN_IN_DIRECTORY/config.toml\"\n\
                 t=\"${{CODEX_HOME:-$HOME/.codex}}/config.toml\"\nnoted_at \"$f.placed\"\n\
                 [ -e \"$f.placed\" ] && [ -e \"$t\" ] || exit 0\numask 077\n\
                 {{ grep -vxF -f \"$f\" \"$t\" || :; }} | replace \"$t\" || exit 1\n\
                 [ ! -e \"$f.made\" ] || [ -s \"$t\" ] || rm -f \"$t\"\n\
                 rm -f \"$f.placed\" \"$f.made\"\n"
            ),
            check: None,
            renew_by: None,
        }),
    })
}

fn pack(home: &Path, request: &PackRequest) -> author::Result<PackedSignIn> {
    match (request.way, &request.broker) {
        _ if request.name != NAME => Err(failed("Codex has no such sign-in")),
        (SignInWay::Relay, Some(broker)) => relayed(&broker.credential),
        (SignInWay::Copy, _) => copied(home, Path::new(&request.directory)),
        (SignInWay::Relay | SignInWay::Token, _) => {
            Err(failed("Codex cannot be signed in this way"))
        }
    }
}

impl agent::v1::AgentSignIn for CodexHarnessPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<AgentDescription>> + Send {
        ready(Ok(AgentDescription {
            programs: vec![AgentProgram {
                harness: HARNESS.to_owned(),
                title: "Codex".to_owned(),
                there: "command -v codex".to_owned(),
                // https://learn.chatgpt.com/docs/codex/cli
                install: Some(
                    "set -e\nscript=$(curl -fsSL https://chatgpt.com/codex/install.sh)\n\
                     printf '%s\\n' \"$script\" | sh"
                        .to_owned(),
                ),
                by_hand: Some(
                    "https://learn.chatgpt.com/docs/codex/cli says how to install it".to_owned(),
                ),
            }],
        }))
    }

    fn find(&self, _cx: &Call) -> impl Future<Output = author::Result<FoundSignIns>> + Send {
        ready(home().map(|home| FoundSignIns {
            sign_ins: vec![found(&home)],
        }))
    }

    fn pack(
        &self,
        _cx: &Call,
        request: PackRequest,
    ) -> impl Future<Output = author::Result<PackedSignIn>> + Send {
        ready(home().and_then(|home| pack(&home, &request)))
    }

    fn settings(
        &self,
        _cx: &Call,
        request: SettingsRequest,
    ) -> impl Future<Output = author::Result<PackedSettings>> + Send {
        ready(home().and_then(|home| shared_settings(&home, Path::new(&request.directory))))
    }
}

impl agent_check::v1::AgentSignInCheck for CodexHarnessPlugin {
    fn checks(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInChecks>> + Send {
        ready(Ok(SignInChecks {
            checks: vec![SignInCheck {
                name: NAME.to_owned(),
                check: "codex login status".to_owned(),
            }],
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Run a script as on a machine.
    fn there(home: &Path, pack: &Path, script: &str) -> bool {
        there_with(home, pack, None, script)
    }

    /// The same with another directory of Codex.
    fn there_with(home: &Path, pack: &Path, codex: Option<&Path>, script: &str) -> bool {
        let status = std::process::Command::new("sh")
            .args(["-c", script])
            .env("HOME", home)
            .env_remove("CODEX_HOME")
            .envs(codex.map(|codex| ("CODEX_HOME", codex)))
            .env("SIGN_IN_DIRECTORY", pack)
            .status();
        status.expect("shell").success()
    }

    fn chatgpt(refresh: &str) -> String {
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"email":"me@example.com"}"#);
        json!({
            "auth_mode": "chatgpt", "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": format!("x.{claims}.y"), "access_token": "secret-access",
                "refresh_token": refresh, "account_id": "account-1",
            },
        })
        .to_string()
    }

    #[test]
    fn what_is_found_tells_whose_it_is_and_no_secret() {
        let home = tempfile::tempdir().expect("directory");
        let home = home.path();
        assert_eq!(found(home).state, SignInState::SignedOut);
        std::fs::write(
            home.join("config.toml"),
            "cli_auth_credentials_store = \"keyring\"",
        )
        .expect("settings");
        assert_eq!(found(home).state, SignInState::Unknown);

        std::fs::write(home.join("auth.json"), chatgpt("secret-one")).expect("sign-in");
        let one = found(home);
        assert_eq!(one.state, SignInState::SignedIn);
        assert_eq!(one.account.as_deref(), Some("me@example.com"));
        let copy = one.ways.iter().find(|offer| offer.way == SignInWay::Copy);
        assert!(copy.expect("a copy").exclusive);
        assert!(
            !serde_json::to_string(&one)
                .expect("json")
                .contains("secret")
        );
        // It is still the same after Codex renewed it.
        std::fs::write(home.join("auth.json"), chatgpt("secret-two")).expect("sign-in");
        assert_eq!(found(home), one);

        let key = json!({ "OPENAI_API_KEY": "sk-secret", "tokens": null }).to_string();
        std::fs::write(home.join("auth.json"), key).expect("key");
        let key = found(home);
        assert!(key.ways.iter().all(|offer| !offer.exclusive));
        assert!(!serde_json::to_string(&key).expect("json").contains("sk-"));
        std::fs::write(home.join("auth.json"), "{}").expect("damaged");
        assert_eq!(found(home).state, SignInState::Unknown);
    }

    #[test]
    fn a_copy_is_placed_and_taken_back_also_after_codex_renewed_it() {
        let here = tempfile::tempdir().expect("directory");
        let machine = tempfile::tempdir().expect("directory");
        let pack = tempfile::tempdir().expect("directory");
        std::fs::write(here.path().join("auth.json"), chatgpt("secret-one")).expect("sign-in");
        let packed = copied(here.path(), pack.path()).expect("packed");
        assert!(!format!("{packed:?}").contains("secret"));
        let there = |script: &str| there(machine.path(), pack.path(), script);
        let auth = machine.path().join(".codex/auth.json");
        assert!(there(&packed.place));
        assert_eq!(
            std::fs::read_to_string(&auth).expect("auth"),
            chatgpt("secret-one")
        );
        std::fs::write(&auth, chatgpt("secret-two")).expect("renewed");
        assert!(there(&packed.remove));
        assert!(!auth.exists());
    }

    #[test]
    fn machines_get_the_model_and_nothing_else_of_the_settings() {
        let here = tempfile::tempdir().expect("directory");
        let machine = tempfile::tempdir().expect("directory");
        let pack = tempfile::tempdir().expect("directory");
        let own = "model = \"large\"\n[mcp_servers.x.env]\nTOKEN = \"secret\"\n";
        std::fs::write(here.path().join("config.toml"), own).expect("settings");
        let packed = shared_settings(here.path(), pack.path()).expect("packed");
        let packed = packed.packed.expect("settings");
        let config = machine.path().join(".codex/config.toml");
        let there = |script: &str| there(machine.path(), pack.path(), script);
        let read = || std::fs::read_to_string(&config).expect("settings");
        std::fs::create_dir(machine.path().join(".codex")).expect("directory");
        std::fs::write(&config, "[tools]\na = 1\n").expect("settings");
        assert!(there(&packed.place));
        assert_eq!(read(), "model = \"large\"\n[tools]\na = 1\n");
        assert!(there(&packed.remove));
        assert_eq!(read(), "[tools]\na = 1\n");
        // A model that was chosen there stays.
        std::fs::write(&config, "model = \"small\"\n").expect("settings");
        assert!(there(&packed.place) && there(&packed.remove));
        assert_eq!(read(), "model = \"small\"\n");
    }

    #[test]
    fn all_is_taken_back_from_where_codex_was_then() {
        let machine = tempfile::tempdir().expect("directory");
        let here = tempfile::tempdir().expect("directory");
        std::fs::write(here.path().join("auth.json"), chatgpt("secret-one")).expect("sign-in");
        std::fs::write(here.path().join("config.toml"), "model = \"large\"\n").expect("settings");
        let codex = machine.path().join("elsewhere");
        let config = codex.join("config.toml");
        let there = |pack: &Path, codex: Option<&Path>, script: &str| {
            assert!(there_with(machine.path(), pack, codex, script), "{script}");
        };
        let pack = || tempfile::tempdir().expect("directory");

        let (one, two, three) = (pack(), pack(), pack());
        let auth = copied(here.path(), one.path()).expect("packed");
        let settings = shared_settings(here.path(), two.path()).expect("packed");
        let settings = settings.packed.expect("settings");
        there(one.path(), Some(&codex), &auth.place);
        there(two.path(), Some(&codex), &settings.place);
        assert!(codex.join("auth.json").exists() && config.exists());
        there(one.path(), None, &auth.remove);
        there(two.path(), None, &settings.remove);
        assert!(!codex.join("auth.json").exists() && !config.exists());

        // Without the program that connects it, only where it would is noted.
        std::fs::create_dir_all(&codex).expect("directory");
        let relayed = relayed("chat").expect("packed");
        let place = relayed.place.replace("bcode auth-broker", ": auth-broker");
        there(three.path(), Some(&codex), &place);
        std::fs::write(&config, "model_provider = \"bcode-broker\"\n").expect("settings");
        there(three.path(), None, &relayed.remove);
        assert!(!config.exists());
    }

    #[test]
    fn what_the_broker_added_is_taken_back() {
        let machine = tempfile::tempdir().expect("directory");
        let packed = relayed("chat").expect("packed");
        assert!(relayed("x'; id").is_err());
        let config = machine.path().join(".codex/config.toml");
        std::fs::create_dir(machine.path().join(".codex")).expect("directory");
        let text = "model_provider = \"bcode-broker\"\nmodel_providers.bcode-broker.name = \"x\"\n\
                    model = \"large\"\n";
        std::fs::write(&config, text).expect("settings");
        assert!(there(machine.path(), machine.path(), &packed.remove));
        let left = std::fs::read_to_string(&config).expect("settings");
        assert_eq!(left, "model = \"large\"\n");
    }
}
