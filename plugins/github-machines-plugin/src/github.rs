//! Runners lent by the workflow in `machine.yml`, through the `gh` command and its sign-in.
use crate::pipe;
use bcode_machine_models::{
    Machine, MachineCommand, MachineCreateRequest, MachineList, MachineProviderInfo, MachineState,
};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    io::{ErrorKind, Read, Write as _},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread::JoinHandle,
    time::{Duration, SystemTime},
};

/// The workflow, as it is added to a repository.
pub const WORKFLOW: &str = include_str!("../machine.yml");
const WORKFLOW_FILE: &str = "machine.yml";
const WORKFLOW_PATH: &str = ".github/workflows/machine.yml";
const NOT_FOUND: &str = "machine_not_found";
const NOT_CHOSEN: &str = "github_repository_not_chosen";
const MISSING: &str = "gh_missing";
/// The code of a failure that a sign-in solves.
const NOT_SIGNED_IN: &str = "gh_signed_out";
const UNSUPPORTED: &str = "machine_unsupported";
/// GitHub ends every job on its own runners after this.
const MOST_MINUTES: u64 = 360;
/// Keeps these identifiers apart from other providers'.
const ID_PREFIX: &str = "gh-";
/// Of what GitHub returns at once, the most there can be.
const PAGE: usize = 100;
/// How long a run can last, in seconds: GitHub gives up on a job that waited a day for its runner.
const LONGEST_RUN: u64 = (24 * 60 + MOST_MINUTES) * 60;

#[path = "more.rs"]
pub mod more;
#[path = "placing.rs"]
pub mod placing;

/// Tells apart what this process does at once.
static ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Why an operation failed.
#[derive(Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
    /// What GitHub answered, as a status of HTTP.
    status: Option<u16>,
}

impl Failure {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            status: None,
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self::new("github_failed", message)
    }

    fn gone() -> Self {
        Self::new(NOT_FOUND, "that machine no longer exists")
    }

    fn file(path: &Path, error: &std::io::Error) -> Self {
        Self::failed(format!("{}: {error}", path.display()))
    }
}

/// The chosen repositories as they are saved.
#[derive(Debug, Default)]
pub struct Saved {
    /// The usual one first.
    repositories: Vec<String>,
    /// Lines that are not understood. They stay until the user changes them.
    malformed: Vec<String>,
    /// The file they are in.
    file: PathBuf,
}

impl Saved {
    pub fn problems(&self) -> Vec<String> {
        self.malformed
            .iter()
            .map(|line| {
                format!(
                    "{} names \"{}\", which is not written as OWNER/REPOSITORY and is not used; \
                     correct or remove that line",
                    self.file.display(),
                    line.escape_debug()
                )
            })
            .collect()
    }

    /// The repositories, of which there has to be one.
    pub fn usable(&self) -> Result<&[String], Failure> {
        if !self.repositories.is_empty() {
            return Ok(&self.repositories);
        }
        if self.malformed.is_empty() {
            return Err(Failure::new(
                NOT_CHOSEN,
                "choose the repository that runs machines with `bcode github-machines init OWNER/REPOSITORY`",
            ));
        }
        Err(Failure::failed(self.problems().join("\n")))
    }
}

/// The chosen repositories' runners, and what this computer keeps to reach them.
pub struct Github {
    gh: PathBuf,
    /// Shared with `bmux machine`, so that both reach the same machines.
    home: Option<PathBuf>,
}

impl Default for Github {
    fn default() -> Self {
        let data = std::env::var_os("XDG_DATA_HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")));
        Self {
            gh: "gh".into(),
            home: data.map(|data| data.join("github-machines")),
        }
    }
}

/// One run of the workflow.
#[derive(Deserialize)]
struct Run {
    id: u64,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    display_title: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    created_at: String,
}

impl Run {
    fn is_machine(&self) -> bool {
        // A path may name its branch after an `@`.
        self.path.split('@').next() == Some(WORKFLOW_PATH)
    }

    fn name(&self) -> Option<&str> {
        self.title().map(|(name, _)| name)
    }

    /// How long its job may take, in minutes.
    fn minutes(&self) -> Option<u64> {
        self.title()?.1.split_once(" min)")?.0.parse().ok()
    }

    /// The attempt that started it, which is last. Workflows of before do not tell it.
    fn attempt(&self) -> Option<&str> {
        self.title()?.1.split_once(" min) ").map(|(_, name)| name)
    }

