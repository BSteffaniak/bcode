//! One request to Oracle Cloud, which the user's `oci` command signs and sends.
//!
//! All go through `oci raw-request`: only that takes a retry token, and its answers are those of the
//! service. What a request holds is given as a private file and never as an argument.
use crate::settings::{Login, NOT_SIGNED_IN, Settings};
use bcode_machine_models::Refused;
use serde_json::Value;
use std::{
    io::{Read, Write as _},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

pub const NOT_FOUND: &str = "machine_not_found";
/// The code when the service does not tell whether something is gone or may not be seen.
const MISSING_OR_HIDDEN: &str = "oracle_not_found";
pub const UNSUPPORTED: &str = "machine_unsupported";
pub const FAILED: &str = "oracle_failed";
/// The code when the command is not installed.
pub const MISSING: &str = "oracle_missing";
/// How long one request may take.
const LONGEST: Duration = Duration::from_secs(60);

/// Why an operation failed.
#[derive(Clone, Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
    /// Why nothing was made or changed. Absent when that is not certain.
    pub refused: Option<Refused>,
    /// When to ask again, in seconds.
    pub retry_after: Option<u64>,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            refused: None,
            retry_after: None,
        }
    }

    /// For what certainly did nothing.
    pub fn because(self, refused: Refused) -> Self {
        Self {
            refused: Some(refused),
            ..self
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(FAILED, message)
    }

    pub fn unexpected() -> Self {
        Self::failed("Oracle Cloud gave an unexpected answer")
    }

    /// Something is not there, or the sign-in lacks the right to it. The service does not say which.
    pub fn is_missing(&self) -> bool {
        self.code == MISSING_OR_HIDDEN
    }

    /// The machine does not exist, for certain.
    pub fn is_gone(&self) -> bool {
        self.code == NOT_FOUND
    }
}

/// What is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

impl Method {
    pub const fn word(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

/// One request. It has no `Debug`, as the body of a new machine holds its host key.
pub struct Request<'a> {
    pub method: Method,
    pub address: &'a str,
    pub body: Option<Value>,
    /// The service does the same thing only once for a token.
    pub token: Option<&'a str>,
    /// Nothing may be sent after that.
    pub end: Option<SystemTime>,
}

/// What the service said when it did not refuse.
#[derive(Debug)]
pub struct Answer {
    pub data: Value,
    /// Where the list goes on.
    pub next: Option<String>,
}

/// What sends requests. Tests have a stand-in for the service here.
pub trait Service: Send + Sync {
    /// Send a request once.
    ///
    /// # Errors
    /// When it was refused, or when it is not known what became of it.
    fn send(&self, request: Request<'_>) -> Result<Answer, Failure>;
}

/// The installed `oci` command with one of its sign-ins.
pub struct Oci {
    pub program: PathBuf,
    pub config_file: PathBuf,
    pub profile: Option<String>,
    pub is_session: bool,
}

impl Oci {
    pub fn new(program: PathBuf, config_file: PathBuf, settings: &Settings, login: &Login) -> Self {
        Self {
            program,
            config_file,
            profile: settings.profile.clone(),
            is_session: login.is_session,
        }
    }

    fn command(&self, request: &Request<'_>) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(["raw-request", "--http-method", request.method.word()])
            .args(["--target-uri", request.address])
            // What the user set for reading its answers must not change them.
            .args(["--output", "json"])
            .args(["--connection-timeout", "10", "--read-timeout", "50"])
            .arg("--config-file")
            .arg(&self.config_file)
            .env("OCI_CLI_SUPPRESS_FILE_PERMISSIONS_WARNING", "True")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if request.method != Method::Get {
            // After a lost answer it would ask again by itself.
            command.arg("--no-retry");
        }
        if let Some(profile) = &self.profile {
            command.args(["--profile", profile]);
        }
        if self.is_session {
            command.args(["--auth", "security_token"]);
        }
        if let Some(token) = request.token {
            let headers = serde_json::json!({ "opc-retry-token": token });
            command.args(["--request-headers", &headers.to_string()]);
        }
        command
    }
}

impl Service for Oci {
    fn send(&self, request: Request<'_>) -> Result<Answer, Failure> {
        let nothing_sent = |error: std::io::Error| {
            let message = format!("could not ask Oracle Cloud: {error}");
            Failure::failed(message).because(Refused::Down)
        };
        let mut command = self.command(&request);
        // Only this user can read it, and it is gone when the command ended.
        let body = request.body.as_ref().map(|content| {
            let mut file = tempfile::NamedTempFile::new()?;
            serde_json::to_writer(&mut file, content)?;
            file.flush()?;
            Ok(file)
        });
        let body = body.transpose().map_err(nothing_sent)?;
        if let Some(file) = &body {
            command.arg("--request-body");
            command.arg(format!("file://{}", file.path().display()));
        }
        let left = request.end.map_or(LONGEST, |end| {
            let left = end.duration_since(SystemTime::now());
            left.unwrap_or_default().min(LONGEST)
        });
        let child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Failure::new(MISSING, INSTALL).because(Refused::Impossible)
            } else {
                let message = format!("could not run {}: {error}", self.program.display());
                Failure::failed(message).because(Refused::Impossible)
            }
        })?;
        let output = finished(child, Instant::now() + left)
            .map_err(|error| Failure::failed(format!("could not wait for oci: {error}")))?
            .ok_or_else(|| Failure::failed("the oci command took too long"))?;
        drop(body);
        if !output.status.success() {
            return Err(broken(&String::from_utf8_lossy(&output.stderr)));
        }
        let told = serde_json::from_slice(&output.stdout).map_err(|_| Failure::unexpected())?;
        read(told)
    }
}

