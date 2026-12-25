//! Runners lent by the workflow in `machine.yml`, through the `gh` command and its sign-in.
use crate::pipe;
use bcode_machine_models::{
    Machine, MachineCommand, MachineCreateRequest, MachineProviderInfo, MachineState,
};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

/// The workflow, as it is added to a repository.
pub const WORKFLOW: &str = include_str!("../machine.yml");
const WORKFLOW_FILE: &str = "machine.yml";
const WORKFLOW_PATH: &str = ".github/workflows/machine.yml";
const NOT_FOUND: &str = "machine_not_found";
const NOT_CHOSEN: &str = "github_repository_not_chosen";
const UNSUPPORTED: &str = "machine_unsupported";
/// GitHub ends every job on its own runners after this.
const MOST_MINUTES: u64 = 360;
/// Keeps these identifiers apart from other providers'.
const ID_PREFIX: &str = "gh-";

/// Tells apart what this process does at once.
static ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Why an operation failed.
#[derive(Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
}

impl Failure {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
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

/// The repository's runners, and what this computer keeps to reach them.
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
}

impl Run {
    fn is_machine(&self) -> bool {
        // A path may name its branch after an `@`.
        self.path.split('@').next() == Some(WORKFLOW_PATH)
    }

    fn name(&self) -> Option<&str> {
        let (name, _) = self
            .display_title
            .strip_prefix("machine ")?
            .rsplit_once(" (")?;
        Some(name)
    }
}

/// What a runner says about itself. None of it is secret.
struct Way {
    ticket: String,
    host_key: String,
    user: String,
    ends: Option<u64>,
}

impl Github {
    pub fn describe(&self) -> MachineProviderInfo {
        let failure = self.list().err();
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

    /// The machines of every chosen repository.
    pub fn list(&self) -> Result<Vec<Machine>, Failure> {
        let repositories = self.repositories()?;
        std::thread::scope(|scope| {
            // All are asked before the first answer is awaited.
            let mut asked = Vec::new();
            for repository in &repositories {
                asked.push(scope.spawn(|| self.list_in(repository)));
            }
            let mut machines = Vec::new();
            for asked in asked {
                let answer = asked.join();
                machines.extend(
                    answer.unwrap_or_else(|_| Err(Failure::failed("could not ask GitHub")))?,
                );
            }
            Ok(machines)
        })
    }

    fn list_in(&self, repository: &str) -> Result<Vec<Machine>, Failure> {
        #[derive(Deserialize)]
        struct Runs {
            workflow_runs: Vec<Run>,
        }
        let runs: Runs = self
            .get_json(
                repository,
                &format!("/actions/workflows/{WORKFLOW_FILE}/runs?event=workflow_dispatch&per_page=100"),
            )
            .map_err(|failure| {
                if failure.code == NOT_FOUND {
                    Failure::failed(format!(
                        "{repository} has no machine workflow; add it with `bcode github-machines init {repository}`, or stop using it with `bcode github-machines forget {repository}`"
                    ))
                } else {
                    failure
                }
            })?;
        runs.workflow_runs
            .into_iter()
            .filter(|run| run.status != "completed" && run.name().is_some())
            .filter(|run| {
                !self
                    .folder(run.id)
                    .is_ok_and(|folder| folder.join("ending").exists())
            })
            .map(|run| self.machine(repository, &run))
            .collect()
    }

    pub fn get(&self, id: &str) -> Result<Machine, Failure> {
        let (repository, run) = self.find(id)?;
        self.machine(&repository, &run)
    }

    pub fn create(&self, request: &MachineCreateRequest) -> Result<Machine, Failure> {
        #[derive(Deserialize)]
        struct Repository {
            default_branch: String,
        }
        #[derive(Deserialize)]
        struct Started {
            workflow_run_id: u64,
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
        let branch: Repository = self.get_json(&repository, "")?;
        let mut inputs = serde_json::json!({
            "name": request.name,
            "key": key,
            "minutes": minutes.to_string(),
        });
        if let Some(runner) = &request.size {
            inputs["runner"] = runner.as_str().into();
        }
        let started = self.call(
            &repository,
            &format!("/actions/workflows/{WORKFLOW_FILE}/dispatches"),
            "POST",
            Some(&serde_json::json!({
                "ref": branch.default_branch,
                "return_run_details": true,
                "inputs": inputs,
            })),
        )?;
        let started: Started = parsed(&started)?;
        self.note(started.workflow_run_id, &repository)?;
        Ok(Machine {
            id: format!("{ID_PREFIX}{}", started.workflow_run_id),
            name: request.name.clone(),
            state: MachineState::Starting,
            detail: None,
            stops_at: None,
            size: request.size.clone(),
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
        std::fs::create_dir_all(&folder)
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
            .way(&repository, run)?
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

    /// Use a repository for machines, and for those that name none, adding the workflow unless it
    /// has one. Returns whether it was added.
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
                )?;
                true
            }
            Err(failure) => return Err(failure),
        };
        let mut chosen = self.repositories().unwrap_or_default();
        chosen.retain(|other| other != repository);
        chosen.insert(0, repository.to_owned());
        self.choose(&chosen)?;
        Ok(added)
    }

    /// Stop using a repository. Its workflow stays. Returns the one that machines now use unless
    /// they name another.
    pub fn forget(&self, repository: &str) -> Result<Option<String>, Failure> {
        let mut chosen = self.repositories()?;
        let before = chosen.len();
        chosen.retain(|other| other != repository);
        if chosen.len() == before {
            return Err(Failure::failed(format!("{repository} is not in use")));
        }
        self.choose(&chosen)?;
        Ok(chosen.into_iter().next())
    }

    /// The account of `gh` that is used for a repository, unless it is the active one.
    fn account(&self, repository: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.home().ok()?.join("accounts")).ok()?;
        text.lines()
            .filter_map(|line| line.split_once(' '))
            .find(|(name, _)| *name == repository)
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
        let mut text: String = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter(|line| {
                line.split_once(' ')
                    .is_some_and(|(name, _)| name != repository)
            })
            .flat_map(|line| [line, "\n"])
            .collect();
        text.extend([repository, " ", account, "\n"]);
        std::fs::create_dir_all(&home)
            .and_then(|()| std::fs::write(&path, text))
            .map_err(|error| Failure::file(&path, &error))
    }

