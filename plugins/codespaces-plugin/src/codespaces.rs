//! The codespaces that this plugin made, and what can be done with them.
use crate::{
    account::{Settings, Use},
    gh::{
        Failure, Gh, LIMIT, MISSING, NOT_FOUND, NOT_PAID, NOT_SIGNED_IN, UNSUPPORTED, parsed, run,
    },
    place::{BLANK, Place},
};
use bcode_machine_models::{
    KeptMachine, Machine, MachineCommand, MachineCreateRequest, MachineProviderInfo, MachineState,
    OtherSizes, Project,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::{
    fs::{File, TryLockError},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::time::Instant;

/// The shortest and the longest time without use after which GitHub stops a codespace, in minutes.
const IDLE: (u64, u64) = (5, 240);
/// The longest time that a new machine can be given, in seconds.
pub const LONGEST: u64 = IDLE.1 * 60;
/// Minutes after its start at which GitHub stops every codespace, however much it is used.
pub const MOST_ON: u64 = 12 * 60;
/// How long GitHub may take to begin a codespace.
const CREATING: Duration = Duration::from_mins(2);
/// How many characters GitHub allows for a name.
const MOST: usize = 48;
/// How many of them are left for the user's, beside the mark and the attempt.
const MOST_NAMED: usize = MOST - " [bcode 12345678]".len();
/// Of what GitHub returns at once, the most there can be.
const PAGE: usize = 100;
/// Whoever asks waits for five minutes. So GitHub is asked for a machine within four, whatever comes
/// before that: other commands of this computer, checks, and one that is still stopping, which took
/// more than two.
pub const ASKING: Duration = Duration::from_mins(4);
/// How long GitHub has to answer the latest question.
const ANSWERING: Duration = Duration::from_secs(50);
/// How often to look whether one that is stopping is off, and whether another command is done.
const LOOKING: (Duration, Duration) = (Duration::from_secs(2), Duration::from_millis(200));
/// Where a codespace keeps what happened as it was made, which `gh codespace logs` reads too.
const LOG: &str = "/workspaces/.codespaces/.persistedshare/creation.log";

/// The codespaces of the account that `gh` is signed in to.
pub struct Codespaces {
    pub gh: Gh,
    /// OpenSSH, which `gh` connects to the machines.
    pub ssh: PathBuf,
    /// Has the key that opens the machines, and what GitHub told last.
    pub home: PathBuf,
    pub settings: Box<dyn Fn() -> Result<Settings, Failure> + Send + Sync>,
}

impl Default for Codespaces {
    fn default() -> Self {
        let data = std::env::var_os("XDG_DATA_HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")))
            .unwrap_or_default();
        Self {
            gh: Gh {
                program: "gh".into(),
            },
            ssh: "ssh".into(),
            home: data.join("codespaces-machines"),
            settings: Box::new(Settings::load),
        }
    }
}

/// What a codespace can run on.
#[derive(Clone, Debug, Deserialize)]
pub struct Kind {
    pub name: String,
    pub cpus: u32,
    pub memory_in_bytes: u64,
    pub storage_in_bytes: u64,
}

#[derive(Clone, Debug, Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Owner {
    pub login: String,
}

/// A codespace as GitHub tells it.
#[derive(Clone, Debug, Deserialize)]
pub struct Codespace {
    pub name: String,
    #[serde(default)]
    display_name: Option<String>,
    state: String,
    #[serde(default)]
    machine: Option<Kind>,
    #[serde(default)]
    pub billable_owner: Option<Owner>,
    #[serde(default)]
    repository: Option<Repository>,
    #[serde(default)]
    idle_timeout_minutes: Option<u64>,
    #[serde(default)]
    retention_expires_at: Option<String>,
    #[serde(default)]
    retention_period_minutes: Option<u64>,
    /// When it was started last. In spite of its name it stays while a codespace is used.
    #[serde(default)]
    last_used_at: Option<String>,
    #[serde(default)]
    last_known_stop_notice: Option<String>,
    /// Since when it runs, as far as this computer saw, see [`crate::seen`].
    #[serde(skip)]
    pub since: Option<DateTime<Utc>>,
}