    /// Whether it must have ended by now, going by its age alone.
    fn is_over(&self) -> bool {
        chrono::DateTime::parse_from_rfc3339(&self.created_at).is_ok_and(|created| {
            SystemTime::now()
                .duration_since(created.into())
                .is_ok_and(|age| age.as_secs() > LONGEST_RUN)
        })
    }

    fn title(&self) -> Option<(&str, &str)> {
        self.display_title
            .strip_prefix("machine ")?
            .rsplit_once(" (")
    }
}

/// A run that is about to be started.
struct Start {
    repository: String,
    body: serde_json::Value,
    name: String,
    size: Option<String>,
}

/// What a runner says about itself. None of it is secret.
struct Way {
    ticket: String,
    host_key: String,
    user: String,
    ends: Option<u64>,
}

impl Github {
    /// This is asked before every use of a machine, so that it sends no request to GitHub, which
    /// counts them.
    pub fn describe(&self) -> MachineProviderInfo {
        let failure = self.ready().err();
        MachineProviderInfo {
            provider_id: "github".to_owned(),
            display_name: "GitHub Actions".to_owned(),
            not_set_up: failure
                .as_ref()
                .is_some_and(|failure| failure.code == NOT_CHOSEN),
            problem: failure.map(|failure| failure.message),
            existing: false,
            no_copies: true,
            disposable: true,
        }
    }

    /// Whether a repository is chosen, and only a sign-in of `gh` is missing.
    pub fn lacks_sign_in(&self) -> bool {
        let failure = self.ready().err();
        failure.is_some_and(|failure| failure.code == NOT_SIGNED_IN)
    }

    /// Whether a repository is chosen and `gh` is signed in for one.
    fn ready(&self) -> Result<(), Failure> {
        let saved = self.saved()?;
        let mut problem = None;
        for repository in saved.usable()? {
            let account = self.account(repository);
            match self.token(repository, account.as_deref()) {
                Ok(_) => return Ok(()),
                Err(failure) => problem = problem.or(Some(failure)),
            }
        }
        problem.map_or(Ok(()), Err)
    }

    /// The machines of every chosen repository. One that cannot be asked hides none of the others'.
    pub fn list(&self) -> Result<MachineList, Failure> {
        let saved = self.saved()?;
        let mut problems = saved.problems();
        let repositories = saved.usable()?;
        std::thread::scope(|scope| {
            // All are asked before the first answer is awaited.
            let mut asked = Vec::new();
            for repository in repositories {
                asked.push(scope.spawn(|| self.list_in(repository)));
            }
            let mut machines = Vec::new();
            let mut failures = Vec::new();
            for asked in asked {
                let answer = asked.join();
                match answer.unwrap_or_else(|_| Err(Failure::failed("could not ask GitHub"))) {
                    Ok(found) => machines.extend(found),
                    Err(failure) => failures.push(failure),
                }
            }
            if failures.len() == repositories.len() {
                return Err(failures.swap_remove(0));
            }
            problems.extend(failures.into_iter().map(|failure| failure.message));
            Ok(MachineList { machines, problems })
        })
    }

    fn list_in(&self, repository: &str) -> Result<Vec<Machine>, Failure> {
        let runs = self
            .runs(repository)
            .map_err(|failure| self.without_workflow(repository, failure))?;
        Ok(runs
            .iter()
            .filter(|run| run.status != "completed" && run.name().is_some())
            .filter(|run| !self.is_ending(run.id))
            .map(|run| {
                // It runs, also when it cannot be told now how to reach it.
                self.machine(repository, run).unwrap_or_else(|failure| {
                    described(run, MachineState::Starting, Some(failure.message))
                })
            })
            .collect())
    }

    /// The runs of the workflow, newest first, as far back as one can still be running.
    fn runs(&self, repository: &str) -> Result<Vec<Run>, Failure> {
        #[derive(Deserialize)]
        struct Runs {
            workflow_runs: Vec<Run>,
        }
        let mut runs: Vec<Run> = Vec::new();
        for page in 1.. {
            let Runs { workflow_runs } = self.get_json(
                repository,
                &format!(
                    "/actions/workflows/{WORKFLOW_FILE}/runs?event=workflow_dispatch&per_page={PAGE}&page={page}"
                ),
            )?;
            let is_last =
                workflow_runs.len() < PAGE || workflow_runs.last().is_some_and(Run::is_over);
            // A run that starts meanwhile moves others to the next page.
            for run in workflow_runs {
                if !runs.iter().any(|known| known.id == run.id) {
                    runs.push(run);
                }
            }
            if is_last {
                break;
            }
        }
        Ok(runs)
    }

