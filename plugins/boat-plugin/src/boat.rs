//! The `boat` command's operations.
use bcode_machine_models::{
    Machine, MachineAllowance, MachineCommand, MachineCreateRequest, MachineProviderInfo,
    MachineState, Refused,
};
use serde::Deserialize;
use std::{
    ffi::OsStr,
    io::Read,
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread::JoinHandle,
    time::{Duration, SystemTime},
};

/// Marks machines, as made here or by `bmux machine`; sandboxes without it are never touched.
const LABEL: (&str, &str) = ("machine", "managed");
const NOT_FOUND: &str = "machine_not_found";
const UNSUPPORTED: &str = "machine_unsupported";

#[path = "more.rs"]
pub mod more;
#[path = "placing.rs"]
pub mod placing;

/// Why an operation failed.
#[derive(Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
    /// Why nothing was made or changed. Absent when that is not certain.
    refused: Option<Refused>,
    /// When to ask again, in seconds.
    retry_after: Option<u64>,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            refused: None,
            retry_after: None,
        }
    }

    /// For what certainly did nothing.
    fn because(self, refused: Refused) -> Self {
        Self {
            refused: Some(refused),
            ..self
        }
    }

    fn unexpected() -> Self {
        Self::new("boat_failed", "the boat command gave an unexpected answer")
    }
}

/// The installed `boat` command.
#[derive(Clone)]
pub struct Boat {
    program: PathBuf,
    /// Where it is noted which snapshots are being made.
    saving: PathBuf,
}