/// What this plugin writes into the name of a codespace, which has no other place for it.
#[derive(Debug, Eq, PartialEq)]
struct Title<'a> {
    name: &'a str,
    /// The mark of the attempt that made it, if one did.
    attempt: Option<&'a str>,
}

impl<'a> Title<'a> {
    fn read(text: &'a str) -> Option<Self> {
        let (name, attempt) = text.strip_suffix(']')?.rsplit_once(" [bcode")?;
        let attempt = match attempt {
            "" => None,
            attempt => Some(attempt.strip_prefix(' ')?),
        };
        Some(Self { name, attempt })
    }

    fn text(&self) -> Result<String, Failure> {
        let is_word = !self.name.trim().is_empty() && !self.name.contains(char::is_control);
        if !is_word || self.name.chars().count() > MOST_NAMED {
            return Err(Failure::new(
                UNSUPPORTED,
                format!("the name of a codespace here has 1 to {MOST_NAMED} characters"),
            ));
        }
        let attempt = self.attempt.map(|attempt| format!(" {attempt}"));
        Ok(format!(
            "{} [bcode{}]",
            self.name,
            attempt.unwrap_or_default()
        ))
    }
}

/// What an attempt is recognised by, as its whole name does not fit beside a machine's.
pub fn mark(attempt: &str) -> String {
    let mut mark = hex::encode(Sha256::digest(attempt));
    mark.truncate(8);
    mark
}

/// A name that nobody chose, cut in the middle where it is too long: its end tells it from others.
pub fn shortened(name: &str) -> String {
    let count = name.chars().count();
    if count <= MOST_NAMED {
        return name.to_owned();
    }
    let end = 8;
    let begin = name.chars().take(MOST_NAMED - end - 1);
    begin
        .chain(['-'])
        .chain(name.chars().skip(count - end))
        .collect()
}

pub fn size_of(cores: u32) -> String {
    format!("{cores}-core")
}

const BLANK_STAYS: &str =
    "GitHub does not change the size of a codespace that is made from its blank template";

pub fn cores_of(size: &str) -> Option<u32> {
    size.strip_suffix("-core")?.parse().ok()
}

fn time(text: &str) -> Option<DateTime<Utc>> {
    Some(DateTime::parse_from_rfc3339(text).ok()?.to_utc())
}

/// Minutes in words, such as `90 minutes` or `2 hours`.
fn long(minutes: u64) -> String {
    match minutes {
        60 => "an hour".to_owned(),
        minutes if minutes % 60 == 0 => format!("{} hours", minutes / 60),
        minutes => format!("{minutes} minutes"),
    }
}