    /// Whether it was deleted from here. GitHub takes a while to end it.
    fn is_ending(&self, run: u64) -> bool {
        self.folder(run)
            .is_ok_and(|folder| folder.join("ending").exists())
    }

    /// Say what is missing when GitHub did not find a repository's workflow.
    fn without_workflow(&self, repository: &str, failure: Failure) -> Failure {
        self.explain(repository, failure, || {
            Failure::failed(format!(
                "{repository} has no machine workflow; add it with `bcode github-machines init {repository}`, or stop using it with `bcode github-machines forget {repository}`"
            ))
        })
    }

    /// Say what is missing when GitHub did not find something in a repository: the repository
    /// itself, or else `what`. Other failures stay as they are.
    fn explain(
        &self,
        repository: &str,
        failure: Failure,
        what: impl FnOnce() -> Failure,
    ) -> Failure {
        if failure.code != NOT_FOUND {
            return failure;
        }
        let status = failure.status;
        let explained = match self.call(repository, "", "GET", None) {
            Ok(_) => what(),
            Err(failure) if failure.code == NOT_FOUND => Failure::failed(format!(
                "GitHub shows no repository {repository} to {}; check its name and that this account may see it",
                self.account(repository)
                    .unwrap_or_else(|| "the active account of gh".to_owned())
            )),
            Err(failure) => return failure,
        };
        Failure {
            status,
            ..explained
        }
    }

    pub fn get(&self, id: &str) -> Result<Machine, Failure> {
        let (repository, run) = self.find(id)?;
        if self.is_ending(run.id) {
            return Err(Failure::gone());
        }
        self.machine(&repository, &run)
    }

    pub fn create(&self, request: &MachineCreateRequest) -> Result<Machine, Failure> {
        let start = self.prepared(request, None)?;
        self.start(&start, None)
            .map_err(|failure| self.without_workflow(&start.repository, failure))
    }

    /// Everything that a new machine needs before it is asked for. It starts nothing.
    fn prepared(
        &self,
        request: &MachineCreateRequest,
        attempt: Option<&str>,
    ) -> Result<Start, Failure> {
        #[derive(Deserialize)]
        struct Repository {
            default_branch: String,
        }
        if request.copy_of.is_some() {
            return Err(Failure::new(
                UNSUPPORTED,
                "a GitHub runner cannot be copied",
            ));
        }
        let minutes = request.lifetime_seconds.div_ceil(60).max(1);
        if minutes > MOST_MINUTES {
            return Err(Failure::new(
                UNSUPPORTED,
                "a GitHub runner lasts at most 6 hours; use --hours 6 or less",
            ));
        }
        let repository = self.repository(request.project.as_deref(), request.origin.as_deref())?;
        let key = self.key()?;
        pipe::ensure(&self.home()?)?;
        let branch: Repository = self
            .get_json(&repository, "")
            .map_err(|failure| self.without_workflow(&repository, failure))?;
        let mut inputs = serde_json::json!({
            "name": request.name,
            "key": key,
            "minutes": minutes.to_string(),
        });
        if let Some(runner) = &request.size {
            inputs["runner"] = runner.as_str().into();
        }
        if let Some(attempt) = attempt {
            inputs["attempt"] = attempt.into();
        }
        Ok(Start {
            body: serde_json::json!({
                "ref": branch.default_branch,
                "return_run_details": true,
                "inputs": inputs,
            }),
            repository,
            name: request.name.clone(),
            size: request.size.clone(),
        })
    }

    /// Start a run. After `end`, nothing more is asked for.
    fn start(&self, start: &Start, end: Option<SystemTime>) -> Result<Machine, Failure> {
        #[derive(Deserialize)]
        struct Started {
            workflow_run_id: u64,
        }
        let started = self.call_until(
            &start.repository,
            &format!("/actions/workflows/{WORKFLOW_FILE}/dispatches"),
            "POST",
            Some(&start.body),
            end,
        )?;
        let started: Started = parsed(&started)?;
        // It runs now. Without the note, it is looked for in every repository.
        let _ = self.note(started.workflow_run_id, &start.repository);
        Ok(Machine {
            id: format!("{ID_PREFIX}{}", started.workflow_run_id),
            name: start.name.clone(),
            state: MachineState::Starting,
            detail: None,
            stops_at: None,
            size: start.size.clone(),
        })
    }