impl Default for Boat {
    fn default() -> Self {
        let state = std::env::var_os("XDG_STATE_HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".local/state")))
            .unwrap_or_else(std::env::temp_dir);
        Self {
            program: "boat".into(),
            saving: state.join("boat-machines"),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sandbox {
    id: String,
    #[serde(default)]
    name: Option<String>,
    state: String,
    #[serde(default)]
    error: Option<serde_json::Value>,
    /// False while a copied disk is still arriving; everything that reads it is slow until then.
    #[serde(default)]
    hydrated: Option<bool>,
    #[serde(default)]
    archive_after: Option<String>,
    #[serde(default)]
    stopped_at: Option<String>,
    /// The last stop that somebody asked for.
    #[serde(default)]
    stop: Option<Stop>,
    #[serde(default)]
    health: Option<String>,
    #[serde(default)]
    health_reason: Option<String>,
    #[serde(default, rename = "type")]
    size: Option<String>,
    #[serde(default)]
    labels: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stop {
    #[serde(default)]
    ended_at: Option<String>,
}

/// What `boat list` tells. It has no option for the pages after the first.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listing {
    sandboxes: Vec<Sandbox>,
    #[serde(default)]
    page_info: Option<PageInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    #[serde(default)]
    has_more: bool,
}

impl Listing {
    /// All of them.
    ///
    /// # Errors
    /// When there are more, as one that is missing here would be taken for one that is gone.
    fn all(self) -> Result<Vec<Sandbox>, Failure> {
        if self.page_info.is_some_and(|page| page.has_more) {
            return Err(Failure::new(
                "boat_incomplete",
                format!(
                    "boat lists only the first {} of these sandboxes, so the others are not known; \
                     delete some that are not needed any more",
                    self.sandboxes.len()
                ),
            ));
        }
        Ok(self.sandboxes)
    }
}

impl Sandbox {
    /// Why it is off, as far as the times tell.
    fn stopped_because(&self) -> Option<String> {
        let stopped = self.stopped_at.as_deref().and_then(unix_seconds)?;
        let around = |time: Option<&str>| {
            time.and_then(unix_seconds)
                .is_some_and(|time| time.abs_diff(stopped) < 120)
        };
        let asked = self.stop.as_ref().and_then(|stop| stop.ended_at.as_deref());
        Some(
            if around(asked) {
                "somebody stopped it"
            } else if around(self.archive_after.as_deref()) {
                "its time was up"
            } else {
                "it stopped by itself or by a limit of the account"
            }
            .to_owned(),
        )
    }

    /// What is wrong with one that runs.
    fn illness(&self) -> Option<String> {
        let ill = self.health.as_deref() == Some("degraded");
        ill.then(|| {
            let reason = self.health_reason.as_deref();
            format!("it is not well: {}", reason.unwrap_or("it does not answer"))
        })
    }

    fn is_machine(&self) -> bool {
        self.labels
            .get(LABEL.0)
            .is_some_and(|value| value == LABEL.1)
    }

    fn machine(self) -> Machine {
        let (state, detail) = match self.state.as_str() {
            "ready" | "idle" | "running" if self.hydrated == Some(false) => (
                MachineState::Starting,
                Some("its disk is still being copied".to_owned()),
            ),
            "ready" | "idle" | "running" => (MachineState::Running, self.illness()),
            "stopping" => (MachineState::Stopping, None),
            "stopped" => (MachineState::Stopped, self.stopped_because()),
            "error" | "failed" => (
                MachineState::Failed,
                self.error.map(|error| {
                    error
                        .as_str()
                        .map_or_else(|| error.to_string(), str::to_owned)
                }),
            ),
            _ => (MachineState::Starting, None),
        };
        Machine {
            name: self.name.unwrap_or_else(|| self.id.clone()),
            id: self.id,
            state,
            detail,
            stops_at: self.archive_after.as_deref().and_then(unix_seconds),
            size: self.size,
        }
    }
}

impl Boat {
    pub fn describe(&self) -> MachineProviderInfo {
        // Too many to list are no reason not to be used.
        let failure = self.listing(&["--label", &label()]).err();
        MachineProviderInfo {
            provider_id: "boat".to_owned(),
            display_name: "boat.dev".to_owned(),
            not_set_up: failure
                .as_ref()
                .is_some_and(|failure| failure.code == "boat_missing"),
            problem: failure.map(|failure| failure.message),
            existing: false,
            no_copies: false,
            disposable: false,
        }
    }

    /// Whether only a sign-in is missing.
    pub fn lacks_sign_in(&self) -> bool {
        let failure = self.list().err();
        failure.is_some_and(|failure| failure.code == NOT_SIGNED_IN)
    }

    /// The hours that the plan still pays for, in hours of the usual size.
    pub fn allowance(&self) -> Result<MachineAllowance, Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Limits {
            #[serde(default)]
            plan_included: Option<Included>,
            #[serde(default)]
            period_end: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Included {
            #[serde(default)]
            vm_hours_remaining: Option<f64>,
            #[serde(default)]
            period_end: Option<String>,
        }
        let output = self.run(&["limits"])?;
        let limits: Limits = serde_json::from_str(&output).map_err(|_| Failure::unexpected())?;
        let included = limits.plan_included;
        let period_end = included
            .as_ref()
            .and_then(|included| included.period_end.clone())
            .or(limits.period_end);
        let left = included
            .and_then(|included| included.vm_hours_remaining)
            .ok_or_else(|| Failure::new(UNSUPPORTED, "boat did not say what is left"))?;
        Ok(MachineAllowance {
            left,
            unit: "hours".to_owned(),
            used_per_hour: self.used_per_hour(),
            renews_at: period_end.as_deref().and_then(unix_seconds),
        })
    }

    /// What all running sandboxes use up in an hour, unless one is of a size without a known rate.
    fn used_per_hour(&self) -> Option<f64> {
        let sandboxes = self.listing(&[]).ok()?.all().ok()?;
        (sandboxes.iter())
            .filter(|sandbox| !matches!(&*sandbox.state, "stopped" | "error" | "failed"))
            .map(|sandbox| placing::rate(sandbox.size.as_deref().unwrap_or("default")))
            .sum()
    }

    fn listing(&self, which: &[&str]) -> Result<Listing, Failure> {
        self.answer(&[&["list"], which].concat())
    }

    /// All sandboxes that are machines.
    fn machines(&self) -> Result<Vec<Sandbox>, Failure> {
        let all = self.listing(&["--label", &label()])?.all()?;
        Ok(all.into_iter().filter(Sandbox::is_machine).collect())
    }

    pub fn list(&self) -> Result<Vec<Machine>, Failure> {
        Ok(self.machines()?.into_iter().map(Sandbox::machine).collect())
    }

    pub fn get(&self, id: &str) -> Result<Machine, Failure> {
        #[derive(Deserialize)]
        struct Info {
            sandbox: Sandbox,
        }
        let output = self.run(&["info", checked(id)?])?;
        let info: Info = serde_json::from_str(&output).map_err(|_| Failure::unexpected())?;
        if !info.sandbox.is_machine() {
            return Err(Failure::new(
                NOT_FOUND,
                "that sandbox was not created by Bcode",
            ));
        }
        Ok(info.sandbox.machine())
    }

    pub fn create(&self, request: &MachineCreateRequest) -> Result<Machine, Failure> {
        self.create_from(request, None)
    }

    /// Create a machine, with the disk of a snapshot when one is named.
    pub fn create_from(
        &self,
        request: &MachineCreateRequest,
        snapshot: Option<&str>,
    ) -> Result<Machine, Failure> {
        let saved = snapshot.map(more::saved_name).transpose()?;
        if let Some(source) = &request.copy_of {
            self.get(source)?;
        }
        let args = creating(request, saved.as_deref(), &[label()]);
        let (output, failure) = self.attempt(&args, None)?;
        // Of one that failed, only its own word for a new sandbox counts: another identifier may
        // be that of a sandbox that was there before.
        let id = if failure.is_some() {
            announced(&output)
        } else {
            created(&output)
        }
        .filter(|id| request.copy_of.as_ref() != Some(id));
        let Some(id) = id else {
            return Err(failure.unwrap_or_else(|| {
                Failure::new(
                    "boat_failed",
                    "boat did not say which sandbox it made. Look for a new one with \
                     `bcode machine list`, and remove it with `bcode machine delete`",
                )
            }));
        };
        let finish = || {
            if request.copy_of.is_some() {
                // A copy cannot be named as it is made.
                self.run(&["rename", &id, &request.name])?;
            }
            self.get(&id)
        };
        failure
            .map_or_else(finish, Err)
            .map_err(|failure| self.undo(&id, failure))
    }

    /// Remove a sandbox whose creation failed, which would cost money unseen.
    fn undo(&self, id: &str, failure: Failure) -> Failure {
        match self.run(&["delete", id, "--yes"]) {
            Err(left) if left.code != NOT_FOUND => Failure::new(
                failure.code,
                format!(
                    "{}. The new sandbox {id} is still there, because it could not be removed \
                     either: {}. `bcode machine list` shows it, and `bcode machine delete` removes \
                     it",
                    failure.message, left.message
                ),
            ),
            _ => failure,
        }
    }

    pub fn extend(&self, id: &str, seconds: u64) -> Result<Machine, Failure> {
        self.get(id)?;
        self.run(&["extend", id, "--ttl", &seconds.to_string()])?;
        self.get(id)
    }

    pub fn start(&self, id: &str, seconds: u64) -> Result<Machine, Failure> {
        self.get(id)?;
        self.run(&["resume", id, "--no-wait", "--ttl", &seconds.to_string()])?;
        self.get(id)
    }

    pub fn stop(&self, id: &str) -> Result<Machine, Failure> {
        self.get(id)?;
        self.run(&["stop", id])?;
        self.get(id)
    }

    pub fn delete(&self, id: &str) -> Result<(), Failure> {
        match self.get(id) {
            Err(failure) if failure.code == NOT_FOUND => Ok(()),
            Err(failure) => Err(failure),
            Ok(_) => self.run(&["delete", id, "--yes"]).map(drop),
        }
    }

    pub fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, Failure> {
        self.get(id)?;
        let mut args = vec!["ssh".to_owned(), "--no-update".to_owned()];
        if terminal {
            args.push("--tty".to_owned());
        }
        args.push(id.to_owned());
        Ok(MachineCommand {
            program: self.program.display().to_string(),
            args,
        })
    }

    /// Run one operation and return what it prints.
    fn run(&self, args: &[&str]) -> Result<String, Failure> {
        let (output, failure) = self.attempt(args, None)?;
        failure.map_or(Ok(output), Err)
    }

    /// As `run`, but what a failed operation printed is returned beside its failure. After `end`, the
    /// command is stopped, so that nothing more comes from it.
    fn attempt<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        end: Option<SystemTime>,
    ) -> Result<(String, Option<Failure>), Failure> {
        let child = Command::new(&self.program)
            .args(args)
            .arg("--json")
            // Updates would replace the program behind a package manager's back.
            .env("BOAT_NO_UPDATE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Failure::new(
                    "boat_missing",
                    "install the boat command and sign in with `bcode machine login boat`",
                ),
                _ => Failure::new(
                    "boat_failed",
                    format!("could not run {}: {error}", self.program.display()),
                ),
            })
            .map_err(|failure| failure.because(Refused::Impossible))?;
        let output = finished(child, end)
            .map_err(|error| Failure::new("boat_failed", format!("could not wait: {error}")))?
            .ok_or_else(|| Failure::new("boat_failed", "the boat command took too long"))?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() {
            return Ok((text, None));
        }
        let error = text
            .lines()
            .rev()
            .chain(String::from_utf8_lossy(&output.stderr).lines().rev())
            .find_map(|line| serde_json::from_str::<Refusal>(line).ok());
        let failure = error.map_or_else(
            || {
                let word = args[0].as_ref().display();
                let failure = Failure::new("boat_failed", format!("boat {word} failed"));
                // It did not understand its arguments.
                if output.status.code() == Some(2) {
                    failure.because(Refused::Impossible)
                } else {
                    failure
                }
            },
            Refusal::explained,
        );
        Ok((text, Some(failure)))
    }
}

/// What a command printed until it ended, or nothing when it had to be stopped.
fn finished(mut child: Child, end: Option<SystemTime>) -> std::io::Result<Option<Output>> {
    let Some(end) = end else {
        return child.wait_with_output().map(Some);
    };
    // What it prints is read meanwhile, or it would wait for that.
    let (stdout, stderr) = (reading(child.stdout.take()), reading(child.stderr.take()));
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if SystemTime::now() >= end {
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

/// The words that make a sandbox.
fn creating(request: &MachineCreateRequest, saved: Option<&str>, labels: &[String]) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(source) = &request.copy_of {
        args.extend(["fork", source]);
    } else {
        // With a count, the command returns without waiting for the sandbox.
        args.extend(["new", "--count", "1", "--name", &request.name]);
    }
    if let Some(saved) = saved {
        args.extend(["--from", saved]);
    }
    let lifetime = request.lifetime_seconds.to_string();
    args.extend(["--no-env", "--ttl", &lifetime]);
    args.extend(labels.iter().flat_map(|label| ["--label", label]));
    if let Some(size) = &request.size {
        args.extend(["--type", size]);
    }
    args.into_iter().map(str::to_owned).collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Refusal {
    #[serde(default)]
    code: Option<String>,
    error: String,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    retry_after_seconds: Option<u64>,
}

impl Refusal {
    fn is_signed_out(&self) -> bool {
        self.code.as_deref() == Some("unauthorized") || self.error.contains("boat login")
    }

    /// Why nothing was made, if that is certain: the service said no. When it broke or could not be
    /// reached, it may have made something before.
    fn refused(&self) -> Option<Refused> {
        if self.is_signed_out() {
            return Some(Refused::Impossible);
        }
        match (self.code.as_deref().unwrap_or_default(), self.status?) {
            ("no_ready_machine", _) => Some(Refused::Full),
            ("snapshot_data_expired", _) => Some(Refused::Impossible),
            (_, 402 | 429) => Some(Refused::Limit),
            // A conflict may be one with what is being made.
            (_, 408 | 409) => None,
            (_, 400..=499) => Some(Refused::Impossible),
            _ => None,
        }
    }

    /// The failure, with what to do about it here rather than with the boat command.
    fn explained(self) -> Failure {
        let (refused, retry_after) = (self.refused(), self.retry_after_seconds);
        Failure {
            refused,
            retry_after,
            ..self.in_words()
        }
    }

    fn in_words(self) -> Failure {
        if self.is_signed_out() {
            return Failure::new(NOT_SIGNED_IN, SIGNED_OUT);
        }
        let words = match self.code.as_deref() {
            Some("not_found") => {
                return Failure::new(NOT_FOUND, "that machine no longer exists");
            }
            Some("sandbox_is_reachable") => "it answers, so there is nothing to bring back",
            Some("too_soon") => "it is being brought back already; wait ten minutes",
            Some("node_unreachable") => {
                "the server with its disk does not answer; wait, because the disk may come back"
            }
            Some("no_snapshot") => {
                "its server is gone and no copy of its disk was ever made, so it cannot come back"
            }
            Some("sandbox_stopped" | "no_machine" | "sandbox_asleep") => {
                "it is off; use `bcode machine start`"
            }
            _ => return Failure::new("boat_failed", self.error),
        };
        Failure::new("boat_failed", words)
    }
}

/// The code of a failure that a sign-in solves.
const NOT_SIGNED_IN: &str = "boat_signed_out";
const SIGNED_OUT: &str = "not signed in; use `bcode machine login boat`";

fn label() -> String {
    format!("{}={}", LABEL.0, LABEL.1)
}

/// An identifier that cannot be taken for an option or one of the command's special names.
fn checked(id: &str) -> Result<&str, Failure> {
    let valid = id.strip_prefix("bx_").is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
    });
    valid
        .then_some(id)
        .ok_or_else(|| Failure::new(NOT_FOUND, "that is not a boat.dev machine"))
}

/// The identifier in the event that tells of a new sandbox.
fn announced(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["event"] == "created")
        .and_then(|event| event["id"].as_str().map(str::to_owned))
        .filter(|id| checked(id).is_ok())
}

