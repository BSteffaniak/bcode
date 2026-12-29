//! What machines can have of Antigravity: its program, its model, and a sign-in that was made on one.
//!
//! Google documents a sign-in in the system's keyring and one without a browser on a machine itself:
//! <https://antigravity.google/docs/cli/install>. So nothing of this computer goes to a machine. Where
//! no keyring is open, `agy` keeps its sign-in in a file. That one also works on other machines, at the
//! same time, and each renews it by itself. Google does not say whether it allows this, and its terms
//! restrict the use of the token outside its own programs: <https://antigravity.google/terms>. It is
//! therefore only done when the user wants it, and only `agy` ever uses the token.
use crate::{
    AntigravityHarnessPlugin, candidates,
    store::{self, OVER_SSH, SignedIn},
    transport::{Clock, Launch},
};
use bcode_machine_models::{
    PlacedFile,
    agent::{
        self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackRequest,
        PackedSettings, PackedSignIn, SettingsRequest, SignInState, SignInWay,
    },
    agent_check::{self, SignInCheck, SignInChecks},
    agent_share::{self, SignInShare, SignInShares},
    agent_use::{self, SignInUse, SignInUses},
};
use bmux_plugin_sdk::author::{self, Call};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    future::{Future, ready},
    path::{Path, PathBuf},
};

const HARNESS: &str = "antigravity";
/// Below the home directory.
const SETTINGS: &str = ".gemini/antigravity-cli/settings.json";
/// Where a machine without an open keyring has the sign-in.
const TOKEN: &str = "$HOME/.gemini/antigravity-cli/antigravity-oauth-token-unified";
/// How many bytes that may have. It has less than one KiB in version 1.6.5.
const MOST: u64 = 16 * 1024;
/// The least length of a token. Those of version 1.6.5 have more than a hundred letters. A short one could
/// be a part of a file that is somebody's own.
const SHORTEST: usize = 40;

fn failed(error: impl std::fmt::Display) -> author::Error {
    author::Error::service("sign_in_failed", error.to_string())
}

/// Whether somebody is signed in on a machine, as the program itself tells. Bcode there finds the same, as
/// it looks like [`store::look`] and not only where this connection has it look.
fn check() -> String {
    asks("exit $keyring")
}

/// Whether `agy` there is signed in with its file, as Bcode uses it.
fn in_file() -> String {
    asks("exit 1")
}

/// Ask for the keyring and then for the file. `otherwise` is done unless the keyring is signed out, as
/// only 1 says: another failure says nothing of the sign-in.
fn asks(otherwise: &str) -> String {
    let (name, value) = OVER_SSH;
    format!(
        "command -v agy >/dev/null 2>&1 || exit 3\n\
         (unset SSH_CONNECTION SSH_CLIENT SSH_TTY; agy login --status)\n\
         keyring=$?\n\
         [ $keyring = 1 ] || {otherwise}\n\
         [ -e \"{TOKEN}\" ] || exit 1\n\
         {name}={value} agy login --status"
    )
}

/// Whether somebody is signed in here with the `agy` on this path, as the program itself tells.
fn state(path: &std::ffi::OsStr, home: Option<PathBuf>) -> SignInState {
    let mut programs = std::env::split_paths(path).filter(|directory| directory.is_absolute());
    let program = programs.find_map(|directory| {
        let program = directory.join(candidates::PROGRAM);
        program.is_file().then_some(program)
    });
    let Some(executable) = program else {
        return SignInState::SignedOut;
    };
    let Some(home) = home else {
        return SignInState::Unknown;
    };
    let launch = Launch {
        executable,
        gemini_dir: home.join(".gemini"),
        working_directory: home,
        timeout: store::LIMIT,
        clock: Clock::system(),
        instructions: None,
    };
    match store::look(&launch) {
        SignedIn::In(_) => SignInState::SignedIn,
        SignedIn::Out => SignInState::SignedOut,
        SignedIn::Unknown => SignInState::Unknown,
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

/// All that `agy` writes. Text that has to be the same as in the file is borrowed from it, which one with
/// an escape in it cannot be. A name that is there twice is refused.
#[derive(Deserialize, Serialize)]
struct SignIn<'a> {
    #[serde(borrow)]
    token: Secrets<'a>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    auth_method: Option<Plain<'a>>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    unified: Option<Plain<'a>>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    id_token_email: Option<Plain<'a>>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    tier_display_name: Option<Plain<'a>>,
    /// What a newer version writes too.
    #[serde(flatten, skip_serializing)]
    more: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize)]
struct Secrets<'a> {
    access_token: &'a str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_type: Option<&'a str>,
    refresh_token: &'a str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expiry: Option<&'a str>,
    #[serde(flatten, skip_serializing)]
    more: BTreeMap<String, Value>,
}

/// What is no secret.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Plain<'a> {
    Is(bool),
    Text(#[serde(borrow)] Cow<'a, str>),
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
    let sign_in: SignIn<'_> = serde_json::from_str(&text).map_err(|_| unknown())?;
    let token = &sign_in.token;
    if !is_token(token.access_token) || !is_token(token.refresh_token) {
        return Err(unknown());
    }
    if !sign_in.more.is_empty() || !token.more.is_empty() {
        return Err(failed(
            "Antigravity there writes more into its sign-in than this Bcode knows, so it is not used on \
             other machines. A newer Bcode may know it",
        ));
    }
    // Only what was read goes to other machines.
    let text = serde_json::to_string(&sign_in).map_err(|_| unknown())?;
    std::fs::write(directory.join("shared"), &text).map_err(failed)?;
    // It stays the same when the rest is renewed.
    std::fs::write(directory.join("refresh"), token.refresh_token).map_err(failed)?;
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
        check: Some(check()),
        renew_by: None,
    })
}