    /// End the run, and with it the machine.
    pub fn delete(&self, id: &str) -> Result<(), Failure> {
        let (repository, run) = match self.find(id) {
            Err(failure) if failure.code == NOT_FOUND => return Ok(()),
            found => found?,
        };
        let folder = self.folder(run.id)?;
        if run.status == "completed" {
            let _ = std::fs::remove_dir_all(folder);
            return Ok(());
        }
        self.call(
            &repository,
            &format!("/actions/runs/{}/cancel", run.id),
            "POST",
            None,
        )?;
        // GitHub takes a while to end it.
        bcode_confined_fs::create_private_dir_all(&folder)
            .and_then(|()| std::fs::write(folder.join("ending"), ""))
            .map_err(|error| Failure::file(&folder, &error))
    }

    pub fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, Failure> {
        let run = run_id(id)?;
        let repository = match self.noted(run) {
            Some(repository) => repository,
            None => self.find(id)?.0,
        };
        let folder = self.folder(run)?;
        let way = self
            .way(&repository, run, None)?
            .ok_or_else(|| Failure::failed("that machine cannot be reached yet"))?;
        let home = self.home()?;
        let pipe = pipe::ensure(&home)?;
        let known = folder.join("known_hosts");
        std::fs::write(&known, format!("machine {}\n", way.host_key))
            .map_err(|error| Failure::file(&known, &error))?;
        let option = |name: &str, value: &str| ["-o".to_owned(), format!("{name}={value}")];
        let mut args = vec![
            // The user's own settings are for other hosts.
            "-F".to_owned(),
            "none".to_owned(),
            if terminal { "-t" } else { "-T" }.to_owned(),
        ];
        args.extend(option("IdentityFile", &quoted(&home.join("id_ed25519"))));
        args.extend(option("IdentitiesOnly", "yes"));
        args.extend(option("IdentityAgent", "none"));
        args.extend(option("UserKnownHostsFile", &quoted(&known)));
        args.extend(option("HostKeyAlias", "machine"));
        args.extend(option("StrictHostKeyChecking", "yes"));
        args.extend(option("ServerAliveInterval", "15"));
        args.extend(option(
            "ProxyCommand",
            // It announces the key it makes up for each connection.
            &format!("{} connect {} 2>/dev/null", quoted(&pipe), way.ticket),
        ));
        args.extend(["--".to_owned(), format!("{}@machine", way.user)]);
        Ok(MachineCommand {
            program: "ssh".to_owned(),
            args,
        })
    }

    /// Use a repository for machines and make it the usual one, adding the workflow unless it has
    /// one. Returns whether it was added.
    pub fn init(&self, repository: &str, account: Option<&str>) -> Result<bool, Failure> {
        checked_repository(repository)?;
        if let Some(account) = account {
            self.use_account(repository, account)?;
        }
        let path = format!("/contents/{WORKFLOW_PATH}");
        let added = match self.call(repository, &path, "GET", None) {
            Ok(_) => false,
            Err(failure) if failure.code == NOT_FOUND => {
                self.call(
                    repository,
                    &path,
                    "PUT",
                    Some(&serde_json::json!({
                        // It changes nothing that is worth testing.
                        "message": "Add the machine workflow [skip ci]",
                        "content": encoded(WORKFLOW.as_bytes()),
                    })),
                )
                .map_err(|failure| {
                    self.explain(repository, failure, || {
                        Failure::failed(format!(
                            "GitHub does not let this account add the workflow to {repository}; it needs to write there, and gh the `workflow` scope, which `bcode machine login github` gives"
                        ))
                    })
                })?;
                true
            }
            Err(failure) => return Err(failure),
        };
        let mut saved = self.saved()?;
        let chosen = &mut saved.repositories;
        chosen.retain(|other| !is_same(other, repository));
        chosen.insert(0, repository.to_owned());
        self.choose(&saved)?;
        Ok(added)
    }