    /// Save the chosen repositories, the usual one first.
    fn choose(&self, repositories: &[String]) -> Result<(), Failure> {
        let home = self.home()?;
        let usual = home.join("repository");
        std::fs::create_dir_all(&home)
            .and_then(|()| std::fs::write(home.join("repositories"), repositories.join("\n")))
            .and_then(|()| {
                repositories.first().map_or_else(
                    || std::fs::remove_file(&usual),
                    |repository| std::fs::write(&usual, repository),
                )
            })
            .map_err(|error| Failure::file(&home, &error))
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
            "in_progress" => match self.way(repository, run.id)? {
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
                    "waiting for a free runner; your account's other jobs may come first"
                        .to_owned(),
                ),
            ),
        };
        Ok(Machine {
            id: format!("{ID_PREFIX}{}", run.id),
            name: run.name().unwrap_or("machine").to_owned(),
            state,
            detail,
            stops_at,
            size: None,
        })
    }

    /// A machine's run and the repository it is in.
    fn find(&self, id: &str) -> Result<(String, Run), Failure> {
        let number = run_id(id)?;
        let repositories = match self.noted(number) {
            Some(repository) => vec![repository],
            None => self.repositories()?,
        };
        for repository in repositories {
            match self.run(&repository, id) {
                Ok(run) => return Ok((repository, run)),
                Err(failure) if failure.code == NOT_FOUND => {}
                Err(failure) => return Err(failure),
            }
        }
        Err(Failure::gone())
    }

    /// Remember which repository a run is in, which its number does not tell.
    fn note(&self, run: u64, repository: &str) -> Result<(), Failure> {
        let folder = self.folder(run)?;
        std::fs::create_dir_all(&folder)
            .and_then(|()| std::fs::write(folder.join("repository"), repository))
            .map_err(|error| Failure::file(&folder, &error))
    }

    fn noted(&self, run: u64) -> Option<String> {
        let text = std::fs::read_to_string(self.folder(run).ok()?.join("repository")).ok()?;
        checked_repository(text.trim()).ok().map(str::to_owned)
    }

    fn run(&self, repository: &str, id: &str) -> Result<Run, Failure> {
        let id = run_id(id)?;
        let run: Run = self.get_json(repository, &format!("/actions/runs/{id}"))?;
        if run.is_machine() {
            Ok(run)
        } else {
            Err(Failure::gone())
        }
    }

    /// How to reach a runner, once it has said so. It never changes, so it is asked for once.
    fn way(&self, repository: &str, run: u64) -> Result<Option<Way>, Failure> {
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
            std::fs::create_dir_all(&new).map_err(|error| Failure::file(&new, &error))?;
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

    fn home(&self) -> Result<PathBuf, Failure> {
        self.home
            .clone()
            .ok_or_else(|| Failure::failed("the home directory is unknown"))
    }

    fn folder(&self, run: u64) -> Result<PathBuf, Failure> {
        Ok(self.home()?.join("runs").join(run.to_string()))
    }

    /// The chosen repositories, the usual one first.
    pub fn repositories(&self) -> Result<Vec<String>, Failure> {
        let home = self.home()?;
        // `bmux machine` knows only the usual one, which may be all there is.
        let usual = std::fs::read_to_string(home.join("repository")).map_err(|_| {
            Failure::new(
                NOT_CHOSEN,
                "choose the repository that runs machines with `bcode github-machines init OWNER/REPOSITORY`",
            )
        })?;
        let others = std::fs::read_to_string(home.join("repositories")).unwrap_or_default();
        let mut chosen: Vec<String> = Vec::new();
        for repository in std::iter::once(usual.trim()).chain(others.split_whitespace()) {
            let repository = checked_repository(repository)?;
            if !chosen.iter().any(|other| other == repository) {
                chosen.push(repository.to_owned());
            }
        }
        Ok(chosen)
    }

    /// The repository for a new machine: the named one, the one that is worked on, or the usual one.
    fn repository(&self, named: Option<&str>, origin: Option<&str>) -> Result<String, Failure> {
        let chosen = self.repositories()?;
        let Some(named) = named else {
            let worked_on = origin.and_then(on_github);
            if let Some(found) = chosen.iter().find(|repository| {
                worked_on.is_some_and(|origin| repository.eq_ignore_ascii_case(origin))
            }) {
                return Ok(found.clone());
            }
            return chosen.into_iter().next().ok_or_else(Failure::gone);
        };
        chosen
            .into_iter()
            // GitHub's names do not differ in case alone.
            .find(|repository| repository.eq_ignore_ascii_case(named))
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
            std::fs::create_dir_all(&home).map_err(|error| Failure::file(&home, &error))?;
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
        let path = format!("repos/{repository}{path}");
        let mut args = vec!["api", &path, "--method", method];
        if body.is_some() {
            args.extend(["--input", "-"]);
        }
        self.gh(repository, &args, body.map(ToString::to_string).as_deref())
    }

    /// Run `gh` as the account that is used for a repository.
    fn gh(&self, repository: &str, args: &[&str], input: Option<&str>) -> Result<String, Failure> {
        let Some(account) = self.account(repository) else {
            return self.gh_as(None, args, input);
        };
        let token = self
            .gh_as(None, &["auth", "token", "--user", &account], None)
            .map_err(|_| {
                Failure::failed(format!(
                    "gh is not signed in as {account}, which is used for {repository}; use `gh auth login`"
                ))
            })?;
        self.gh_as(Some(token.trim()), args, input)
    }

    fn gh_as(
        &self,
        token: Option<&str>,
        args: &[&str],
        input: Option<&str>,
    ) -> Result<String, Failure> {
        let missing = |_| {
            Failure::new(
                "gh_missing",
                "install the gh command and sign in with `gh auth login`",
            )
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
        let output = child.wait_with_output().map_err(missing)?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let error = String::from_utf8_lossy(&output.stderr);
        if error.contains("(HTTP 404)") {
            return Err(Failure::gone());
        }
        let reason = error.lines().map(str::trim).find(|line| !line.is_empty());
        Err(Failure::failed(
            reason.unwrap_or("the gh command failed").to_owned(),
        ))
    }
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