impl Codespace {
    fn title(&self) -> Option<Title<'_>> {
        Title::read(self.display_name.as_deref()?)
    }

    pub fn attempt(&self) -> Option<&str> {
        self.title()?.attempt
    }

    /// Whether this plugin made it, and it is still there.
    pub fn is_machine(&self) -> bool {
        self.title().is_some() && self.state != "Deleted"
    }

    /// Whether its time is counted.
    pub fn is_active(&self) -> bool {
        let state = self.machine().state;
        !matches!(state, MachineState::Stopped | MachineState::Failed)
    }

    /// Whether it runs. While it starts, GitHub still tells the time of the start before.
    pub fn is_on(&self) -> bool {
        self.state == "Available"
    }

    /// When GitHub says that it was started, if that can be so: it stops all of them after
    /// 12 hours.
    pub fn started(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let at = self.last_used_at.as_deref().and_then(time)?.min(now);
        ((now - at).num_minutes().unsigned_abs() < MOST_ON).then_some(at)
    }

    /// Whether a run that was seen before is over. One that GitHub rebuilds, updates or cannot reach
    /// goes on afterwards, with the same start.
    pub fn is_off_or_starts(&self) -> bool {
        let is_new = ["Created", "Queued", "Provisioning", "Starting"].contains(&&*self.state);
        is_new || !self.is_active() || self.state == "ShuttingDown"
    }

    /// Since when it runs, if it does and that is known.
    fn runs_since(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let started = || self.started(now).filter(|_| self.is_on());
        self.since.or_else(started)
    }

    /// Minutes that it may stay on at most from now, whoever uses it.
    pub fn most_minutes(&self, now: DateTime<Utc>) -> u64 {
        let on = self.runs_since(now).map_or(0, |since| {
            // Each minute that began was counted as used, or none is left for the one that runs.
            u64::try_from((now - since).num_seconds()).map_or(0, |on| on.div_ceil(60))
        });
        MOST_ON.saturating_sub(on)
    }

    /// Until when it takes storage at most, where that is known.
    pub fn kept_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if !self.is_active() {
            return self.retention_expires_at.as_deref().and_then(time);
        }
        let minutes = self.most_minutes(now) + self.retention_period_minutes?;
        now.checked_add_signed(chrono::Duration::minutes(minutes.try_into().ok()?))
    }

    pub fn cores(&self) -> Option<u32> {
        self.machine.as_ref().map(|machine| machine.cpus)
    }

    /// Whether it is made from GitHub's blank template, and so of no repository.
    fn is_blank(&self) -> bool {
        let repository = self.repository.as_ref();
        repository.is_none_or(|repository| repository.full_name.eq_ignore_ascii_case(BLANK))
    }

    pub fn idle_minutes(&self) -> u64 {
        // GitHub's own when it does not tell.
        self.idle_timeout_minutes.unwrap_or(30)
    }

    pub fn machine(&self) -> Machine {
        let (state, detail) = match &*self.state {
            "Available" => (
                MachineState::Running,
                Some(format!(
                    "GitHub stops it {} after its last use, and 12 hours after its start",
                    long(self.idle_minutes())
                )),
            ),
            "Shutdown" | "Archived" | "Deleted" | "Moved" => {
                let notice = self.last_known_stop_notice.as_deref();
                let notice = notice.and_then(|notice| notice.lines().next());
                let moved = (self.state == "Moved").then_some("GitHub says that it was moved");
                (MachineState::Stopped, notice.or(moved).map(str::to_owned))
            }
            "ShuttingDown" => (
                MachineState::Stopping,
                Some("GitHub is still shutting it down, which can take some minutes".to_owned()),
            ),
            "Failed" => (
                MachineState::Failed,
                Some("GitHub could not make it; see https://github.com/codespaces".to_owned()),
            ),
            other => (
                MachineState::Starting,
                Some(format!("GitHub calls it {other}")),
            ),
        };
        Machine {
            id: self.name.clone(),
            name: self
                .title()
                .map_or(&*self.name, |title| title.name)
                .to_owned(),
            state,
            detail: detail.filter(|detail| !detail.trim().is_empty()),
            // It is counted from the last use, which GitHub does not tell.
            stops_at: None,
            size: self.cores().map(size_of),
        }
    }
}

/// A codespace that is about to be made.
#[derive(Debug)]
pub struct Start {
    path: String,
    body: serde_json::Value,
    /// Held until GitHub has answered. See [`Codespaces::alone`].
    _alone: Option<File>,
}

/// Until when GitHub is asked for a machine that is wanted now.
fn latest() -> Instant {
    Instant::now() + ASKING
}

/// How long to wait for the answer to what is asked for now, and until then at the latest.
fn answer(until: Instant) -> Duration {
    let left = (until + ANSWERING).saturating_duration_since(Instant::now());
    left.min(CREATING)
}

/// What only asks, and is given up when it takes longer.
async fn in_time<T>(
    until: Instant,
    asked: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    let late = |_| Failure::failed("GitHub took too long to answer");
    tokio::time::timeout_at(until, asked).await.map_err(late)?
}

/// A word in the command that OpenSSH gives to a shell. It replaces what follows a `%` itself.
fn in_command(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''").replace('%', "%%"))
}