    /// Stop using a repository. Its workflow stays. Returns the usual one of those still in use,
    /// if any.
    pub fn forget(&self, repository: &str) -> Result<Option<String>, Failure> {
        let mut saved = self.saved()?;
        let before = saved.usable()?.len();
        saved
            .repositories
            .retain(|other| !is_same(other, repository));
        if saved.repositories.len() == before {
            return Err(Failure::failed(format!("{repository} is not in use")));
        }
        self.choose(&saved)?;
        Ok(saved.repositories.into_iter().next())
    }

    /// The account of `gh` that is used for a repository, unless it is the active one.
    fn account(&self, repository: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.home().ok()?.join("accounts")).ok()?;
        text.lines()
            .filter_map(|line| line.split_once(' '))
            .find(|(name, _)| is_same(name, repository))
            .map(|(_, account)| account.to_owned())
    }

    fn use_account(&self, repository: &str, account: &str) -> Result<(), Failure> {
        let valid = !account.is_empty()
            && !account.starts_with('-')
            && account
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
        if !valid {
            return Err(Failure::failed("that is not the name of a GitHub account"));
        }
        let home = self.home()?;
        let path = home.join("accounts");
        let mut text: String = read(&path)?
            .lines()
            // A line that is not understood stays.
            .filter(|line| {
                line.split_once(' ')
                    .is_none_or(|(name, _)| !is_same(name, repository))
            })
            .flat_map(|line| [line, "\n"])
            .collect();
        text.extend([repository, " ", account, "\n"]);
        replace(&path, &text)
    }

    /// Save the chosen repositories, with the lines that were not understood.
    fn choose(&self, saved: &Saved) -> Result<(), Failure> {
        let home = self.home()?;
        let lines = saved.repositories.iter().chain(&saved.malformed);
        let text: String = lines.flat_map(|line| [line, "\n"]).collect();
        replace(&home.join("repositories"), &text)?;
        let usual = home.join("repository");
        if let Some(repository) = saved.repositories.first() {
            return replace(&usual, repository);
        }
        match std::fs::remove_file(&usual) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(Failure::file(&usual, &error)),
            _ => Ok(()),
        }
    }

    fn machine(&self, repository: &str, run: &Run) -> Result<Machine, Failure> {
        let mut stops_at = None;
        let (state, detail) = match run.status.as_str() {
            "completed" => (
                MachineState::Failed,
                Some(format!(
                    "its run ended: {}, see {}",
                    run.conclusion.as_deref().unwrap_or("unknown"),
                    run.html_url
                )),
            ),
            "in_progress" => match self.way(repository, run.id, Some(run))? {
                Some(way) => {
                    stops_at = way.ends;
                    (MachineState::Running, None)
                }
                None => (
                    MachineState::Starting,
                    Some("the runner is being prepared".to_owned()),
                ),
            },
            _ => (
                MachineState::Starting,
                Some(
                    "waiting for a free runner; other jobs of the repository's owner may come first"
                        .to_owned(),
                ),
            ),
        };
        Ok(Machine {
            stops_at,
            ..described(run, state, detail)
        })
    }

    /// A machine's run and the repository it is in.
    fn find(&self, id: &str) -> Result<(String, Run), Failure> {
        let number = run_id(id)?;
        let repositories = match self.noted(number) {
            Some(repository) => vec![repository],
            None => self.saved()?.usable()?.to_vec(),
        };
        let mut problem = None;
        for repository in repositories {
            match self.run(&repository, id) {
                Ok(run) => return Ok((repository, run)),
                Err(failure) if failure.code == NOT_FOUND => {}
                // It may be in another one.
                Err(failure) => problem = Some(failure),
            }
        }
        Err(problem.unwrap_or_else(Failure::gone))
    }

    /// Remember which repository a run is in, which its number does not tell.
    fn note(&self, run: u64, repository: &str) -> Result<(), Failure> {
        let folder = self.folder(run)?;
        bcode_confined_fs::create_private_dir_all(&folder)
            .and_then(|()| std::fs::write(folder.join("repository"), repository))
            .map_err(|error| Failure::file(&folder, &error))
    }

    fn noted(&self, run: u64) -> Option<String> {
        let text = std::fs::read_to_string(self.folder(run).ok()?.join("repository")).ok()?;
        checked_repository(text.trim()).ok().map(str::to_owned)
    }

    fn run(&self, repository: &str, id: &str) -> Result<Run, Failure> {
        let id = run_id(id)?;
        let run: Run = self
            .get_json(repository, &format!("/actions/runs/{id}"))
            .map_err(|failure| self.explain(repository, failure, Failure::gone))?;
        if run.is_machine() {
            Ok(run)
        } else {
            Err(Failure::gone())
        }
    }

    /// How to reach a runner, once it has said so. It never changes, so it is asked for once.
    /// `known` is the run where it was read already.
    fn way(&self, repository: &str, run: u64, known: Option<&Run>) -> Result<Option<Way>, Failure> {
        #[derive(Deserialize)]
        struct Artifacts {
            artifacts: Vec<Artifact>,
        }
        #[derive(Deserialize)]
        struct Artifact {
            name: String,
        }
        let folder = self.folder(run)?;
        let share = folder.join("share");
        if !share.exists() {
            let found: Artifacts =
                self.get_json(repository, &format!("/actions/runs/{run}/artifacts"))?;
            if !found
                .artifacts
                .iter()
                .any(|artifact| artifact.name == "machine")
            {
                return Ok(None);
            }
            // Others may do the same. Whoever is first puts the files in place whole.
            let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
            let new = folder.join(format!("new-{}-{attempt}", std::process::id()));
            let _ = std::fs::remove_dir_all(&new);
            bcode_confined_fs::create_private_dir_all(&new)
                .map_err(|error| Failure::file(&new, &error))?;
            self.gh(
                repository,
                &[
                    "run",
                    "download",
                    &run.to_string(),
                    "--repo",
                    repository,
                    "--name",
                    "machine",
                    "--dir",
                    &new.display().to_string(),
                ],
                None,
            )?;
            // A repository may still have a workflow that counts from when the machine was ready.
            let ends = known.map_or_else(
                || {
                    let run = self.run(repository, &format!("{ID_PREFIX}{run}")).ok()?;
                    self.ends(repository, &run)
                },
                |known| self.ends(repository, known),
            );
            if let Some(ends) = ends {
                let path = new.join("ends");
                std::fs::write(&path, ends.to_string())
                    .map_err(|error| Failure::file(&path, &error))?;
            }
            if std::fs::rename(&new, &share).is_err() {
                let _ = std::fs::remove_dir_all(&new);
            }
        }
        let part = |name: &str| {
            let path = share.join(name);
            std::fs::read_to_string(&path)
                .map(|text| text.trim().to_owned())
                .map_err(|error| Failure::file(&path, &error))
        };
        let way = Way {
            ticket: part("ticket")?,
            host_key: part("host_key")?,
            user: part("user")?,
            ends: part("ends").ok().and_then(|ends| ends.parse().ok()),
        };
        // These become parts of a command.
        let word = |text: &str, others: &[u8]| {
            !text.is_empty()
                && !text.starts_with('-')
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || others.contains(&byte))
        };
        let key = way.host_key.strip_prefix("ssh-ed25519 ");
        if word(&way.ticket, b"")
            && word(&way.user, b"-_")
            && key.is_some_and(|key| word(key, b"+/="))
        {
            Ok(Some(way))
        } else {
            Err(Failure::failed("the runner's answer is not understood"))
        }
    }

    /// When GitHub ends a run's job, whose time limit counts from its start.
    fn ends(&self, repository: &str, run: &Run) -> Option<u64> {
        #[derive(Deserialize)]
        struct Jobs {
            jobs: Vec<Job>,
        }
        #[derive(Deserialize)]
        struct Job {
            name: String,
            started_at: Option<String>,
        }
        let minutes = run.minutes()?;
        let jobs: Jobs = self
            .get_json(repository, &format!("/actions/runs/{}/jobs", run.id))
            .ok()?;
        let job = jobs.jobs.into_iter().find(|job| job.name == "machine")?;
        let started = chrono::DateTime::parse_from_rfc3339(&job.started_at?).ok()?;
        let started = u64::try_from(started.timestamp()).ok()?;
        Some(started + minutes * 60)
    }

    fn home(&self) -> Result<PathBuf, Failure> {
        self.home
            .clone()
            .ok_or_else(|| Failure::failed("the home directory is unknown"))
    }

    fn folder(&self, run: u64) -> Result<PathBuf, Failure> {
        Ok(self.home()?.join("runs").join(run.to_string()))
    }

    /// The chosen repositories, the usual one first, and what else is saved as such.
    pub fn saved(&self) -> Result<Saved, Failure> {
        let home = self.home()?;
        let file = home.join("repositories");
        // `bmux machine` knows only the usual one, which may be all there is.
        let usual = read(&home.join("repository"))?;
        let all = read(&file)?;
        let mut saved = Saved {
            file,
            ..Saved::default()
        };
        for line in usual.lines().chain(all.lines()).map(str::trim) {
            let mut names = line.split_whitespace();
            if names.any(|name| checked_repository(name).is_err()) {
                if !saved.malformed.iter().any(|other| other == line) {
                    saved.malformed.push(line.to_owned());
                }
                continue;
            }
            for name in line.split_whitespace() {
                if !saved.repositories.iter().any(|other| is_same(other, name)) {
                    saved.repositories.push(name.to_owned());
                }
            }
        }
        Ok(saved)
    }

    /// The repository for a new machine: the named one, the one that is worked on, or the usual one.
    fn repository(&self, named: Option<&str>, origin: Option<&str>) -> Result<String, Failure> {
        let saved = self.saved()?;
        let chosen = saved.usable()?;
        let Some(named) = named else {
            let worked_on = origin.and_then(on_github);
            if let Some(found) = chosen
                .iter()
                .find(|repository| worked_on.is_some_and(|origin| is_same(repository, origin)))
            {
                return Ok(found.clone());
            }
            return Ok(chosen[0].clone());
        };
        chosen
            .iter()
            .find(|repository| is_same(repository, named))
            .cloned()
            .ok_or_else(|| {
                Failure::failed(format!(
                    "allow {named} to run machines first, with `bcode github-machines init {named}`"
                ))
            })
    }

    /// The public half of the key that opens this computer's machines, made when first needed.
    fn key(&self) -> Result<String, Failure> {
        let home = self.home()?;
        let private = home.join("id_ed25519");
        if !private.exists() {
            bcode_confined_fs::create_private_dir_all(&home)
                .map_err(|error| Failure::file(&home, &error))?;
            let made = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f"])
                .arg(&private)
                .stdin(Stdio::null())
                .output();
            if !made.is_ok_and(|output| output.status.success()) {
                return Err(Failure::failed("ssh-keygen could not make a key"));
            }
        }
        let public = home.join("id_ed25519.pub");
        std::fs::read_to_string(&public)
            .map(|key| key.trim().to_owned())
            .map_err(|error| Failure::file(&public, &error))
    }

    fn get_json<T: DeserializeOwned>(&self, repository: &str, path: &str) -> Result<T, Failure> {
        parsed(&self.call(repository, path, "GET", None)?)
    }

    /// Call GitHub's API about a repository. `path` is what follows its name.
    fn call(
        &self,
        repository: &str,
        path: &str,
        method: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<String, Failure> {
        self.call_until(repository, path, method, body, None)
    }

    /// As `call`, but given up at `end`.
    fn call_until(
        &self,
        repository: &str,
        path: &str,
        method: &str,
        body: Option<&serde_json::Value>,
        end: Option<SystemTime>,
    ) -> Result<String, Failure> {
        let path = format!("repos/{repository}{path}");
        let mut args = vec!["api", &path, "--method", method];
        if body.is_some() {
            args.extend(["--input", "-"]);
        }
        let body = body.map(ToString::to_string);
        self.gh_until(repository, &args, body.as_deref(), end)
    }

    /// Run `gh` as the account that is used for a repository.
    fn gh(&self, repository: &str, args: &[&str], input: Option<&str>) -> Result<String, Failure> {
        self.gh_until(repository, args, input, None)
    }

    fn gh_until(
        &self,
        repository: &str,
        args: &[&str],
        input: Option<&str>,
        end: Option<SystemTime>,
    ) -> Result<String, Failure> {
        let account = self.account(repository);
        let token = account.map(|account| self.token(repository, Some(&account)));
        let token = token.transpose()?;
        self.gh_as(token.as_deref().map(str::trim), args, input, end)
    }

    /// What `gh` is signed in with, as this account or the active one. It knows that without asking
    /// GitHub.
    fn token(&self, repository: &str, account: Option<&str>) -> Result<String, Failure> {
        let mut args = vec!["auth", "token"];
        args.extend(account.iter().flat_map(|account| ["--user", account]));
        self.gh_as(None, &args, None, None)
            .map_err(|failure| match (failure.code, account) {
                (MISSING, _) => failure,
                (_, Some(account)) => Failure::new(NOT_SIGNED_IN, format!(
                    "gh is not signed in as {account}, which is used for {repository}; use `bcode machine login github`"
                )),
                (_, None) => Failure::new(
                    NOT_SIGNED_IN,
                    "gh is not signed in; use `bcode machine login github`",
                ),
            })
    }

    fn gh_as(
        &self,
        token: Option<&str>,
        args: &[&str],
        input: Option<&str>,
        end: Option<SystemTime>,
    ) -> Result<String, Failure> {
        let missing = |error: std::io::Error| match error.kind() {
            ErrorKind::NotFound => Failure::new(
                MISSING,
                "install the gh command and sign in with `bcode machine login github`",
            ),
            _ => Failure::failed(format!("could not run {}: {error}", self.gh.display())),
        };
        let mut command = Command::new(&self.gh);
        if let Some(token) = token {
            command.env("GH_TOKEN", token);
        }
        let mut child = command
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(missing)?;
        if let Some(mut stdin) = child.stdin.take() {
            // A command that ends without reading its input reports its own failure.
            let _ = stdin.write_all(input.unwrap_or_default().as_bytes());
        }
        let output = finished(child, end)
            .map_err(missing)?
            .ok_or_else(|| Failure::failed("GitHub took too long to answer"))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let error = String::from_utf8_lossy(&output.stderr);
        if error.contains("(HTTP 404)") {
            // Callers know what they asked for, and mostly say more.
            let asked = args.get(1).copied().unwrap_or_default();
            return Err(Failure {
                status: Some(404),
                ..Failure::new(NOT_FOUND, format!("GitHub did not find {asked}"))
            });
        }
        let reason = error.lines().map(str::trim).find(|line| !line.is_empty());
        Err(Failure {
            status: error
                .split_once("(HTTP ")
                .and_then(|(_, rest)| rest.split_once(')')?.0.parse().ok()),
            ..Failure::failed(reason.unwrap_or("the gh command failed").to_owned())
        })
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

/// A machine as far as its run tells.
fn described(run: &Run, state: MachineState, detail: Option<String>) -> Machine {
    Machine {
        id: format!("{ID_PREFIX}{}", run.id),
        name: run.name().unwrap_or("machine").to_owned(),
        state,
        detail,
        stops_at: None,
        size: None,
    }
}

/// Whether two names are of one repository. GitHub's do not differ in case alone.
const fn is_same(one: &str, other: &str) -> bool {
    one.eq_ignore_ascii_case(other)
}

/// A file's text, which is empty when there is no such file.
fn read(path: &Path) -> Result<String, Failure> {
    match std::fs::read_to_string(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(String::new()),
        read => read.map_err(|error| Failure::file(path, &error)),
    }
}

/// Replace a file at once, so that nothing is lost when that ends early.
fn replace(path: &Path, text: &str) -> Result<(), Failure> {
    let write = || {
        let directory = path.parent().ok_or(ErrorKind::InvalidInput)?;
        bcode_confined_fs::create_private_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(text.as_bytes())?;
        file.persist(path)?;
        Ok::<_, std::io::Error>(())
    };
    write().map_err(|error| Failure::file(path, &error))
}

fn parsed<T: DeserializeOwned>(text: &str) -> Result<T, Failure> {
    serde_json::from_str(text).map_err(|_| Failure::failed("GitHub gave an unexpected answer"))
}

fn run_id(id: &str) -> Result<u64, Failure> {
    id.strip_prefix(ID_PREFIX)
        .and_then(|run| run.parse().ok())
        .ok_or_else(Failure::gone)
}

fn checked_repository(repository: &str) -> Result<&str, Failure> {
    let part = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['.', '-'])
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    repository
        .split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
        .then_some(repository)
        .ok_or_else(|| Failure::failed("a repository is written as OWNER/REPOSITORY"))
}

/// The repository in the address of a Git remote on GitHub.
fn on_github(origin: &str) -> Option<&str> {
    let (_, rest) = origin.split_once("github.com")?;
    let name = rest.strip_prefix([':', '/'])?.trim_end_matches('/');
    checked_repository(name.strip_suffix(".git").unwrap_or(name)).ok()
}

/// A path as one word of an `ssh` option, which expands `%` itself.
fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.display().to_string().replace('%', "%%"))
}

fn encoded(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
#[path = "github_tests.rs"]
mod tests;
