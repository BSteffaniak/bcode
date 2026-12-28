//! Asking GitHub with the `gh` command and the sign-in that it has.
use serde::de::DeserializeOwned;
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncWriteExt as _, process::Command};

pub const NOT_FOUND: &str = "machine_not_found";
pub const UNSUPPORTED: &str = "machine_unsupported";
/// The code of a failure that installing `gh` solves.
pub const MISSING: &str = "gh_missing";
/// The code of a failure that a sign-in solves.
pub const NOT_SIGNED_IN: &str = "gh_signed_out";
/// The code of a refusal to spend money, or more than there is.
pub const NOT_PAID: &str = "codespaces_not_paid";

/// How long GitHub may take for one answer.
pub const LIMIT: Duration = Duration::from_mins(1);

/// Why an operation failed.
#[derive(Clone, Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
    /// What GitHub answered, as a status of HTTP.
    pub status: Option<u16>,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            status: None,
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new("codespaces_failed", message)
    }

    pub fn gone() -> Self {
        Self::new(NOT_FOUND, "that machine no longer exists")
    }

    pub fn unexpected() -> Self {
        Self::failed("GitHub gave an unexpected answer")
    }
}

/// The `gh` command of this computer.
pub struct Gh {
    pub program: PathBuf,
}

impl Gh {
    /// What `gh` is signed in with. It knows that without asking GitHub.
    pub async fn token(&self) -> Result<String, Failure> {
        let args = ["auth", "token", "--hostname", "github.com"];
        let token = self.run(&args, None, LIMIT).await;
        let token = token.map_err(|failure| match failure.code {
            MISSING => failure,
            _ => Failure::new(NOT_SIGNED_IN, "gh is not signed in"),
        })?;
        Ok(token.trim().to_owned())
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Failure> {
        parsed(&self.call("GET", path, None, LIMIT).await?)
    }

    /// Call GitHub's API once.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&serde_json::Value>,
        limit: Duration,
    ) -> Result<String, Failure> {
        let mut args = vec!["api", "--hostname", "github.com", "--method", method, path];
        if body.is_some() {
            args.extend(["--input", "-"]);
        }
        let body = body.map(ToString::to_string);
        self.run(&args, body.as_deref(), limit).await
    }

    /// Run `gh`, and stop it when it takes longer than `limit`.
    pub async fn run(
        &self,
        args: &[&str],
        input: Option<&str>,
        limit: Duration,
    ) -> Result<String, Failure> {
        run(&self.program, args, input, limit).await
    }
}

/// Run `gh`, or what uses it to connect, and stop it when it takes longer than `limit`.
pub async fn run(
    program: &Path,
    args: &[&str],
    input: Option<&str>,
    limit: Duration,
) -> Result<String, Failure> {
    let missing = |error: std::io::Error| match error.kind() {
        ErrorKind::NotFound => Failure::new(
            MISSING,
            "install GitHub's `gh` command, see https://cli.github.com",
        ),
        _ => Failure::failed(format!("could not run {}: {error}", program.display())),
    };
    let mut child = Command::new(program)
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(missing)?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that ends without reading its input reports its own failure.
        let _ = stdin.write_all(input.unwrap_or_default().as_bytes()).await;
    }
    let output = tokio::time::timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| Failure::failed("GitHub took too long to answer"))?
        .map_err(missing)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(failure(&String::from_utf8_lossy(&output.stderr)))
}

/// What `gh` says when it fails.
fn failure(error: &str) -> Failure {
    let status = error
        .split_once("(HTTP ")
        .and_then(|(_, rest)| rest.split_once(')')?.0.parse().ok());
    // It names a right that its sign-in lacks. GitHub answers 404 for some of these.
    if let Some((_, rest)) = error.split_once("operation needs the \"")
        && let Some((scope, _)) = rest.split_once('"')
    {
        return Failure {
            status,
            ..Failure::new(
                NOT_SIGNED_IN,
                format!(
                    "the sign-in of gh lacks the right `{scope}`; use `bcode machine login codespaces`"
                ),
            )
        };
    }
    let reason = error.lines().map(str::trim).find(|line| !line.is_empty());
    let reason = reason.unwrap_or("the gh command failed");
    let code = match status {
        Some(404) => NOT_FOUND,
        _ => "codespaces_failed",
    };
    Failure {
        status,
        ..Failure::new(code, reason.trim_start_matches("gh: "))
    }
}

pub fn parsed<T: DeserializeOwned>(text: &str) -> Result<T, Failure> {
    serde_json::from_str(text).map_err(|_| Failure::unexpected())
}
