//! What machines can have of Antigravity: its program, its model, and a sign-in that was made on one.
//!
//! Google documents a sign-in in the system's keyring and one without a browser on a machine itself:
//! <https://antigravity.google/docs/cli/install>. So nothing of this computer goes to a machine. Where
//! no keyring is open, `agy` keeps its sign-in in a file. That one also works on other machines, at the
//! same time, and each renews it by itself. Google does not say whether it allows this, and its terms
//! restrict the use of the token outside its own programs: <https://antigravity.google/terms>. It is
//! therefore only done when the user wants it, and only `agy` ever uses the token.
use crate::AntigravityHarnessPlugin;
use bcode_machine_models::{
    PlacedFile,
    agent::{
        self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackRequest,
        PackedSettings, PackedSignIn, SettingsRequest, SignInState, SignInWay,
    },
    agent_check::{self, SignInCheck, SignInChecks},
    agent_share::{self, SignInShare, SignInShares},
};
use bmux_plugin_sdk::author::{self, Call};
use serde_json::{Value, json};
use std::{
    future::{Future, ready},
    io::ErrorKind,
    path::Path,
    process::Stdio,
    time::Duration,
};

const HARNESS: &str = "antigravity";
/// Below the home directory.
const SETTINGS: &str = ".gemini/antigravity-cli/settings.json";
/// Where a machine without an open keyring has the sign-in.
const TOKEN: &str = "$HOME/.gemini/antigravity-cli/antigravity-oauth-token-unified";
/// How many bytes that may have. It has less than one KiB in version 1.6.5.
const MOST: u64 = 16 * 1024;
/// Whether somebody is signed in on a machine, as the program itself tells.
const CHECK: &str = "agy login --status";
/// How long the program may take to say whether somebody is signed in.
const LIMIT: Duration = Duration::from_secs(8);

fn failed(error: impl std::fmt::Display) -> author::Error {
    author::Error::service("sign_in_failed", error.to_string())
}

/// Whether somebody is signed in here, as the program itself tells.
async fn state(program: &Path) -> SignInState {
    let mut command = tokio::process::Command::new(program);
    command
        .args(["login", "--status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(LIMIT, command.status()).await {
        Ok(Ok(status)) if status.success() => SignInState::SignedIn,
        Ok(Ok(_)) => SignInState::SignedOut,
        Ok(Err(error)) if error.kind() == ErrorKind::NotFound => SignInState::SignedOut,
        Ok(Err(_)) | Err(_) => SignInState::Unknown,
    }
}

fn found(state: SignInState) -> FoundSignIn {
    FoundSignIn {
        name: HARNESS.to_owned(),
        title: "Google sign-in of Antigravity".to_owned(),
        harnesses: vec![HARNESS.to_owned()],
        state,
        reason: Some(
            "it is made on a machine itself, as Antigravity has no way to bring the one of this \
             computer there"
                .to_owned(),
        ),
        account: None,
        ends_at: None,
        fingerprint: None,
        sign_in: Some("agy login".to_owned()),
        sign_in_there: Some("agy login --no-browser".to_owned()),
        ways: Vec::new(),
    }
}

/// Have a machine use the sign-in that was made on another one, which is in the file `shared`. That
/// came from a machine, so that it is only taken when it is what `agy` writes.
fn shared_sign_in(directory: &Path) -> author::Result<PackedSignIn> {
    // Never with what is in it.
    let unknown = || failed("the file is not the sign-in that Antigravity writes");
    let text = std::fs::read_to_string(directory.join("shared")).map_err(|_| unknown())?;
    if text.len() as u64 > MOST {
        return Err(unknown());
    }
    let whole: Value = serde_json::from_str(&text).map_err(|_| unknown())?;
    let part = |name: &str| whole["token"][name].as_str().filter(|part| is_token(part));
    let (Some(_), Some(refresh)) = (part("access_token"), part("refresh_token")) else {
        return Err(unknown());
    };
    // It stays the same when the rest is renewed.
    std::fs::write(directory.join("refresh"), refresh).map_err(failed)?;
    let file = PlacedFile {
        name: "shared",
        target: TOKEN,
        identity: Some("refresh"),
    };
    let marker = format!("{TOKEN}-session");
    Ok(PackedSignIn {
        // An empty file beside it belongs to it. Whoever signed in there keeps both.
        place: format!(
            "set -e\numask 077\n(\n{}\n)\n\
             if [ -e \"$SIGN_IN_DIRECTORY/shared.placed\" ] && [ ! -e \"{marker}\" ]; then\n\
             : >\"{marker}\"\nfi\n",
            file.place()
        ),
        remove: format!(
            "(\n{}\n) || exit 1\nif [ ! -e \"{TOKEN}\" ]; then rm -f \"{marker}\"; fi\n",
            file.remove()
        ),
        check: Some(format!("command -v agy >/dev/null 2>&1 || exit 3\n{CHECK}")),
        renew_by: None,
    })
}

/// Whether this can be part of a token. Nothing else is searched for or written there.
fn is_token(text: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte);
    !text.is_empty() && text.bytes().all(plain)
}