/// An identifier becomes part of a path and of arguments.
fn checked_id(id: &str) -> Result<&str, Failure> {
    let is_id = !id.is_empty()
        && !id.starts_with('-')
        && (id.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
    is_id.then_some(id).ok_or_else(Failure::gone)
}

impl Codespaces {
    /// This is asked before every use of a machine, so that it asks GitHub only once for each
    /// sign-in.
    pub async fn describe(&self) -> MachineProviderInfo {
        let problem = self.ready(false).await.err();
        // Whoever uses `gh` for other things did not ask for this. The key is there since the first
        // machine.
        let not_set_up = (problem.as_ref())
            .is_some_and(|failure| matches!(failure.code, MISSING | NOT_SIGNED_IN))
            && !self.home.join("ssh").exists();
        MachineProviderInfo {
            provider_id: "codespaces".to_owned(),
            display_name: "GitHub Codespaces".to_owned(),
            not_set_up,
            problem: problem.map(|failure| failure.message),
            existing: false,
            no_copies: true,
            disposable: false,
        }
    }

    /// Every codespace of the account, also those that others made.
    pub async fn all(&self) -> Result<Vec<Codespace>, Failure> {
        #[derive(Deserialize)]
        struct Page {
            codespaces: Vec<Codespace>,
        }
        let mut all: Vec<Codespace> = Vec::new();
        for page in 1.. {
            let path = format!("user/codespaces?per_page={PAGE}&page={page}");
            let Page { codespaces } = self.gh.get(&path).await?;
            let is_last = codespaces.len() < PAGE;
            // One that is made meanwhile moves others to the next page.
            for one in codespaces {
                if !all.iter().any(|known| known.name == one.name) {
                    all.push(one);
                }
            }
            if is_last {
                break;
            }
        }
        self.see(&mut all);
        Ok(all)
    }

    pub async fn list(&self) -> Result<Vec<Machine>, Failure> {
        let all = self.all().await?;
        let machines = all.iter().filter(|one| one.is_machine());
        Ok(machines.map(Codespace::machine).collect())
    }

    async fn find(&self, id: &str) -> Result<Codespace, Failure> {
        let path = format!("user/codespaces/{}", checked_id(id)?);
        let found = self.gh.get::<Codespace>(&path).await;
        let found = found.map_err(|failure| match failure.code {
            NOT_FOUND => Failure::gone(),
            _ => failure,
        })?;
        let mut found = Some(found)
            .filter(Codespace::is_machine)
            .ok_or_else(Failure::gone)?;
        self.see(std::slice::from_mut(&mut found));
        Ok(found)
    }

    pub async fn get(&self, id: &str) -> Result<Machine, Failure> {
        self.find(id).await.map(|one| one.machine())
    }

    /// Everything that a new machine needs before it is asked for. It makes nothing.
    pub async fn prepared(
        &self,
        request: &MachineCreateRequest,
        attempt: Option<&str>,
        until: Instant,
    ) -> Result<Start, Failure> {
        let unsupported = |message: &str| Failure::new(UNSUPPORTED, message);
        if request.copy_of.is_some() {
            return Err(unsupported("a codespace cannot be copied"));
        }
        if request.lifetime_seconds > LONGEST {
            return Err(unsupported(
                "a codespace goes on without use for at most 4 hours; use --hours 4 or less",
            ));
        }
        let title = Title {
            name: &request.name,
            attempt,
        };
        let title = title.text()?;
        let minutes = request.lifetime_seconds.div_ceil(60).max(IDLE.0);
        let Place {
            repository,
            devcontainer,
            payer,
        } = (self.place(request.project.as_deref(), request.origin.as_deref())).await?;
        match payer.as_deref() {
            // The template is nobody's, so it is the account itself.
            None if repository == BLANK => {}
            None => self.payer_unknown()?,
            payer => self.is_own_cost(payer).await?,
        }
        let kinds = self.kinds(&repository).await?;
        let kind = request.size.as_deref().map_or_else(
            || kinds.first(),
            |size| {
                let cores = cores_of(size);
                kinds.iter().find(|kind| Some(kind.cpus) == cores)
            },
        );
        let kind = kind.ok_or_else(|| {
            let sizes: Vec<_> = kinds.iter().map(|kind| size_of(kind.cpus)).collect();
            Failure::new(
                UNSUPPORTED,
                format!(
                    "GitHub does not offer that size for {repository}, but: {}",
                    if sizes.is_empty() {
                        "none".to_owned()
                    } else {
                        sizes.join(", ")
                    }
                ),
            )
        })?;
        // Before there is something that costs money and cannot be reached.
        self.key().await?;
        let alone = self.alone(until).await?;
        let all = self.all().await?;
        self.pays(kind.cpus, Use::Create, None, &all).await?;
        let mut body = serde_json::json!({
            "display_name": title,
            "machine": kind.name,
            "idle_timeout_minutes": minutes,
            "retention_period_minutes": (self.settings)()?.keep_minutes(),
            // It gets no more rights than those for its own repository.
            "multi_repo_permissions_opt_out": true,
        });
        if let Some(path) = devcontainer {
            body["devcontainer_path"] = path.into();
        }
        Ok(Start {
            path: format!("repos/{repository}/codespaces"),
            body,
            _alone: alone,
        })
    }

    /// Ask for a codespace, once.
    pub async fn begin(&self, start: &Start, limit: Duration) -> Result<Machine, Failure> {
        let made = self.gh.call("POST", &start.path, Some(&start.body), limit);
        parsed::<Codespace>(&made.await?).map(|made| made.machine())
    }

    pub async fn create(&self, request: &MachineCreateRequest) -> Result<Machine, Failure> {
        let until = latest();
        let start = in_time(until, self.prepared(request, None, until)).await?;
        self.begin(&start, answer(until)).await
    }

    /// Wait until no other process on this computer checks what is left and then uses it, and keep
    /// them out while the file is open. Two could count on the same hours otherwise.
    async fn alone(&self, until: Instant) -> Result<Option<File>, Failure> {
        if (self.settings)()?.allow_paid {
            return Ok(None);
        }
        let failed =
            |error: std::io::Error| Failure::failed(format!("{}: {error}", self.home.display()));
        bcode_confined_fs::create_private_dir_all(&self.home).map_err(failed)?;
        let file = File::create(self.home.join("lock")).map_err(failed)?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::Error(error)) => return Err(failed(error)),
                Err(TryLockError::WouldBlock) if Instant::now() + LOOKING.1 > until => {
                    return Err(Failure::failed(
                        "another command on this computer is still creating or starting a codespace; \
                         try again when it is done",
                    ));
                }
                Err(TryLockError::WouldBlock) => tokio::time::sleep(LOOKING.1).await,
            }
        }
    }

    async fn turn(&self, id: &str, how: &str, limit: Duration) -> Result<Machine, Failure> {
        let path = format!("user/codespaces/{id}/{how}");
        let turned = self.gh.call("POST", &path, None, limit).await?;
        parsed::<Codespace>(&turned).map(|one| one.machine())
    }

    /// The time without use after which it stops stays as it was when it was made.
    pub async fn start(&self, id: &str) -> Result<Machine, Failure> {
        self.start_by(id, latest()).await
    }

    /// The sizes that it can have at its next start, as GitHub tells them.
    pub async fn sizes_for(&self, id: &str) -> Result<OtherSizes, Failure> {
        let one = self.find(id).await?;
        let now = one.cores();
        let mut other = OtherSizes {
            now: now.map(size_of),
            sizes: Vec::new(),
            why: None,
        };
        if one.is_blank() {
            other.why = Some(BLANK_STAYS.to_owned());
            return Ok(other);
        }
        let kinds = self.kinds_for(id).await?;
        let kinds = kinds.iter().filter(|kind| Some(kind.cpus) != now);
        other.sizes = kinds.map(|kind| size_of(kind.cpus)).collect();
        if other.sizes.is_empty() {
            other.why = Some("GitHub offers no other size for this codespace".to_owned());
        }
        Ok(other)
    }

    /// Start one that is off with another size.
    pub async fn start_sized(&self, id: &str, size: &str) -> Result<Machine, Failure> {
        let until = latest();
        let one = in_time(until, self.find(id)).await?;
        if one.is_blank() {
            return Err(Failure::failed(BLANK_STAYS));
        }
        let kinds = in_time(until, self.kinds_for(id)).await?;
        let kind = kinds
            .into_iter()
            .find(|kind| Some(kind.cpus) == cores_of(size))
            .ok_or_else(|| Failure::failed(format!("GitHub does not offer {size} for it")))?;
        self.start_as(id, Some(kind), until).await
    }

    /// Start it, and ask GitHub for that until then at the latest.
    pub async fn start_by(&self, id: &str, until: Instant) -> Result<Machine, Failure> {
        self.start_as(id, None, until).await
    }

    async fn start_as(
        &self,
        id: &str,
        other: Option<Kind>,
        until: Instant,
    ) -> Result<Machine, Failure> {
        let _alone = self.alone(until).await?;
        let all = in_time(until, self.all()).await?;
        let mut one = found(&all, id)?.clone();
        let machine = one.machine();
        if matches!(
            machine.state,
            MachineState::Running | MachineState::Starting
        ) {
            return match other {
                None => Ok(machine),
                Some(_) => Err(Failure::failed(
                    "it runs; its size changes only while it is off",
                )),
            };
        }
        let changes_to = other.as_ref().map(|kind| kind.name.clone());
        if other.is_some() {
            one.machine = other;
        }
        in_time(until, self.pays_if_own(&one, Use::Start, &all)).await?;
        if let Some(kind) = changes_to {
            // GitHub takes it at the next start.
            let body = serde_json::json!({ "machine": kind });
            let path = format!("user/codespaces/{id}");
            self.gh
                .call("PATCH", &path, Some(&body), answer(until))
                .await?;
        }
        // GitHub takes one that is stopping for one that runs, and answers 409.
        let mut machine = machine;
        loop {
            if machine.state != MachineState::Stopping {
                match self.turn(id, "start", answer(until)).await {
                    Err(failure) if failure.status == Some(409) => {}
                    turned => return turned,
                }
            }
            if Instant::now() + LOOKING.0 > until {
                return Err(Failure::failed(
                    "GitHub is still stopping it; try again in some minutes",
                ));
            }
            tokio::time::sleep(LOOKING.0).await;
            machine = in_time(until, self.get(id)).await?;
            if matches!(
                machine.state,
                MachineState::Running | MachineState::Starting
            ) {
                return Ok(machine);
            }
        }
    }

    /// Where GitHub puts the repository that a codespace is of. Its blank template is nobody's
    /// project.
    pub async fn projects(&self, id: &str) -> Result<Vec<Project>, Failure> {
        let one = self.find(id).await?;
        let repository = one.repository.map(|repository| repository.full_name);
        let repository = repository.filter(|name| !name.eq_ignore_ascii_case(BLANK));
        let project = repository.and_then(|name| {
            let directory = format!("/workspaces/{}", name.split_once('/')?.1);
            Some(Project {
                repository: format!("https://github.com/{name}"),
                directory,
            })
        });
        Ok(project.into_iter().collect())
    }

    pub async fn stop(&self, id: &str) -> Result<Machine, Failure> {
        let machine = self.get(id).await?;
        if matches!(
            machine.state,
            MachineState::Stopped | MachineState::Stopping
        ) {
            return Ok(machine);
        }
        self.turn(id, "stop", CREATING).await
    }

    pub async fn delete(&self, id: &str) -> Result<(), Failure> {
        // What cannot be an identifier is none of GitHub's.
        let Ok(id) = checked_id(id) else {
            return Ok(());
        };
        let path = format!("user/codespaces/{id}");
        let deleted = match self.gh.get::<Codespace>(&path).await {
            Ok(one) if one.state == "Deleted" => Ok(()),
            Ok(one) if !one.is_machine() => {
                return Err(Failure::failed(
                    "it is still there, but its name at GitHub no longer has Bcode's mark, so Bcode \
                     leaves it alone; delete it at https://github.com/codespaces",
                ));
            }
            Ok(mut one) => {
                self.see(std::slice::from_mut(&mut one));
                self.gh.call("DELETE", &path, None, LIMIT).await.map(drop)
            }
            Err(failure) => Err(failure),
        };
        match deleted {
            Err(failure) if failure.code != NOT_FOUND => Err(failure),
            _ => {
                let _ = std::fs::remove_file(self.home.join("users").join(id));
                Ok(())
            }
        }
    }

    pub async fn rename(&self, id: &str, name: &str) -> Result<Machine, Failure> {
        let one = self.find(id).await?;
        let title = Title {
            name,
            attempt: one.attempt(),
        };
        let body = serde_json::json!({ "display_name": title.text()? });
        let path = format!("user/codespaces/{id}");
        let renamed = self.gh.call("PATCH", &path, Some(&body), LIMIT).await?;
        parsed::<Codespace>(&renamed).map(|one| one.machine())
    }

    /// Whether a machine that exists may go on, or start, for its time without use. One that
    /// somebody else pays for was allowed when it was made.
    async fn pays_if_own(
        &self,
        one: &Codespace,
        how: Use,
        all: &[Codespace],
    ) -> Result<(), Failure> {
        let payer = one.billable_owner.as_ref().map(|owner| &*owner.login);
        let Some(payer) = payer else {
            return self.payer_unknown();
        };
        if let Ok(account) = self.account().await
            && !account.pays(one)
        {
            return self.is_own_cost(Some(payer)).await;
        }
        // One that does not tell counts as the largest there is.
        self.pays(one.cores().unwrap_or(32), how, Some(one), all)
            .await
    }

    /// Whether a machine that runs may be used, which can keep it on.
    async fn may_use(&self, one: &Codespace, all: &[Codespace]) -> Result<(), Failure> {
        self.pays_if_own(one, Use::Reach, all).await
    }

    /// Why a machine is not looked at while nobody asks for it: each connection keeps it on.
    pub async fn left_alone(&self, id: &str) -> Result<Option<String>, Failure> {
        let all = self.all().await?;
        let one = found(&all, id)?;
        Ok(self.may_use(one, &all).await.err().map(|why| why.message))
    }

    /// The name of the user that commands run as there, which only `gh` finds out. It stays the
    /// same, so it is asked for once.
    async fn user_on(&self, id: &str) -> Result<String, Failure> {
        let file = self.home.join("users").join(id);
        let is_name = |name: &str| {
            !name.is_empty()
                && !name.starts_with('-')
                && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        };
        if let Ok(name) = std::fs::read_to_string(&file)
            && is_name(&name)
        {
            return Ok(name);
        }
        let args = ["codespace", "ssh", "--codespace", id, "--config"];
        let config = self.gh.run(&args, None, CREATING).await?;
        let mut lines = config.lines();
        let name = lines.find_map(|line| line.trim().strip_prefix("User "));
        let name = name.map(str::trim).filter(|name| is_name(name));
        let name = name.ok_or_else(Failure::unexpected)?;
        // Without it, it is only asked for again.
        crate::account::remember(&file, name.as_bytes());
        Ok(name.to_owned())
    }

    /// How to run commands there. `gh` turns on a codespace that is off, so that is refused here.
    pub async fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, Failure> {
        let all = self.all().await?;
        let one = found(&all, id)?;
        if one.machine().state != MachineState::Running {
            return Err(Failure::failed(
                "that machine does not run; start it with `bcode machine start`",
            ));
        }
        // Each use keeps it on for its whole time again.
        match self.may_use(one, &all).await {
            // What it does there is not cut off because GitHub cannot be asked now.
            Err(failure) if failure.code == NOT_PAID => return Err(failure),
            _ => {}
        }
        let key = self.key().await?.display().to_string();
        let to = format!("{}@codespace", self.user_on(id).await?);
        let terminal = if terminal { "-t" } else { "-T" };
        // `gh` tells the codespace of this key's public half, and is only the connection: it would
        // end with 1 whatever a command ended with. What `gh codespace ssh --config` writes for
        // OpenSSH is the same. The connection itself tells that it is the right machine.
        let connection = format!(
            "ProxyCommand={} codespace ssh --codespace {id} --stdio -- -i {}",
            in_command(&self.gh.program.display().to_string()),
            in_command(&key)
        );
        // OpenSSH replaces what follows a `%` in this one too, but not where `-i` looks for it.
        let key = key.replace('\\', r"\\").replace('"', "\\\"");
        let key = format!("IdentityFile=\"{}\"", key.replace('%', "%%"));
        // The user's settings are for others.
        let args = [
            &["-F", "none", "-o", &key, "-o", &connection][..],
            &["-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none"],
            &["-o", "BatchMode=yes", "-o", "LogLevel=ERROR"],
            &["-o", "StrictHostKeyChecking=no"],
            &["-o", "UserKnownHostsFile=/dev/null"],
            &["-o", "ServerAliveInterval=15", terminal, &to],
        ];
        Ok(MachineCommand {
            program: self.ssh.display().to_string(),
            args: args.concat().into_iter().map(str::to_owned).collect(),
        })
    }

    /// What happened as it was made: the last so many lines.
    pub async fn logs(&self, id: &str, lines: u32) -> Result<Vec<String>, Failure> {
        let MachineCommand { program, args } = self.reach(id, false).await?;
        let command = format!("tail -n {lines} {LOG}");
        let args: Vec<_> = (args.iter().map(String::as_str))
            .chain([&*command])
            .collect();
        let log = run(Path::new(&program), &args, None, LIMIT).await?;
        let log: Vec<_> = log.lines().map(str::to_owned).collect();
        let most = usize::try_from(lines).unwrap_or(usize::MAX);
        Ok(log[log.len().saturating_sub(most)..].to_vec())
    }

    /// Until when those that are off are kept. The user may have told GitHub to keep one for ever.
    pub async fn kept(&self) -> Result<Vec<KeptMachine>, Failure> {
        let all = self.all().await?;
        let off = all
            .iter()
            .filter(|one| one.is_machine() && one.machine().state == MachineState::Stopped);
        let kept = off.filter_map(|one| {
            let until = one.retention_expires_at.as_deref().and_then(time)?;
            Some(KeptMachine {
                id: one.name.clone(),
                until: u64::try_from(until.timestamp()).ok()?,
            })
        });
        Ok(kept.collect())
    }

    /// The private half of the key that opens this computer's machines, made when first needed.
    async fn key(&self) -> Result<PathBuf, Failure> {
        let folder = self.home.join("ssh");
        let key = folder.join("key");
        if key.exists() {
            return Ok(key);
        }
        let failed =
            |error: std::io::Error| Failure::failed(format!("{}: {error}", self.home.display()));
        bcode_confined_fs::create_private_dir_all(&self.home).map_err(failed)?;
        // Others may do the same. Whoever is first puts both halves in place at once.
        let new = tempfile::tempdir_in(&self.home).map_err(failed)?;
        make_key(&new.path().join("key")).await?;
        match std::fs::rename(new.path(), &folder) {
            Err(error) if !key.exists() => Err(failed(error)),
            _ => Ok(key),
        }
    }
}

