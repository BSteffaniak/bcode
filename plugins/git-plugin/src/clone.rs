//! Cloning one version of a repository, and checking what a directory holds.
//!
//! A clone is made in a directory of its own beside the destination, checked there, and only then
//! renamed into place, so a destination never holds an unfinished clone. A destination that is not
//! empty is only read: it is used again when it holds the requested remote and ref.

use crate::GitError;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_tool_runtime::{ProcessExecutionRequest, ProcessTermination, ToolExecutionRuntime};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

/// How long a clone may take, all of its Git commands together.
const TIME_LIMIT: Duration = Duration::from_mins(10);
/// How long stopped Git commands get to end before they are abandoned.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// Output kept of each Git command.
const OUTPUT_LIMIT: usize = 256 * 1024;
/// Variables that would point Git at another repository than the one it is run for.
const REPOSITORY_VARIABLES: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_SHALLOW_FILE",
];

/// Settings a clone may have for Git to compare its files: those that Git writes itself, and
/// others that only name or number something. Any other can make Git run a program. A `*` is the
/// name of a remote or branch, or a URL.
const PLAIN_SETTINGS: [&str; 25] = [
    "core.repositoryformatversion",
    "core.filemode",
    "core.bare",
    "core.logallrefupdates",
    "core.ignorecase",
    "core.precomposeunicode",
    "core.symlinks",
    "core.autocrlf",
    "core.eol",
    "core.longpaths",
    "core.sparsecheckout",
    "core.sparsecheckoutcone",
    "extensions.objectformat",
    "extensions.refstorage",
    "extensions.worktreeconfig",
    "index.sparse",
    "remote.*.url",
    "remote.*.fetch",
    "remote.*.tagopt",
    "branch.*.remote",
    "branch.*.merge",
    "user.name",
    "user.email",
    // Git LFS writes these while it clones.
    "lfs.repositoryformatversion",
    "lfs.*.access",
];
/// The setting for the ref that a clone was made for, which is empty for the remote's default.
const REQUESTED_REF: &str = "bcodeclone.ref";
/// The setting for the commit that a clone was made at.
const CLONED_COMMIT: &str = "bcodeclone.commit";

/// The settings in a clone's own configuration files, read without following or applying them.
#[derive(Debug, Default)]
struct Settings {
    /// Each name with its value, in the order of the files.
    entries: Vec<(String, String)>,
    /// Whether a file could not be read.
    incomplete: bool,
}

impl Settings {
    /// Adds the output of `git config --null --list`.
    fn add(&mut self, listed: &str) {
        for entry in listed.split_terminator('\0') {
            let (name, value) = entry.split_once('\n').unwrap_or((entry, ""));
            self.entries.push((name.to_owned(), value.to_owned()));
        }
    }

    fn get(&self, name: &str) -> Option<&str> {
        let mut entries = self.entries.iter().rev();
        entries
            .find(|(entry, _)| entry == name)
            .map(|(_, value)| value.as_str())
    }

    /// Whether none of the settings can make Git run a program.
    fn are_plain(&self) -> bool {
        !self.incomplete
            && self.entries.iter().all(|(name, _)| {
                // What is between the first and the last dot can contain dots itself.
                let section = name.split('.').next().unwrap_or_default();
                let variable = name.rsplit('.').next().unwrap_or_default();
                let pattern = if name.len() > section.len() + variable.len() + 1 {
                    format!("{section}.*.{variable}")
                } else {
                    name.clone()
                };
                [REQUESTED_REF, CLONED_COMMIT].contains(&pattern.as_str())
                    || PLAIN_SETTINGS.contains(&pattern.as_str())
            })
    }
}

/// Whether the files of a clone differ from its commit, or its branch from the remote's.
/// Submodules are not looked into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalChanges {
    No,
    Yes,
    /// The files were not compared.
    Unknown,
}