pub const INSTALL: &str = "install Oracle's `oci` command, see \
     https://docs.oracle.com/iaas/Content/API/SDKDocs/cliinstall.htm";

/// What the command said when it got no answer of the service.
fn broken(error: &str) -> Failure {
    let signed_out = [
        "ConfigFileNotFound",
        "ProfileNotFound",
        "InvalidConfig",
        "Could not find config file",
        "InvalidPrivateKey",
        "security_token",
    ];
    if signed_out.iter().any(|word| error.contains(word)) {
        return Failure::new(NOT_SIGNED_IN, SIGNED_OUT).because(Refused::Impossible);
    }
    if error.contains("No such option") || error.contains("no such option") {
        let message = "the installed oci command is too old; update it";
        return Failure::failed(message).because(Refused::Impossible);
    }
    if error.contains("timed out") || error.contains("Connection") {
        return Failure::failed("Oracle Cloud did not answer");
    }
    Failure::failed("the oci command failed; `oci iam region list` shows why")
}

pub const SIGNED_OUT: &str =
    "Oracle Cloud does not accept the sign-in of oci; use `bcode machine login oracle`";

/// The answer of the service, or its refusal, in what `raw-request` prints.
pub fn read(mut told: Value) -> Result<Answer, Failure> {
    let status = told["status"].as_str().and_then(|status| {
        let number = status.split(' ').next()?;
        number.parse::<u16>().ok()
    });
    let status = status.ok_or_else(Failure::unexpected)?;
    let header = |name: &str| {
        let headers = told["headers"].as_object()?;
        let mut headers = headers.iter();
        let (_, value) = headers.find(|(key, _)| key.eq_ignore_ascii_case(name))?;
        value.as_str().map(str::to_owned)
    };
    if (200..300).contains(&status) {
        let next = header("opc-next-page").filter(|next| !next.is_empty());
        let data = told["data"].take();
        return Ok(Answer { data, next });
    }
    let retry_after = header("retry-after").and_then(|seconds| seconds.parse().ok());
    let code = told["data"]["code"].as_str().unwrap_or_default();
    let message = told["data"]["message"].as_str().unwrap_or_default();
    Err(Failure {
        retry_after,
        ..refused(status, code, message)
    })
}

/// What a refusal means. Only what is certain says that nothing was made.
fn refused(status: u16, code: &str, message: &str) -> Failure {
    let small = message.to_ascii_lowercase();
    // It comes as an internal error.
    if small.contains("out of host capacity") || code.contains("OutOfHostCapacity") {
        return Failure::failed(FULL).because(Refused::Full);
    }
    let says = if message.is_empty() {
        format!("Oracle Cloud refused it with {status} {code}")
    } else {
        format!("Oracle Cloud says: {}", plain(message))
    };
    match (status, code) {
        (401, _) => Failure::new(NOT_SIGNED_IN, SIGNED_OUT).because(Refused::Impossible),
        (404, _) => Failure::new(
            MISSING_OR_HIDDEN,
            "Oracle Cloud says that this is not there, or that the sign-in of oci lacks the right to it",
        )
        .because(Refused::Impossible),
        (_, "LimitExceeded" | "QuotaExceeded") | (429, _) => {
            Failure::failed(says).because(Refused::Limit)
        }
        // A conflict may be one with what is being made.
        (408 | 409, _) => Failure::failed(says),
        (400..=499, _) => Failure::failed(says).because(Refused::Impossible),
        _ => Failure::failed(says),
    }
}

pub const FULL: &str = "Oracle has no free place for such a machine in your region now, which is \
     usual; it may have one later";

/// Text of the service in one line.
fn plain(text: &str) -> String {
    let text = text.replace(char::is_control, " ");
    text.chars().take(300).collect()
}

/// What a command printed until it ended, or nothing when it had to be stopped.
fn finished(mut child: Child, end: Instant) -> std::io::Result<Option<Output>> {
    // What it prints is read meanwhile, or it would wait for that.
    let (stdout, stderr) = (reading(child.stdout.take()), reading(child.stderr.take()));
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= end {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(Some(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    }))
}

fn reading(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(mut pipe) = pipe {
            // What was read until then counts.
            let _ = pipe.read_to_end(&mut text);
        }
        text
    })
}

