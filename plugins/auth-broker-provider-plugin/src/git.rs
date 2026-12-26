//! Lets Git on this device reach GitHub with short-lived tokens from the broker.
use crate::{Failure, connect::quoted, device::Device};
use std::{path::Path, process::Command};

/// The Git setting that names credential commands for GitHub only.
const SETTING: &str = "credential.https://github.com.helper";
const FAILED: Failure = "git_settings_failed";

/// Whether Git asks for credentials of `https://github.com`.
fn asks_for_github(question: &str) -> bool {
    let has = |line: &str| question.lines().any(|candidate| candidate == line);
    has("protocol=https") && has("host=github.com")
}

/// Answer one question of Git's credential protocol. Anything but a GitHub lookup gets no answer,
/// so Git goes on to its other helpers.
///
/// # Errors
/// * The broker gives this device no token
pub async fn answer(
    device: &Device,
    credential: &str,
    operation: &str,
    question: &str,
) -> Result<String, Failure> {
    if operation != "get" || !asks_for_github(question) {
        return Ok(String::new());
    }
    let token = device.service_token(credential).await?;
    Ok(format!("username=x-access-token\npassword={token}\n"))
}

fn git(home: Option<&Path>, arguments: &[&str]) -> Result<(bool, String), Failure> {
    let mut command = Command::new("git");
    if let Some(home) = home {
        command.env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"));
    }
    let output = command
        .args(["config", "--global"])
        .args(arguments)
        .output()
        .map_err(|_| "git_unavailable")?;
    let text = String::from_utf8(output.stdout).map_err(|_| FAILED)?;
    Ok((output.status.success(), text))
}

/// Point Git at the broker for GitHub.
///
/// Credential helpers set before this are no longer asked about
/// GitHub. `device_file` and `program` are written as given, so pass absolute paths. `home`
/// replaces the user's Git settings, for tests.
///
/// # Errors
/// * Git is missing, or already has other credential settings for GitHub
/// * A path cannot be written into the settings
/// * Git's settings cannot be read as text or added to
pub fn connect(
    device_file: &Path,
    program: &Path,
    credential: &str,
    home: Option<&Path>,
) -> Result<(), Failure> {
    let text = |path: &Path| path.to_str().map(quoted).ok_or("unsupported_path");
    let helper = format!(
        "!{} auth-broker git-credential --device {} --credential {}",
        text(program)?,
        text(device_file)?,
        quoted(credential)
    );
    // The empty entry drops general helpers, which could answer with an expired token.
    let wanted = format!("\n{helper}\n");
    let (_, current) = git(home, &["--get-all", SETTING])?;
    if current == wanted {
        return Ok(());
    }
    if !current.is_empty() {
        return Err("tool_already_has_settings");
    }
    for value in ["", &helper] {
        if !git(home, &["--add", SETTING, value])?.0 {
            return Err(FAILED);
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_github_over_https_is_answered() {
        assert!(asks_for_github(
            "protocol=https\nhost=github.com\npath=a/b\n"
        ));
        for question in [
            "protocol=http\nhost=github.com\n",
            "protocol=https\nhost=github.com.example\n",
            "protocol=https\nhost=example\npath=host=github.com\n",
            "",
        ] {
            assert!(!asks_for_github(question), "{question}");
        }
    }

    #[test]
    fn git_runs_the_helper_and_keeps_settings_it_already_has() {
        let directory = tempfile::tempdir().expect("directory");
        let home = directory.path();
        let program = home.join("it's bcode");
        // Another process writes it: Linux does not run a program while any process has it open for
        // writing, and the ones other tests start would inherit that from this one.
        let written = Command::new("sh")
            .args(["-c", r#"printf '%s\n' "$1" >"$0" && chmod 700 "$0""#])
            .arg(&program)
            .arg("#!/bin/sh\necho username=x\necho \"password=$2-$6-$7\"")
            .status();
        assert!(written.expect("shell").success());
        let device = home.join("device.json");
        for _ in 0..2 {
            connect(&device, &program, "github", Some(home)).expect("connect");
        }
        assert_eq!(
            connect(&device, &program, "other", Some(home)),
            Err("tool_already_has_settings")
        );
        let mut child = Command::new("git")
            .args(["credential", "fill"])
            .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("git");
        std::io::Write::write_all(
            &mut child.stdin.take().expect("stdin"),
            b"protocol=https\nhost=github.com\n\n",
        )
        .expect("question");
        let answer = child.wait_with_output().expect("answer").stdout;
        let answer = String::from_utf8(answer).expect("text");
        assert!(
            answer.contains("password=git-credential-github-get"),
            "{answer}"
        );
    }
}