/// Write the model, which is all that machines get of the settings.
fn shared_settings(home: &Path, directory: &Path) -> author::Result<PackedSettings> {
    let settings = std::fs::read_to_string(home.join(SETTINGS)).unwrap_or_default();
    let settings: Value = serde_json::from_str(&settings).unwrap_or_default();
    let Some(model) = settings["model"].as_str() else {
        return Ok(PackedSettings { packed: None });
    };
    let text = json!({ "model": model }).to_string();
    std::fs::write(directory.join("settings.json"), text).map_err(failed)?;
    let target = format!("$HOME/{SETTINGS}");
    let file = PlacedFile {
        name: "settings.json",
        target: &target,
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

impl agent::v1::AgentSignIn for AntigravityHarnessPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<AgentDescription>> + Send {
        ready(Ok(AgentDescription {
            programs: vec![AgentProgram {
                harness: HARNESS.to_owned(),
                title: "Antigravity".to_owned(),
                there: "command -v agy".to_owned(),
                install: Some(
                    "set -e\nscript=$(curl -fsSL https://antigravity.google/cli/install.sh)\n\
                     printf '%s\\n' \"$script\" | bash"
                        .to_owned(),
                ),
                by_hand: Some(
                    "https://antigravity.google/docs/cli/install says how to install it".to_owned(),
                ),
            }],
        }))
    }

    async fn find(&self, _cx: &Call) -> author::Result<FoundSignIns> {
        Ok(FoundSignIns {
            sign_ins: vec![found(state("agy".as_ref()).await)],
        })
    }

    fn pack(
        &self,
        _cx: &Call,
        request: PackRequest,
    ) -> impl Future<Output = author::Result<PackedSignIn>> + Send {
        ready(if request.way == SignInWay::Copy {
            shared_sign_in(Path::new(&request.directory))
        } else {
            Err(failed("Antigravity can only use a copy on a machine"))
        })
    }

    fn settings(
        &self,
        _cx: &Call,
        request: SettingsRequest,
    ) -> impl Future<Output = author::Result<PackedSettings>> + Send {
        ready(
            std::env::home_dir()
                .ok_or_else(|| failed("the home directory is unknown"))
                .and_then(|home| shared_settings(&home, Path::new(&request.directory))),
        )
    }
}

impl agent_check::v1::AgentSignInCheck for AntigravityHarnessPlugin {
    fn checks(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInChecks>> + Send {
        ready(Ok(SignInChecks {
            checks: vec![SignInCheck {
                name: HARNESS.to_owned(),
                check: CHECK.to_owned(),
            }],
        }))
    }
}

impl agent_share::v1::AgentSignInShare for AntigravityHarnessPlugin {
    fn shares(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInShares>> + Send {
        ready(Ok(SignInShares {
            shares: vec![SignInShare {
                name: HARNESS.to_owned(),
                file: TOKEN.to_owned(),
                most: MOST,
                risk: "Google does not say whether it allows that".to_owned(),
            }],
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[tokio::test]
    async fn the_program_tells_whether_somebody_is_signed_in() {
        let directory = tempfile::tempdir().expect("directory");
        let program = directory.path().join("agy");
        assert_eq!(state(&program).await, SignInState::SignedOut);
        for (text, expected) in [
            ("[ \"$*\" = \"login --status\" ]", SignInState::SignedIn),
            ("exit 1", SignInState::SignedOut),
        ] {
            let new = directory.path().join("new");
            std::fs::write(&new, format!("#!/bin/sh\n{text}\n")).expect("program");
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).expect("mode");
            std::fs::rename(&new, &program).expect("program");
            assert_eq!(state(&program).await, expected);
        }
        // Nothing of this computer is offered, and the user is told how to sign in there.
        let told = found(SignInState::SignedIn);
        assert!(told.ways.is_empty() && told.sign_in_there.is_some());
    }

    const SIGN_IN: &str = r#"{"token":{"access_token":"ya29.a-1_b","refresh_token":"1//0c-d_e","expiry":"2026-01-01T00:00:00Z"}}"#;

    /// Run one of the scripts as a machine does.
    fn run(home: &Path, pack: &Path, script: &str) {
        let status = std::process::Command::new("sh")
            .args(["-c", script])
            .env("HOME", home)
            .env("SIGN_IN_DIRECTORY", pack)
            .status();
        assert!(status.expect("shell").success(), "{script}");
    }

    #[test]
    fn a_sign_in_of_a_machine_is_placed_and_taken_back_on_others() {
        let home = tempfile::tempdir().expect("directory");
        let pack = tempfile::tempdir().expect("directory");
        let (home, pack) = (home.path(), pack.path());
        std::fs::write(pack.join("shared"), SIGN_IN).expect("shared");
        let packed = shared_sign_in(pack).expect("packed");
        for script in [&packed.place, &packed.remove] {
            assert!(!script.contains("ya29") && !script.contains("1//0c"));
        }
        let token = home.join(TOKEN.strip_prefix("$HOME/").expect("below it"));
        let marker = token.with_file_name("antigravity-oauth-token-unified-session");
        let read = || std::fs::read_to_string(&token).ok();
        run(home, pack, &packed.place);
        run(home, pack, &packed.place);
        assert_eq!(read().as_deref(), Some(SIGN_IN));
        for file in [&token, &marker] {
            let mode = std::fs::metadata(file).expect("file").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // `agy` renewed it, so that it is still the same.
        std::fs::write(&token, SIGN_IN.replace("ya29.a", "ya29.z")).expect("renewed");
        run(home, pack, &packed.remove);
        assert!(read().is_none() && !marker.exists());

        // Somebody signed in there, before or after.
        let own = SIGN_IN.replace("1//0c", "1//0x");
        for is_before in [true, false] {
            if !is_before {
                run(home, pack, &packed.place);
            }
            std::fs::create_dir_all(token.parent().expect("directory")).expect("directory");
            std::fs::write(&token, &own).expect("own");
            std::fs::write(&marker, "").expect("own");
            if is_before {
                run(home, pack, &packed.place);
            }
            run(home, pack, &packed.remove);
            assert_eq!(read().as_deref(), Some(&*own));
            assert!(marker.exists());
            std::fs::remove_file(&token).expect("removed");
            std::fs::remove_file(&marker).expect("removed");
        }
    }

    #[test]
    fn only_what_antigravity_writes_is_taken_from_a_machine() {
        let pack = tempfile::tempdir().expect("directory");
        let quoted = SIGN_IN.replace("1//0c-d_e", "$(touch x)");
        let large = format!("{SIGN_IN}{}", " ".repeat(20_000));
        for text in [
            "",
            "secret-text",
            "{}",
            r#"{"token":"secret-text"}"#,
            r#"{"token":{"access_token":"secret-text"}}"#,
            r#"{"token":{"access_token":"secret-text","refresh_token":""}}"#,
            &quoted,
            &large,
        ] {
            std::fs::write(pack.path().join("shared"), text).expect("shared");
            let error = shared_sign_in(pack.path()).expect_err("refused");
            assert!(!format!("{error:?}").contains("secret-text"));
        }
        assert!(!pack.path().join("refresh").exists());
    }

    #[test]
    fn only_the_model_of_the_settings_is_shared() {
        let home = tempfile::tempdir().expect("directory");
        let pack = tempfile::tempdir().expect("directory");
        let nothing = shared_settings(home.path(), pack.path()).expect("nothing");
        assert!(nothing.packed.is_none());
        let settings = home.path().join(SETTINGS);
        std::fs::create_dir_all(settings.parent().expect("directory")).expect("directory");
        let text = r#"{"model":"large","mcpServers":{"x":{"env":{"TOKEN":"secret"}}}}"#;
        std::fs::write(&settings, text).expect("settings");
        let packed = shared_settings(home.path(), pack.path()).expect("packed");
        assert!(packed.packed.is_some());
        let text = std::fs::read_to_string(pack.path().join("settings.json")).expect("settings");
        assert_eq!(text, r#"{"model":"large"}"#);
    }
}