/// Whether this can be part of a token. Nothing else is searched for or written there.
fn is_token(text: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte);
    text.len() >= SHORTEST && text.bytes().all(plain)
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
        let here = || {
            let path = std::env::var_os("PATH").unwrap_or_default();
            state(&path, std::env::home_dir())
        };
        let here = self.runtime.run_blocking(here).await;
        Ok(FoundSignIns {
            sign_ins: vec![found(here.unwrap_or(SignInState::Unknown))],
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
                check: check(),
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

impl agent_use::v1::AgentSignInUse for AntigravityHarnessPlugin {
    fn uses(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInUses>> + Send {
        ready(Ok(SignInUses {
            uses: vec![SignInUse {
                name: HARNESS.to_owned(),
                in_file: in_file(),
            }],
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// Run a script of a machine there.
    fn told(script: &str, home: &Path, bin: &Path, over_ssh: bool) -> Option<i32> {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", script]).env_clear();
        command.env("HOME", home).env("PATH", bin);
        if over_ssh {
            command.env("SSH_CONNECTION", "1 2 3 4").env("SSH_TTY", "x");
        }
        command.status().expect("shell").code()
    }

    #[test]
    fn the_program_tells_whether_somebody_is_signed_in() {
        let home = tempfile::tempdir().expect("directory");
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).expect("bin");
        let here = || {
            let asked = state(bin.as_os_str(), Some(home.path().to_owned()));
            // Whoever asks a machine over SSH is told the same as Bcode there.
            let expected = match asked {
                SignInState::SignedIn => Some(0),
                SignInState::SignedOut if bin.join("agy").exists() => Some(1),
                SignInState::SignedOut => Some(3),
                _ => Some(2),
            };
            for over_ssh in [true, false] {
                assert_eq!(
                    told(&check(), home.path(), &bin, over_ssh),
                    expected,
                    "{asked:?}"
                );
            }
            asked
        };
        assert_eq!(here(), SignInState::SignedOut);
        // Like `agy`, with a file in the place of the keyring.
        let program = format!(
            "#!/bin/sh\n[ \"$*\" = 'login --status' ] && [ ! -e \"$HOME/.gemini/broken\" ] || exit 2\n\
             if [ -n \"$SSH_CONNECTION$SSH_CLIENT$SSH_TTY\" ]; then test -s \"{TOKEN}\"; \
             else test -e \"$HOME/.gemini/keyring\"; fi\n"
        );
        std::fs::write(bin.join("new"), program).expect("program");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join("new"), mode).expect("mode");
        std::fs::rename(bin.join("new"), bin.join("agy")).expect("program");
        assert_eq!(here(), SignInState::SignedOut);
        let token = home
            .path()
            .join(TOKEN.strip_prefix("$HOME/").expect("below it"));
        std::fs::create_dir_all(token.parent().expect("directory")).expect("directory");
        std::fs::write(&token, "").expect("one that ended");
        assert_eq!(here(), SignInState::SignedOut);
        std::fs::write(&token, SIGN_IN).expect("token");
        assert_eq!(here(), SignInState::SignedIn);
        let is_file_used = || told(&in_file(), home.path(), &bin, true) == Some(0);
        assert!(is_file_used());
        // An old file beside a keyring is not what is used.
        std::fs::write(home.path().join(".gemini/keyring"), "").expect("keyring");
        assert!(here() == SignInState::SignedIn && !is_file_used());
        let broken = home.path().join(".gemini/broken");
        std::fs::write(&broken, "").expect("broken");
        assert!(here() == SignInState::Unknown && !is_file_used());
        std::fs::remove_file(broken).expect("repaired");
        std::fs::remove_file(&token).expect("removed");
        assert_eq!(here(), SignInState::SignedIn);
        // Nothing of this computer is offered, and the user is told how to sign in there.
        let told = found(SignInState::SignedIn);
        assert!(told.ways.is_empty() && told.sign_in_there.is_some());
    }

    const SIGN_IN: &str = r#"{"token":{"access_token":"ya29.a-1_b0123456789012345678901234567890123456789","token_type":"Bearer","refresh_token":"1//0c-d_e0123456789012345678901234567890123456789","expiry":"2026-01-01T00:00:00Z"},"auth_method":"consumer","unified":true,"id_token_email":"a@example.com","tier_display_name":"One & more"}"#;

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
            // A short one could be in any file.
            &SIGN_IN.replace(
                "1//0c-d_e0123456789012345678901234567890123456789",
                "1//0c-d_e",
            ),
            &quoted,
            &large,
            // Others may read the first, the last, or another name.
            &SIGN_IN.replace("\"expiry\"", "\"refresh_token\""),
            &SIGN_IN.replace("\"unified\"", "\"token\""),
            &SIGN_IN.replace("1//0c", "1\\/\\/0c"),
            &SIGN_IN.replace("ya29", "\\u0079a29"),
        ] {
            std::fs::write(pack.path().join("shared"), text).expect("shared");
            let error = shared_sign_in(pack.path()).expect_err("refused");
            assert!(!format!("{error:?}").contains("secret-text"));
        }
        assert!(!pack.path().join("refresh").exists());
        for text in [
            SIGN_IN.replace("{\"token\"", "{\"new\":[1],\"token\""),
            SIGN_IN.replace("{\"access", "{\"new\":\"secret-text\",\"access"),
        ] {
            std::fs::write(pack.path().join("shared"), text).expect("shared");
            let error = shared_sign_in(pack.path()).expect_err("newer");
            let error = format!("{error:?}");
            assert!(error.contains("than this Bcode knows"), "{error}");
            assert!(!error.contains("secret-text"));
        }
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