/// A value for the query of an address.
pub fn encoded(value: &str) -> String {
    use std::fmt::Write as _;
    value.bytes().fold(String::new(), |mut text, byte| {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            text.push(char::from(byte));
        } else {
            let _ = write!(text, "%{byte:02X}");
        }
        text
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// An `oci` that shows its arguments and the body, and answers with this.
    fn fake(answer: &str) -> (Oci, tempfile::TempDir) {
        let directory = tempfile::tempdir().expect("directory");
        let program = directory.path().join("oci");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >\"$0.args\"\nfor word; do case $word in file://*) \
             path=${{word#file://}}; echo \"$path\" >\"$0.path\"; cp \"$path\" \"$0.body\";; \
             esac; done\n{answer}\n"
        );
        // Another process writes it, as one that is open for writing cannot run.
        let written = Command::new("sh")
            .args(["-c", r#"printf %s "$1" >"$0" && chmod 755 "$0""#])
            .args([program.as_os_str(), script.as_ref()])
            .status();
        assert!(written.expect("shell").success());
        let oci = Oci {
            program,
            config_file: directory.path().join("config"),
            profile: Some("work".to_owned()),
            is_session: true,
        };
        (oci, directory)
    }

    fn post(end: Option<SystemTime>) -> Request<'static> {
        Request {
            method: Method::Post,
            address: "https://example.invalid/instances",
            body: Some(serde_json::json!({ "secret": "hidden" })),
            token: Some("a1"),
            end,
        }
    }

    #[test]
    fn a_body_is_a_private_file_that_does_not_stay() {
        let (oci, directory) =
            fake(r#"echo '{"status":"200 OK","headers":{"Opc-Next-Page":"p2"},"data":[1]}'"#);
        let answer = oci.send(post(None)).expect("answer");
        assert_eq!(answer.data, serde_json::json!([1]));
        assert_eq!(answer.next.as_deref(), Some("p2"));
        let read = |name: &str| {
            let text = std::fs::read_to_string(directory.path().join(name));
            text.expect("noted").trim().to_owned()
        };
        assert_eq!(read("oci.body"), r#"{"secret":"hidden"}"#);
        assert!(!std::path::Path::new(&read("oci.path")).exists());
        let args = read("oci.args");
        assert!(!args.contains("hidden"));
        for words in [
            "raw-request --http-method POST --target-uri https://example.invalid/instances",
            "--no-retry",
            "--profile work",
            "--auth security_token",
            r#"--request-headers {"opc-retry-token":"a1"}"#,
        ] {
            assert!(args.contains(words), "{words} in {args}");
        }
    }

    #[test]
    fn a_command_without_an_answer_leaves_open_what_happened() {
        let (oci, _directory) = fake("echo 'The request timed out.' >&2; exit 1");
        let failure = oci.send(post(None)).expect_err("no answer");
        assert_eq!(failure.refused, None);
        let (oci, _directory) = fake("exec sleep 30");
        let started = Instant::now();
        let end = SystemTime::now() + Duration::from_secs(1);
        let failure = oci.send(post(Some(end))).expect_err("too slow");
        assert_eq!(failure.refused, None);
        assert!(started.elapsed() < Duration::from_secs(15));
        let (oci, _directory) =
            fake("echo 'ConfigFileNotFound: Could not find config file' >&2; exit 1");
        let failure = oci.send(post(None)).expect_err("signed out");
        assert_eq!(failure.code, NOT_SIGNED_IN);
        let (mut oci, _directory) = fake("");
        oci.program = "/nonexistent/oci".into();
        let failure = oci.send(post(None)).expect_err("not installed");
        assert_eq!(
            (failure.code, failure.refused),
            (MISSING, Some(Refused::Impossible))
        );
    }

    #[test]
    fn only_what_the_service_refuses_is_certain() {
        let told = |status: &str, code: &str, message: &str| {
            let told = serde_json::json!({
                "status": status, "headers": { "Retry-After": "7" },
                "data": { "code": code, "message": message },
            });
            read(told).expect_err("refused")
        };
        let internal = "500 Internal Server Error";
        for (status, code, message, refused) in [
            (
                internal,
                "InternalError",
                "Out of host capacity.",
                Some(Refused::Full),
            ),
            (internal, "InternalError", "Something broke", None),
            ("503 Service Unavailable", "ServiceUnavailable", "", None),
            (
                "400 Bad Request",
                "LimitExceeded",
                "too many",
                Some(Refused::Limit),
            ),
            (
                "400 Bad Request",
                "InvalidParameter",
                "no",
                Some(Refused::Impossible),
            ),
            ("409 Conflict", "InvalidatedRetryToken", "", None),
            (
                "429 Too Many Requests",
                "TooManyRequests",
                "",
                Some(Refused::Limit),
            ),
            (
                "401 Unauthorized",
                "NotAuthenticated",
                "",
                Some(Refused::Impossible),
            ),
        ] {
            let failure = told(status, code, message);
            assert_eq!(failure.refused, refused, "{status} {code} {message}");
            assert_eq!(failure.retry_after, Some(7));
        }
        let missing = told("404 Not Found", "NotAuthorizedOrNotFound", "");
        assert!(missing.is_missing() && !missing.is_gone());
        assert_eq!(encoded("Canonical Ubuntu/é"), "Canonical%20Ubuntu%2F%C3%A9");
    }
}
