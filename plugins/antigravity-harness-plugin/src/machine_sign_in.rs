//! What machines can have of Antigravity: its program and its model, and no sign-in.
//!
//! Google documents a sign-in in the system's keyring and one without a browser on a machine itself,
//! and no way to move one: <https://antigravity.google/docs/cli/install>. Its terms restrict the use
//! of the token outside its own programs: <https://antigravity.google/terms>.
use crate::AntigravityHarnessPlugin;
use bcode_machine_models::{
    PlacedFile,
    agent::{
        self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackRequest,
        PackedSettings, PackedSignIn, SettingsRequest, SignInState,
    },
    agent_check::{self, SignInCheck, SignInChecks},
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
            "Antigravity has no way to move it to a machine, and Google's terms restrict its use \
             outside Antigravity"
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
        _request: PackRequest,
    ) -> impl Future<Output = author::Result<PackedSignIn>> + Send {
        ready(Err(failed(
            "the sign-in of Antigravity cannot be used on a machine",
        )))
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
                check: "agy login --status".to_owned(),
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
        // Nothing is offered, and the user is told how to sign in there.
        let told = found(SignInState::SignedIn);
        assert!(told.ways.is_empty() && told.sign_in_there.is_some());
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
