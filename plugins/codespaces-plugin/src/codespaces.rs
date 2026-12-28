//! The codespaces that this plugin made, and what can be done with them.
use crate::{
    account::Settings,
    gh::{Failure, Gh, LIMIT, MISSING, NOT_FOUND, NOT_PAID, NOT_SIGNED_IN, UNSUPPORTED, parsed},
    place::Place,
};
use bcode_machine_models::{
    KeptMachine, Machine, MachineCommand, MachineCreateRequest, MachineProviderInfo, MachineState,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

/// The shortest and the longest time without use after which GitHub stops a codespace, in minutes.
const IDLE: (u64, u64) = (5, 240);
/// The longest time that a new machine can be given, in seconds.
pub const LONGEST: u64 = IDLE.1 * 60;
/// How long GitHub may take to begin a codespace.
const CREATING: Duration = Duration::from_mins(2);
/// How many characters GitHub allows for a name.
const MOST: usize = 48;
/// How many of them are left for the user's, beside the mark and the attempt.
const MOST_NAMED: usize = MOST - " [bcode 12345678]".len();
/// Of what GitHub returns at once, the most there can be.
const PAGE: usize = 100;
/// Where a codespace keeps what happened as it was made, which `gh codespace logs` reads too.
const LOG: &str = "/workspaces/.codespaces/.persistedshare/creation.log";

/// The codespaces of the account that `gh` is signed in to.
pub struct Codespaces {
    pub gh: Gh,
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
            home: data.join("codespaces-machines"),
            settings: Box::new(Settings::load),
        }
    }
}

/// What a codespace can run on.
#[derive(Debug, Deserialize)]
pub struct Kind {
    pub name: String,
    pub cpus: u32,
    pub memory_in_bytes: u64,
    pub storage_in_bytes: u64,
}

#[derive(Debug, Deserialize)]
pub struct Owner {
    pub login: String,
}

/// A codespace as GitHub tells it.
#[derive(Debug, Deserialize)]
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
    idle_timeout_minutes: Option<u64>,
    #[serde(default)]
    retention_expires_at: Option<String>,
    #[serde(default)]
    last_known_stop_notice: Option<String>,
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

pub fn cores_of(size: &str) -> Option<u32> {
    size.strip_suffix("-core")?.parse().ok()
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
        !matches!(
            &*self.state,
            "Shutdown" | "Archived" | "Deleted" | "Failed" | "Moved"
        )
    }

    pub fn cores(&self) -> Option<u32> {
        self.machine.as_ref().map(|machine| machine.cpus)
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
            "Shutdown" | "Archived" => {
                let notice = self.last_known_stop_notice.as_deref();
                let notice = notice.and_then(|notice| notice.lines().next());
                (MachineState::Stopped, notice.map(str::to_owned))
            }
            "ShuttingDown" => (MachineState::Stopping, None),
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
        found
            .is_machine()
            .then_some(found)
            .ok_or_else(Failure::gone)
    }

    pub async fn get(&self, id: &str) -> Result<Machine, Failure> {
        self.find(id).await.map(|one| one.machine())
    }

    /// Everything that a new machine needs before it is asked for. It makes nothing.
    pub async fn prepared(
        &self,
        request: &MachineCreateRequest,
        attempt: Option<&str>,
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
        self.is_own_cost(payer.as_deref()).await?;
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
        let all = self.all().await?;
        self.pays(kind.cpus, minutes, None, &all).await?;
        // Before there is something that costs money and cannot be reached.
        self.key().await?;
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
        })
    }

    /// Ask for a codespace, once.
    pub async fn begin(&self, start: &Start, limit: Duration) -> Result<Machine, Failure> {
        let made = self.gh.call("POST", &start.path, Some(&start.body), limit);
        parsed::<Codespace>(&made.await?).map(|made| made.machine())
    }

    pub async fn create(&self, request: &MachineCreateRequest) -> Result<Machine, Failure> {
        let start = self.prepared(request, None).await?;
        self.begin(&start, CREATING).await
    }

    async fn turn(&self, id: &str, how: &str) -> Result<Machine, Failure> {
        let path = format!("user/codespaces/{id}/{how}");
        let turned = self.gh.call("POST", &path, None, CREATING).await?;
        parsed::<Codespace>(&turned).map(|one| one.machine())
    }

    /// The time without use after which it stops stays as it was when it was made.
    pub async fn start(&self, id: &str) -> Result<Machine, Failure> {
        let all = self.all().await?;
        let one = found(&all, id)?;
        let machine = one.machine();
        if matches!(
            machine.state,
            MachineState::Running | MachineState::Starting
        ) {
            return Ok(machine);
        }
        let cores = one.cores().unwrap_or(32);
        self.pays_if_own(cores, one, &all).await?;
        self.turn(id, "start").await
    }

    pub async fn stop(&self, id: &str) -> Result<Machine, Failure> {
        let machine = self.get(id).await?;
        if matches!(
            machine.state,
            MachineState::Stopped | MachineState::Stopping
        ) {
            return Ok(machine);
        }
        self.turn(id, "stop").await
    }

    pub async fn delete(&self, id: &str) -> Result<(), Failure> {
        let gone = |result: Result<(), Failure>| match result {
            Err(failure) if failure.code == NOT_FOUND => Ok(()),
            result => result,
        };
        if let Err(failure) = self.find(id).await {
            return gone(Err(failure));
        }
        let path = format!("user/codespaces/{id}");
        gone(self.gh.call("DELETE", &path, None, LIMIT).await.map(drop))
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
        cores: u32,
        one: &Codespace,
        all: &[Codespace],
    ) -> Result<(), Failure> {
        if let Ok(account) = self.account().await
            && !account.pays(one)
        {
            let payer = one.billable_owner.as_ref().map(|owner| &*owner.login);
            return self.is_own_cost(payer).await;
        }
        self.pays(cores, one.idle_minutes(), Some(one), all).await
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
        let pays = self.pays_if_own(one.cores().unwrap_or(32), one, &all).await;
        match pays {
            // What it does there is not cut off because GitHub cannot be asked now.
            Err(failure) if failure.code == NOT_PAID => return Err(failure),
            _ => {}
        }
        let key = self.key().await?.display().to_string();
        let terminal = if terminal { "-t" } else { "-T" };
        // `gh` tells the codespace of this key's public half. The user's settings are for others.
        let args = [
            &["codespace", "ssh", "--codespace", id, "--"][..],
            &["-F", "none", "-i", &key],
            &["-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none"],
            &["-o", "BatchMode=yes", "-o", "LogLevel=ERROR"],
            &["-o", "ServerAliveInterval=15", terminal],
        ];
        Ok(MachineCommand {
            program: self.gh.program.display().to_string(),
            args: args.concat().into_iter().map(str::to_owned).collect(),
        })
    }

    /// What happened as it was made: the last so many lines.
    pub async fn logs(&self, id: &str, lines: u32) -> Result<Vec<String>, Failure> {
        let MachineCommand { args, .. } = self.reach(id, false).await?;
        let command = format!("tail -n {lines} {LOG}");
        let args: Vec<_> = (args.iter().map(String::as_str))
            .chain([&*command])
            .collect();
        let log = self.gh.run(&args, None, LIMIT).await?;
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
            let until = one.retention_expires_at.as_deref()?;
            let until = chrono::DateTime::parse_from_rfc3339(until).ok()?;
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