/// What Git says a clone holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// The URL of `origin`.
    pub remote: String,
    /// The checked out commit.
    pub commit: String,
    /// The checked out branch, unless `HEAD` is detached.
    pub branch: Option<String>,
    /// The tags of the commit.
    tags: Vec<String>,
    /// The commit of `branch` on the remote when it was last fetched.
    remote_commit: Option<String>,
    /// The remote's default branch, where the clone has it.
    default_branch: Option<String>,
    /// The ref that the clone was made for, empty for the remote's default, while `HEAD` still is
    /// the commit it was made at.
    recorded_ref: Option<String>,
    pub local_changes: LocalChanges,
}

/// The kind of ref a checkout is at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    Branch,
    Tag,
    Commit,
}

impl Checkout {
    /// The ref that is checked out, if it is the requested one. Without a requested ref that is
    /// the remote's default branch.
    pub fn matching_ref(&self, requested: Option<&str>) -> Option<(String, RefKind)> {
        // A branch that only exists here is none of the remote's.
        let branch = self
            .branch
            .as_ref()
            .filter(|_| self.remote_commit.is_some());
        // Git keeps no trace of the ref that led to a detached `HEAD`.
        let recorded =
            self.branch.is_none() && self.recorded_ref.as_deref() == Some(requested.unwrap_or(""));
        let Some(requested) = requested else {
            if recorded {
                return Some((self.commit.clone(), RefKind::Commit));
            }
            return branch
                .filter(|branch| Some(*branch) == self.default_branch.as_ref())
                .map(|branch| (branch.clone(), RefKind::Branch));
        };
        if !is_full_commit_id(requested) {
            if branch.is_some_and(|branch| branch == requested) {
                return Some((requested.to_owned(), RefKind::Branch));
            }
            if self.branch.is_none() && self.tags.iter().any(|tag| tag == requested) {
                return Some((requested.to_owned(), RefKind::Tag));
            }
        }
        if self.branch.is_none()
            && is_commit_id(requested)
            && self.commit.starts_with(&requested.to_ascii_lowercase())
        {
            return Some((self.commit.clone(), RefKind::Commit));
        }
        (recorded && !is_full_commit_id(requested)).then(|| (requested.to_owned(), RefKind::Tag))
    }

    /// The ref to name in a result: the requested one, or what is checked out without one.
    pub fn checked_out_ref(&self, requested: Option<&str>) -> (String, RefKind) {
        self.matching_ref(requested).unwrap_or_else(|| {
            self.branch.as_ref().map_or_else(
                || (self.commit.clone(), RefKind::Commit),
                |branch| (branch.clone(), RefKind::Branch),
            )
        })
    }

    /// What is there, for a message.
    pub fn describe(&self) -> String {
        let at = match (&self.branch, self.tags.first()) {
            (Some(branch), _) => format!("branch {branch}, commit {}", self.commit),
            (None, Some(tag)) => format!("tag {tag}, commit {}", self.commit),
            (None, None) => format!("commit {}", self.commit),
        };
        let changes = match self.local_changes {
            LocalChanges::No => "",
            LocalChanges::Yes => ", with local changes",
            LocalChanges::Unknown => ", perhaps with local changes",
        };
        format!("{} at {at}{changes}", without_credentials(&self.remote))
    }
}

/// Whether `value` can be the ID of a commit, complete or abbreviated.
fn is_commit_id(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether `value` is a complete SHA-1 or SHA-256 commit ID. It always means that commit, also
/// where a branch or tag has the same name.
fn is_full_commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && is_commit_id(value)
}

/// The URL without a password, and for HTTP without the user, who can be a token.
pub fn without_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let Some((user, host)) = authority.rsplit_once('@') else {
        return url.to_owned();
    };
    let user = user.split(':').next().unwrap_or_default();
    if user.is_empty() || scheme.to_ascii_lowercase().starts_with("http") {
        format!("{scheme}://{host}{path}")
    } else {
        format!("{scheme}://{user}@{host}{path}")
    }
}