async fn make_key(path: &Path) -> Result<(), Failure> {
    let made = tokio::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "bcode", "-f"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .await;
    if made.is_ok_and(|output| output.status.success()) {
        Ok(())
    } else {
        Err(Failure::failed("ssh-keygen could not make a key"))
    }
}

/// One of the machines among all codespaces.
fn found<'a>(all: &'a [Codespace], id: &str) -> Result<&'a Codespace, Failure> {
    checked_id(id)?;
    let mut machines = all.iter().filter(|one| one.is_machine());
    machines
        .find(|one| one.name == id)
        .ok_or_else(Failure::gone)
}

#[cfg(test)]
mod title_tests {
    use super::*;

    #[test]
    fn only_marked_names_are_read_and_all_that_is_written_is_read_again() {
        for (name, attempt) in [("web", None), ("my [bcode] web", Some("12345678"))] {
            let title = Title { name, attempt };
            let text = title.text().expect("a name");
            assert_eq!(Title::read(&text), Some(title));
        }
        for other in ["web", "web [other]", "web [bcoded]", "", "]"] {
            assert_eq!(Title::read(other), None, "{other:?}");
        }
        let longest = "ä".repeat(MOST_NAMED);
        let attempt = mark("a1");
        let title = |name| Title {
            name,
            attempt: Some(&attempt),
        };
        let text = title(&longest).text().expect("the longest");
        assert_eq!(text.chars().count(), MOST);
        let too_long = format!("{longest}a");
        title(&too_long).text().expect_err("too long");
        title(" ").text().expect_err("empty");
    }

    #[test]
    fn long_names_that_nobody_chose_stay_apart() {
        let long = "a-very-long-name-of-a-project-of-mine";
        let [one, two] = [1, 2].map(|number| shortened(&format!("{long}-{number}")));
        assert_ne!(one, two);
        assert_eq!(one.chars().count(), MOST_NAMED);
        assert_eq!(shortened("web-1"), "web-1");
    }
}