/// The new sandbox's identifier, from event lines or one object.
fn created(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .chain(serde_json::from_str(output).ok())
        .flat_map(|value| {
            [&value["id"], &value["sandbox"]["id"]]
                .into_iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .find(|id| checked(id).is_ok())
}

/// UNIX seconds of a UTC time such as `2026-12-24T00:14:26.369Z`.
fn unix_seconds(time: &str) -> Option<u64> {
    let (date, clock) = time.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.splitn(3, '-').map(|part| part.parse::<u64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let mut clock = clock.split('.').next()?.splitn(3, ':');
    let mut unit = || clock.next()?.parse::<u64>().ok();
    let (hours, minutes, seconds) = (unit()?, unit()?, unit()?);
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days since 1970 of a proleptic Gregorian date, with years counted from March.
    let years = if month <= 2 { year - 1 } else { year };
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = years * 365 + years / 4 - years / 100 + years / 400 + day_of_year - 719_468;
    Some(days * 86_400 + hours * 3_600 + minutes * 60 + seconds)
}

#[cfg(all(test, unix))]
pub mod tests {
    use super::*;
    use std::io::Write as _;

    /// A `boat` that logs its arguments and answers from `script`.
    pub fn fake(script: &str) -> (Boat, tempfile::TempDir) {
        let directory = tempfile::tempdir().expect("directory");
        let program = directory.path().join("boat");
        let log = directory.path().join("log");
        let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\n{script}\n", log.display());
        // Another process writes it. A program this one is still writing cannot run, and programs
        // started by other tests meanwhile would keep it open.
        let mut writer = Command::new("sh")
            .args(["-c", r#"cat >"$0" && chmod 755 "$0""#])
            .arg(&program)
            .stdin(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut input = writer.stdin.take().expect("input");
        input.write_all(script.as_bytes()).expect("script");
        drop(input);
        assert!(writer.wait().expect("shell").success());
        let saving = directory.path().join("saving");
        (Boat { program, saving }, directory)
    }

    pub fn calls(directory: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_to_string(directory.path().join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_hours_that_are_left_are_told_with_what_is_used_of_them() {
        let listed = r#"list) echo '{"sandboxes":[{"id":"bx_a","state":"running","type":"small"},
            {"id":"bx_b","state":"ready","type":"large"},{"id":"bx_c","state":"stopped"}]}'"#;
        let limits = |included: &str| {
            fake(&format!(
                "case \"$1\" in\nlimits) echo '{{\"planIncluded\":{included}}}' ;;\n{listed} ;;\nesac"
            ))
        };
        let (boat, _directory) = limits(
            r#"{"vmHours":555.6,"vmHoursRemaining":31.5,"periodEnd":"2026-12-24T00:00:00.000Z"}"#,
        );
        let allowance = boat.allowance().expect("allowance");
        assert_eq!(allowance.left.to_bits(), 31.5_f64.to_bits());
        assert_eq!(allowance.unit, "hours");
        assert_eq!(allowance.used_per_hour, Some(2.5));
        assert_eq!(allowance.renews_at, unix_seconds("2026-12-24T00:00:00Z"));
        let (boat, _directory) = limits("null");
        let failure = boat.allowance().expect_err("nothing told");
        assert_eq!(failure.code, "machine_unsupported");
    }

    const INFO: &str = r#"
case "$1" in
info) case "$2" in
  bx_mine) echo '{"sandbox":{"id":"bx_mine","name":"work","state":"idle","hydrated":true,"archiveAfter":"2026-12-24T00:14:26.369Z","type":"small","labels":{"machine":"managed"}}}';;
  bx_copy) echo '{"sandbox":{"id":"bx_copy","name":"copy","state":"idle","hydrated":false,"labels":{"machine":"managed"}}}';;
  bx_other) echo '{"sandbox":{"id":"bx_other","name":"personal","state":"idle","labels":{}}}';;
  *) echo '{"code":"not_found","error":"not found (404)","event":"error","status":404}'; exit 1;;
  esac;;
new) echo '{"event":"created","id":"bx_mine","ttlSeconds":60}'; echo '{"event":"ready","id":"bx_mine"}';;
fork) echo '{"sandbox":{"id":"bx_copy"}}';;
*) echo '{}';;
esac"#;

    fn request(copy_of: Option<&str>) -> MachineCreateRequest {
        MachineCreateRequest {
            name: "work".into(),
            copy_of: copy_of.map(str::to_owned),
            size: None,
            project: None,
            origin: None,
            address: None,
            lifetime_seconds: 60,
        }
    }

    #[test]
    fn a_new_machine_is_labelled_and_carries_no_account_secrets() {
        let (boat, directory) = fake(INFO);
        let machine = boat.create(&request(None)).expect("created");
        assert_eq!(machine.name, "work");
        assert_eq!(machine.state, MachineState::Running);
        assert_eq!(machine.stops_at, Some(1_798_071_266));
        assert_eq!(
            calls(&directory)[0],
            "new --count 1 --name work --no-env --ttl 60 --label machine=managed --json"
        );
    }

    #[test]
    fn a_copy_is_named_and_starts_until_its_disk_has_arrived() {
        let (boat, directory) = fake(INFO);
        let machine = boat.create(&request(Some("bx_mine"))).expect("copied");
        assert_eq!(machine.state, MachineState::Starting);
        let calls = calls(&directory);
        assert_eq!(
            calls[1],
            "fork bx_mine --no-env --ttl 60 --label machine=managed --json"
        );
        assert_eq!(calls[2], "rename bx_copy work --json");
    }

    #[test]
    fn a_sandbox_whose_creation_failed_is_removed_or_named() {
        let fails = r#"echo '{"error":"too busy"}'; exit 1"#;
        let with =
            |case: &str| fake(&INFO.replace("case \"$1\" in", &format!("case \"$1\" in\n{case}")));

        // The copy cannot be named.
        let (boat, directory) = with(&format!("rename) {fails};;"));
        let copy = request(Some("bx_mine"));
        let failure = boat.create(&copy).expect_err("not named");
        assert_eq!(failure.message, "too busy");
        let last = calls(&directory).pop();
        assert_eq!(last.as_deref(), Some("delete bx_copy --yes --json"));

        // Nor can it be removed.
        let (boat, _directory) = with(&format!("rename|delete) {fails};;"));
        let failure = boat.create(&copy).expect_err("not named");
        assert!(failure.message.contains("bx_copy is still there"));

        // A new one cannot be read.
        let (boat, directory) = with(&format!("info) {fails};;"));
        boat.create(&request(None)).expect_err("not read");
        let last = calls(&directory).pop();
        assert_eq!(last.as_deref(), Some("delete bx_mine --yes --json"));

        // It was made, but did not start.
        let (boat, directory) = with(&format!(
            r#"new) echo '{{"event":"created","id":"bx_new"}}'; {fails};;"#
        ));
        let failure = boat.create(&request(None)).expect_err("not started");
        assert_eq!(failure.message, "too busy");
        let last = calls(&directory).pop();
        assert_eq!(last.as_deref(), Some("delete bx_new --yes --json"));

        // Neither the original nor one that is only mentioned is touched.
        for answer in [
            r#"{"id":"bx_mine","error":"full"}"#,
            r#"{"id":"bx_old","error":"that name is taken"}"#,
        ] {
            let (boat, directory) = with(&format!("fork|new) echo '{answer}'; exit 1;;"));
            boat.create(&copy).expect_err("refused");
            boat.create(&request(None)).expect_err("refused");
            let calls = calls(&directory);
            assert!(!calls.iter().any(|call| call.starts_with("delete")));
        }
    }

    #[test]
    fn sandboxes_made_elsewhere_are_never_touched() {
        let (boat, directory) = fake(INFO);
        for id in ["bx_other", "self", "--all", "bx_"] {
            assert_eq!(boat.stop(id).expect_err("refused").code, NOT_FOUND);
            assert_eq!(boat.reach(id, false).expect_err("refused").code, NOT_FOUND);
            boat.delete(id).expect("nothing to delete");
            let copy = boat.create(&request(Some(id))).expect_err("refused");
            assert_eq!(copy.code, NOT_FOUND);
        }
        assert!(
            calls(&directory)
                .iter()
                .all(|call| call == "info bx_other --json")
        );
    }

    #[test]
    fn deleting_and_reaching_name_the_machine() {
        let (boat, directory) = fake(INFO);
        boat.delete("bx_gone").expect("already gone");
        boat.delete("bx_mine").expect("deleted");
        assert_eq!(
            calls(&directory),
            [
                "info bx_gone --json",
                "info bx_mine --json",
                "delete bx_mine --yes --json"
            ]
        );
        let command = boat.reach("bx_mine", true).expect("command");
        assert_eq!(command.args, ["ssh", "--no-update", "--tty", "bx_mine"]);
    }

    #[test]
    fn a_missing_or_signed_out_command_explains_itself() {
        let missing = Boat {
            program: "/nonexistent/boat".into(),
            ..Boat::default()
        };
        let problem = missing.describe().problem.expect("problem");
        assert!(problem.contains("machine login"));
        // It is there, but is no program.
        let directory = tempfile::tempdir().expect("directory");
        let broken = Boat {
            program: directory.path().to_owned(),
            ..Boat::default()
        };
        let info = broken.describe();
        assert!(!info.not_set_up);
        assert!(info.problem.expect("problem").contains("could not run"));
        let (signed_out, _directory) =
            fake(r#"echo '{"error":"not signed in. run `boat login`","event":"error"}'; exit 1"#);
        assert_eq!(signed_out.describe().problem.as_deref(), Some(SIGNED_OUT));
        assert!(signed_out.lacks_sign_in());
        let (ready, _directory) = fake(r#"echo '{"sandboxes":[]}'"#);
        assert_eq!(ready.describe().problem, None);
    }

    #[test]
    fn times_convert_to_unix_seconds() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_seconds("2000-02-29T12:00:00.5Z"), Some(951_825_600));
        assert_eq!(unix_seconds("yesterday"), None);
    }
}