/// The form of a remote URL that tells remotes apart.
pub fn remote_identity(url: &str) -> String {
    let url = without_credentials(url);
    let url = url.trim_end_matches('/');
    url.strip_suffix(".git").unwrap_or(url).to_owned()
}

/// Runs the Git commands of one clone.
pub struct Git {
    cancellation: ServiceCancellation,
    /// Added to the environment of every command.
    environment: BTreeMap<String, String>,
    limit: Duration,
    deadline: Instant,
}

impl Git {
    /// Commands that end on `cancellation` or when the time limit is over.
    pub fn new(cancellation: ServiceCancellation) -> Self {
        Self::with_limit(cancellation, BTreeMap::new(), TIME_LIMIT)
    }

    fn with_limit(
        cancellation: ServiceCancellation,
        mut environment: BTreeMap<String, String>,
        limit: Duration,
    ) -> Self {
        environment.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
        Self {
            cancellation,
            environment,
            limit,
            deadline: Instant::now() + limit,
        }
    }

    /// Puts `git_ref` of `url` at `destination`, or finds it there. Returns what is there, and
    /// whether it was before.
    pub async fn clone_to(
        mut self,
        url: &str,
        git_ref: Option<&str>,
        destination: &Path,
    ) -> Result<(Checkout, bool), GitError> {
        if is_occupied(destination)? {
            let checkout = self.existing(url, git_ref, destination).await?;
            return Ok((checkout, true));
        }
        let parent = destination.parent().ok_or_else(|| {
            GitError::InvalidRequest("Git clone destination has no parent".to_owned())
        })?;
        std::fs::create_dir_all(parent)?;
        // Removed when dropped. The name tells what it is if this process is killed before that.
        let unfinished = tempfile::Builder::new()
            .prefix(".unfinished-clone-")
            .tempdir_in(parent)?;
        let made = unfinished.path().join("repository");
        self.keep_ssh_from_asking(&made).await?;
        self.fetch(url, git_ref, &made).await?;
        let mut checkout = self.inspect(&made, true).await?;
        // A remote can have a detached `HEAD`, and no default branch then.
        let expected = git_ref.is_none() || checkout.matching_ref(git_ref).is_some();
        if !expected {
            return Err(GitError::Unexpected(checkout.describe()));
        }
        let requested = git_ref.unwrap_or_default();
        let configuration = made.join(".git").join("config");
        let configuration = path_text(&configuration)?;
        for (name, value) in [
            (REQUESTED_REF, requested),
            (CLONED_COMMIT, &checkout.commit),
        ] {
            self.run(&["config", "--file", configuration, name, value])
                .await?;
        }
        checkout.recorded_ref = Some(requested.to_owned());
        if self.cancellation.is_cancelled() {
            return Err(GitError::Cancelled);
        }
        // Only removes an empty directory, which not every platform renames over.
        let _ = std::fs::remove_dir(destination);
        match std::fs::rename(&made, destination) {
            Ok(()) => Ok((checkout, false)),
            // Another clone was faster.
            Err(_) if is_occupied(destination)? => {
                let checkout = self.existing(url, git_ref, destination).await?;
                Ok((checkout, true))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// What `destination` holds, if that is `git_ref` of `url`.
    async fn existing(
        &self,
        url: &str,
        git_ref: Option<&str>,
        destination: &Path,
    ) -> Result<Checkout, GitError> {
        let occupied = |found: String| GitError::Occupied {
            path: destination.to_path_buf(),
            found,
            wanted: format!(
                "{} at {}",
                without_credentials(url),
                git_ref.unwrap_or("its default branch")
            ),
        };
        match self.inspect(destination, false).await {
            Ok(checkout)
                if remote_identity(&checkout.remote) == remote_identity(url)
                    && checkout.matching_ref(git_ref).is_some() =>
            {
                Ok(checkout)
            }
            Ok(checkout) => Err(occupied(checkout.describe())),
            Err(GitError::NoCheckout(found)) => Err(occupied(found)),
            Err(error) => Err(error),
        }
    }

    /// Clones `git_ref` of `url` to `path`, which does not exist.
    async fn fetch(&self, url: &str, git_ref: Option<&str>, path: &Path) -> Result<(), GitError> {
        let directory = path_text(path)?;
        let clone = ["clone", "--quiet", "--origin", "origin"];
        if let Some(id) = git_ref.filter(|git_ref| is_full_commit_id(git_ref)) {
            self.run(&["init", "--quiet", "--", directory]).await?;
            let repository = ["-C", directory];
            self.run(&[&repository[..], &["remote", "add", "--", "origin", url]].concat())
                .await?;
            let fetch = ["fetch", "--quiet", "--depth", "1", "origin", id];
            let fetched = self.try_run(&[&repository[..], &fetch].concat()).await?;
            if fetched.succeeded {
                return self.check_out_commit(directory, id).await;
            }
            // Not every server gives out a commit by its ID. Then it is among all of them.
            std::fs::remove_dir_all(path)?;
        } else {
            let mut arguments = [&clone[..], &["--depth", "1"]].concat();
            if let Some(git_ref) = git_ref {
                arguments.extend(["--branch", git_ref]);
            }
            arguments.extend(["--", url, directory]);
            let cloned = self.try_run(&arguments).await?;
            if cloned.succeeded {
                return self.expect_commit(url, directory).await;
            }
            if !git_ref.is_some_and(is_commit_id) {
                return Err(cloned.failure(url));
            }
            // No branch or tag, so an abbreviated commit ID, which only the history can complete.
        }
        let everything = [&clone[..], &["--no-checkout", "--", url, directory]].concat();
        let cloned = self.try_run(&everything).await?;
        if !cloned.succeeded {
            return Err(cloned.failure(url));
        }
        self.expect_commit(url, directory).await?;
        self.check_out_commit(directory, git_ref.unwrap_or("HEAD"))
            .await
    }

    /// Explains why nothing is checked out in the finished clone at `directory`, if so.
    async fn expect_commit(&self, url: &str, directory: &str) -> Result<(), GitError> {
        let repository = ["-C", directory];
        let head = ["rev-parse", "--verify", "--quiet", "HEAD"];
        let head = self.try_run(&[&repository[..], &head].concat()).await?;
        if head.succeeded {
            return Ok(());
        }
        let refs = [&repository[..], &["ls-remote", "--quiet", "origin"]].concat();
        let refs = self.try_run(&refs).await?;
        if !refs.succeeded {
            return Err(refs.failure(url));
        }
        let url = without_credentials(url);
        Err(if refs.stdout.trim().is_empty() {
            GitError::NoCommits(url)
        } else {
            GitError::NoDefaultBranch(url)
        })
    }

    async fn check_out_commit(&self, directory: &str, id: &str) -> Result<(), GitError> {
        let commit = format!("{id}^{{commit}}");
        let checkout = ["checkout", "--quiet", "--detach", &commit, "--"];
        self.run(&[&["-C", directory][..], &checkout].concat())
            .await
            .map(drop)
    }

    /// Reads what the clone at `path` holds. `just_made` is for one that this made itself: nobody
    /// else wrote to it, and Git already ran with its configuration.
    async fn inspect(&self, path: &Path, just_made: bool) -> Result<Checkout, GitError> {
        let nothing = |what: &str| GitError::NoCheckout(what.to_owned());
        let git_directory = path.join(".git");
        // Git would otherwise go on to look for a repository around it.
        if !std::fs::symlink_metadata(&git_directory).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(nothing("something other than a clone"));
        }
        // It would name another directory whose configuration Git takes.
        if git_directory.join("commondir").exists() {
            return Err(nothing("a worktree of another repository"));
        }
        let settings = self.settings(&git_directory).await?;
        // Others may have written to the clone. When its configuration can make Git run a program,
        // only commands are left that read refs, which run none.
        let plain = just_made || settings.are_plain();
        let git_directory_option = format!("--git-dir={}", path_text(&git_directory)?);
        let work_tree_option = format!("--work-tree={}", path_text(path)?);
        let ask = async |arguments: &[&str]| -> Result<Option<String>, GitError> {
            let mut all = vec![
                "--no-optional-locks",
                // A monitor would outlive the command.
                "-c",
                "core.fsmonitor=false",
                &git_directory_option,
                &work_tree_option,
            ];
            all.extend(arguments);
            let output = self.try_run(&all).await?;
            Ok(output.succeeded.then(|| output.stdout.trim().to_owned()))
        };
        let Some(commit) = ask(&["rev-parse", "--verify", "--quiet", "HEAD"]).await? else {
            return Err(nothing(
                "a repository without a commit, or an unfinished clone",
            ));
        };
        // Git writes the index last, by way of the lock.
        if !git_directory.join("index").is_file() || git_directory.join("index.lock").exists() {
            return Err(nothing(
                "an unfinished clone, or one that another Git command is changing",
            ));
        }
        let Some(remote) = settings.get("remote.origin.url").map(str::to_owned) else {
            return Err(nothing("a repository without a remote named origin"));
        };
        let branch = ask(&["symbolic-ref", "--quiet", "HEAD"])
            .await?
            .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned));
        let remote_commit = if let Some(branch) = &branch {
            let name = format!("refs/remotes/origin/{branch}");
            ask(&["rev-parse", "--verify", "--quiet", &name]).await?
        } else {
            None
        };
        let default_branch = ask(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])
            .await?
            .and_then(|name| name.strip_prefix("refs/remotes/origin/").map(str::to_owned));
        // These two read objects and files, for which Git can run what is configured.
        let (tags, status) = if plain {
            // A submodule has a configuration of its own.
            let status = ["status", "--porcelain", "--ignore-submodules=all"];
            let Some(status) = ask(&status).await? else {
                return Err(nothing("a clone whose files Git cannot compare"));
            };
            (ask(&["tag", "--points-at", "HEAD"]).await?, Some(status))
        } else {
            (None, None)
        };
        let local_changes = if branch.is_some() && remote_commit.as_ref() != Some(&commit) {
            LocalChanges::Yes
        } else {
            match status.as_deref() {
                Some("") => LocalChanges::No,
                Some(_) => LocalChanges::Yes,
                None => LocalChanges::Unknown,
            }
        };
        let recorded_ref = settings
            .get(REQUESTED_REF)
            .filter(|_| settings.get(CLONED_COMMIT) == Some(&commit))
            .map(str::to_owned);
        Ok(Checkout {
            local_changes,
            recorded_ref,
            remote,
            commit,
            branch,
            tags: tags
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
            remote_commit,
            default_branch,
        })
    }

    /// Reads the configuration files in `git_directory` as files, not as Git's configuration.
    async fn settings(&self, git_directory: &Path) -> Result<Settings, GitError> {
        let mut settings = Settings::default();
        for name in ["config", "config.worktree"] {
            let file = git_directory.join(name);
            if name != "config" && !file.exists() {
                continue;
            }
            let list = ["config", "--file", path_text(&file)?, "--no-includes"];
            let list = [&list[..], &["--null", "--list"]].concat();
            let listed = self.try_run(&list).await?;
            settings.incomplete |= !listed.succeeded || listed.truncated;
            settings.add(&listed.stdout);
        }
        Ok(settings)
    }

    /// Makes SSH fail where it would ask for a password, a passphrase or about a host. It asks on
    /// the terminal itself, whatever Git was told.
    async fn keep_ssh_from_asking(&mut self, clone: &Path) -> Result<(), GitError> {
        const VARIABLE: &str = "GIT_SSH_COMMAND";
        let command = match std::env::var(VARIABLE) {
            Ok(command) => command,
            Err(_) if std::env::var_os("GIT_SSH").is_some() => return Ok(()),
            Err(_) => {
                // For the clone, not for a repository that Bcode happens to run in.
                let clone = format!("--git-dir={}", path_text(clone)?);
                let configured = self
                    .try_run(&[&clone, "config", "--get", "core.sshCommand"])
                    .await?;
                match configured.stdout.trim() {
                    "" => "ssh".to_owned(),
                    command => command.to_owned(),
                }
            }
        };
        // PuTTY's client has other options, and no terminal to ask on here.
        if !command.to_ascii_lowercase().contains("plink") {
            self.environment
                .insert(VARIABLE.to_owned(), format!("{command} -o BatchMode=yes"));
        }
        Ok(())
    }

    async fn run(&self, arguments: &[&str]) -> Result<Output, GitError> {
        let output = self.try_run(arguments).await?;
        if output.succeeded {
            Ok(output)
        } else {
            Err(output.failure(""))
        }
    }

    /// Runs Git to its end, whether it succeeds or not. Cancellation and the time limit end it
    /// with all that it started.
    async fn try_run(&self, arguments: &[&str]) -> Result<Output, GitError> {
        let runtime = ToolExecutionRuntime::new(1);
        let handle = runtime.cancellation_handle();
        let run = runtime.run_process_cancellable(
            ProcessExecutionRequest {
                program: "git".to_owned(),
                args: arguments.iter().map(ToString::to_string).collect(),
                cwd: None,
                // The deadline below spans several commands.
                timeout: None,
                max_output_bytes: OUTPUT_LIMIT,
                inherit_environment: true,
                environment: self.environment.clone(),
                remove_environment: REPOSITORY_VARIABLES.map(str::to_owned).to_vec(),
            },
            &handle,
        );
        let mut run = std::pin::pin!(run);
        let waiter = self.cancellation.link_shared().waiter();
        let stopped = tokio::select! {
            biased;
            () = std::future::poll_fn(|cx| waiter.poll_cancelled(cx)) => GitError::Cancelled,
            () = tokio::time::sleep_until(self.deadline) => GitError::TimedOut(self.limit),
            result = &mut run => {
                let result = result.map_err(|error| std::io::Error::other(error.to_string()))?;
                return Ok(Output {
                    truncated: result.stdout.truncated,
                    succeeded: result.termination == ProcessTermination::Exited { code: 0 },
                    termination: result.termination,
                    stdout: String::from_utf8_lossy(&result.stdout.bytes).into_owned(),
                    stderr: String::from_utf8_lossy(&result.stderr.bytes).into_owned(),
                });
            }
        };
        handle.cancel();
        let _ = tokio::time::timeout(STOP_GRACE, run).await;
        Err(stopped)
    }
}

/// How a Git command ended.
struct Output {
    succeeded: bool,
    /// Whether `stdout` is not all of it.
    truncated: bool,
    termination: ProcessTermination,
    stdout: String,
    stderr: String,
}

impl Output {
    /// The error for a command that was given `url`.
    fn failure(&self, url: &str) -> GitError {
        let stderr = self.stderr.trim();
        GitError::CloneFailed {
            status: match self.termination {
                ProcessTermination::Exited { code } => format!("exit code {code}"),
                ProcessTermination::Signaled { signal } => format!("signal {signal}"),
                ProcessTermination::Unknown => "unknown status".to_owned(),
            },
            stderr: if url.is_empty() {
                stderr.to_owned()
            } else {
                stderr.replace(url, &without_credentials(url))
            },
        }
    }
}

/// Whether there is something at `path` other than an empty directory.
fn is_occupied(path: &Path) -> Result<bool, std::io::Error> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(std::fs::read_dir(path)?.next().is_some()),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn path_text(path: &Path) -> Result<&str, GitError> {
    path.to_str().ok_or_else(|| {
        GitError::InvalidRequest(format!("path {} is not valid Unicode", path.display()))
    })
}

#[cfg(test)]
#[path = "clone_tests.rs"]
mod tests;
