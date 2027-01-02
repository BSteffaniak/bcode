//! Selecting the parts of a repository and spreading them over runners.
use crate::{
    finish::{ProgressLease, progress_ref},
    git::{git, output},
    job::{self, Job, Part},
    reply::github::{GitHub, text},
};
use serde::Deserialize;
use std::{collections::BTreeSet, path::Path};

/// Marks the commits of a job, so that the next run knows what happened since.
pub const JOB: &str = "Agent-Job:";
/// The commit whose content the agents of a run looked at.
pub const BASE: &str = "Agent-Base:";
/// A part that the next run has to take again: left, failed or not finished in time.
pub const LEFT: &str = "Agent-Left:";
/// A part that was attempted in a run and failed or did not finish, rotated behind untouched work.
pub const FAILED: &str = "Agent-Failed:";
/// Default package limit for a scheduled run when none is configured.
pub const DEFAULT_SCHEDULED_MAX_PARTS: usize = 8;

/// Pages of a hundred open pull requests checked at most.
const OPEN_PULL_PAGES: usize = 10;

/// An open pull request created by a previous run of the same job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenPull {
    /// Its number in the repository.
    pub number: u64,
    /// Its web address, when GitHub provides one.
    pub url: String,
    /// Its head branch name.
    pub branch: String,
}

/// Inputs for planning a workflow run.
pub struct PlanRequest<'request> {
    /// Repository checkout root.
    pub root: &'request Path,
    /// Job name.
    pub name: &'request str,
    /// Loaded job definition.
    pub job: &'request Job,
    /// Which parts to consider.
    pub selection: Selection,
    /// Runners to use at most.
    pub runners: usize,
    /// Target parts per runner.
    pub per_runner: usize,
    /// Maximum parts to work on in this run (`0` uses the default: 8 when scheduled, unlimited by hand).
    pub max_parts: usize,
    /// Whether the run was triggered by a schedule.
    pub scheduled: bool,
    /// Whether the repository is private.
    pub private: bool,
    /// Configured reader logins for confidential findings.
    pub readers: &'request [String],
    /// GitHub login of who started the run, if any.
    pub actor: Option<&'request str>,
    /// Repository as `OWNER/REPOSITORY`, required when `scheduled` is true.
    pub repository: Option<&'request str>,
    /// Error from fetching the shared progress checkpoint from `origin` (when the fetch failed
    /// for a reason other than a confirmed absent ref). Scheduled changed-only runs fail closed.
    pub checkpoint_error: Option<&'request str>,
}

/// The outcome of planning a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanOutcome {
    /// Start agents for these runner groups.
    Run {
        /// Groups of parts, one per runner.
        groups: Vec<Vec<Part>>,
        /// Names of selected parts left for the next run because of the package limit.
        deferred: Vec<String>,
        /// Validated GitHub logins whose SSH keys should encrypt unfixed confidential findings.
        readers: Vec<String>,
        /// Plan-time lease for the job's shared progress ref so `finish` cannot roll back newer
        /// or concurrent checkpoints.
        progress_lease: ProgressLease,
    },
    /// Stop early without starting any agents.
    Skip {
        /// Plain explanation for the run log and summary.
        reason: String,
    },
}

/// Which parts to work on.
pub enum Selection {
    /// Those named.
    Named(Vec<String>),
    /// Every one.
    All,
    /// Those that changed since the job's last commits, and those not done then. All, if there are
    /// no such commits. Commits of the job itself do not count, nor those of jobs that leave the
    /// code as it is. The repository as a whole never counts as changed.
    Changed,
}

/// Result of checking open pull requests for a job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenPullCheck {
    /// Found an open pull request from the same repository for this job.
    Found(OpenPull),
    /// Exhausted all open pull requests and found none for this job.
    None,
    /// Reached the page limit without exhausting open pull requests, so absence is unproven.
    Incomplete {
        /// Number of open pull requests inspected.
        checked: usize,
    },
}

/// Plans a run: checks confidential readers, skips scheduled runs when a pull request of the same
/// job is still open or nothing changed, applies any package limit, and spreads parts over runners.
pub fn plan(request: &PlanRequest<'_>, github: Option<&dyn GitHub>) -> Result<PlanOutcome, String> {
    if request.scheduled {
        job::ensure_scheduled_confidentiality(request.root, request.name, request.job)?;
    }
    let readers = resolve_readers(
        request.job,
        request.scheduled,
        request.private,
        request.readers,
        request.actor,
    )?;
    if request.scheduled {
        let Some(repository) = request
            .repository
            .map(str::trim)
            .filter(|repo| !repo.is_empty())
        else {
            return Err("a scheduled run needs `--repository` to check open pull requests".into());
        };
        let Some(github) = github else {
            return Err("a scheduled run needs `GH_TOKEN` to check open pull requests".into());
        };
        match open_pull_request(github, repository, request.name)? {
            OpenPullCheck::Found(pull) => {
                let reason = if pull.url.is_empty() {
                    format!(
                        "Skipped: pull request #{} is still open for `{}`.",
                        pull.number, request.name
                    )
                } else {
                    format!(
                        "Skipped: pull request #{} ({}) is still open for `{}`.",
                        pull.number, pull.url, request.name
                    )
                };
                return Ok(PlanOutcome::Skip { reason });
            }
            OpenPullCheck::Incomplete { checked } => {
                return Ok(PlanOutcome::Skip {
                    reason: format!(
                        "Skipped: checked {checked} open pull requests without reaching the end, \
                         so could not confirm whether a pull request for `{}` is already open.",
                        request.name
                    ),
                });
            }
            OpenPullCheck::None => {}
        }
    }
    let scheduled_changed = request.scheduled && matches!(request.selection, Selection::Changed);
    let progress_lease = if scheduled_changed {
        resolve_scheduled_checkpoint(request.root, request.name, request.checkpoint_error)?
    } else {
        progress_lease(request.root, request.name)?
    };
    let selected = select_with_state(request.root, request.name, request.job, &request.selection)?;
    if selected.parts.is_empty() {
        let reason = match request.selection {
            Selection::Changed => {
                format!(
                    "Nothing changed since the last completed run of `{}`.",
                    request.name
                )
            }
            Selection::All | Selection::Named(_) => {
                format!("No packages match `{}`.", request.name)
            }
        };
        return Ok(PlanOutcome::Skip { reason });
    }
    let limit = effective_limit(request.max_parts, request.scheduled);
    if matches!(request.selection, Selection::Named(_))
        && let Some(cap) = limit
        && selected.parts.len() > cap
    {
        return Err(format!(
            "Requested {} packages, which exceeds `max-packages` ({cap}). Split the package \
             list into batches of at most {cap}, or raise `max-packages` (0 for no limit on \
             manual runs).",
            selected.parts.len()
        ));
    }
    let (parts, deferred) = apply_limit(selected.parts, &selected.left, &selected.failed, limit);
    let groups = spread(request.root, parts, request.runners, request.per_runner);
    Ok(PlanOutcome::Run {
        groups,
        deferred,
        readers,
        progress_lease,
    })
}

fn resolve_scheduled_checkpoint(
    root: &Path,
    name: &str,
    checkpoint_error: Option<&str>,
) -> Result<ProgressLease, String> {
    let reference = progress_ref(name);
    if let Some(error) = checkpoint_error {
        return Err(format!(
            "Could not read shared progress checkpoint `{reference}` for scheduled `{name}` run: \
             {error}. Stopping without starting agents so unchanged packages are not re-run."
        ));
    }
    let status = inspect_checkpoint(root, name)?;
    match status {
        CheckpointStatus::Malformed { reason } => Err(format!(
            "Shared progress checkpoint `{reference}` for scheduled `{name}` run is malformed \
             ({reason}). Clear it with `git push origin :{reference}`."
        )),
        CheckpointStatus::Stale { base } => Err(format!(
            "Shared progress checkpoint `{reference}` for scheduled `{name}` run references \
             `{base}`, which is not an ancestor of `HEAD` and could not be verified against \
             `origin`'s default branch. Stopping without starting agents; if `{reference}` is \
             stuck after manual ref changes, clear it with `git push origin :{reference}`."
        )),
        CheckpointStatus::Absent
        | CheckpointStatus::Valid { .. }
        | CheckpointStatus::Recoverable { .. } => Ok(status.into_lease()),
    }
}

enum CheckpointStatus {
    Absent,
    Valid { oid: String },
    Recoverable { oid: String },
    Malformed { reason: String },
    Stale { base: String },
}

impl CheckpointStatus {
    fn into_lease(self) -> ProgressLease {
        match self {
            Self::Absent => ProgressLease::Absent,
            Self::Valid { oid } | Self::Recoverable { oid } => ProgressLease::Expected(oid),
            Self::Malformed { .. } | Self::Stale { .. } => ProgressLease::Stale,
        }
    }
}

/// Expected full commit OID hex length for this repository (`40` for SHA-1, `64` for SHA-256).
fn repo_oid_len(root: &Path) -> Option<usize> {
    let head = git(root, &["rev-parse", "HEAD"]).ok()?;
    let len = head.trim().len();
    matches!(len, 40 | 64).then_some(len)
}

/// Whether `value` is a non-null full commit OID matching the expected hash length.
fn is_valid_oid(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !value.bytes().all(|byte| byte == b'0')
}

/// Whether `value` is a non-null SHA-1 (40 hex) or SHA-256 (64 hex) Git object ID.
fn is_any_full_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && is_valid_oid(value, value.len())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjectLookup {
    Commit,
    Other,
    Missing,
    Error,
}

/// Inspects a validated OID in the local Git object database using `git cat-file --batch-check`,
/// distinguishing confirmed missing objects from lookup failures and non-commit objects.
fn lookup_object(root: &Path, oid: &str) -> ObjectLookup {
    let Ok(output) = crate::git::run(
        root,
        "git",
        &["cat-file", "--batch-check=%(objecttype)"],
        Some(&format!("{oid}\n")),
    ) else {
        return ObjectLookup::Error;
    };
    let line = output.trim();
    if line == "commit" {
        ObjectLookup::Commit
    } else if matches!(line, "tree" | "blob" | "tag") {
        ObjectLookup::Other
    } else if line == format!("{oid} missing") {
        ObjectLookup::Missing
    } else {
        ObjectLookup::Error
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ancestry {
    Ancestor,
    NotAncestor,
    Error,
}

/// Checks whether `ancestor` is an ancestor of `descendant`, strictly distinguishing exit code 1
/// (confirmed non-ancestor) from exit code 128 or spawn errors (lookup failure).
fn check_ancestry(root: &Path, ancestor: &str, descendant: &str) -> Ancestry {
    let Ok(output) = std::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return Ancestry::Error;
    };
    match output.status.code() {
        Some(0) => Ancestry::Ancestor,
        Some(1) => Ancestry::NotAncestor,
        _ => Ancestry::Error,
    }
}

fn inspect_checkpoint(root: &Path, name: &str) -> Result<CheckpointStatus, String> {
    let reference = progress_ref(name);
    let Ok(oid) = git(root, &["rev-parse", "--verify", "--quiet", &reference]) else {
        return Ok(CheckpointStatus::Absent);
    };
    let message = git(root, &["log", "-1", "--format=%B", &reference]).map_err(|error| {
        format!(
            "Shared progress checkpoint `{reference}` for `{name}` is unreadable: {error}. \
             Clear it with `git push origin :{reference}`."
        )
    })?;
    let expected_job = format!("{JOB} {name}");
    if !message.lines().any(|line| line.trim() == expected_job) {
        return Ok(CheckpointStatus::Malformed {
            reason: format!("missing `{expected_job}`"),
        });
    }
    let bases: Vec<&str> = message
        .lines()
        .filter_map(|line| line.trim().strip_prefix(BASE))
        .map(str::trim)
        .collect();
    let [raw_base] = bases.as_slice() else {
        return Ok(CheckpointStatus::Malformed {
            reason: if bases.is_empty() {
                format!("missing `{BASE}`")
            } else {
                format!("multiple `{BASE}` headers")
            },
        });
    };
    let Some(expected_len) = repo_oid_len(root) else {
        return Ok(CheckpointStatus::Stale {
            base: (*raw_base).to_owned(),
        });
    };
    if !is_valid_oid(raw_base, expected_len) {
        return Ok(CheckpointStatus::Malformed {
            reason: format!("invalid `{BASE}` OID `{raw_base}`"),
        });
    }
    let base = (*raw_base).to_owned();
    let oid = oid.trim().to_owned();
    match lookup_object(root, &base) {
        ObjectLookup::Other => {
            return Ok(CheckpointStatus::Malformed {
                reason: format!("`{BASE}` `{base}` is not a commit"),
            });
        }
        ObjectLookup::Error => return Ok(CheckpointStatus::Stale { base }),
        ObjectLookup::Commit => {
            if check_ancestry(root, &base, "HEAD") == Ancestry::Ancestor {
                return Ok(CheckpointStatus::Valid { oid });
            }
        }
        ObjectLookup::Missing => {}
    }
    // `base` is not an ancestor of `HEAD` (stale rerun, rewritten history, or rewound default
    // branch): allow CAS recovery only when `origin`'s fresh default tip includes `HEAD` and no
    // longer includes `base`.
    if can_recover_checkpoint_from_fresh_remote_tip(root, &base) {
        Ok(CheckpointStatus::Recoverable { oid })
    } else {
        Ok(CheckpointStatus::Stale { base })
    }
}

/// Computes the plan-time lease for `refs/notes/agents-<name>` against the full local history.
///
/// * If the progress ref does not exist locally, returns [`ProgressLease::Absent`].
/// * If it exists for `name` and its `Agent-Base` is an ancestor of `HEAD`, returns
///   [`ProgressLease::Expected`] with the ref's current OID.
/// * Otherwise (`Agent-Base` is not an ancestor of `HEAD`: stale rerun, rewritten default-branch
///   history, or default-branch rewind), allows CAS replacement via [`ProgressLease::Expected`]
///   only when `origin`'s freshly queried default-branch tip is verified to include `HEAD` while
///   no longer including `Agent-Base`; stale reruns, orphaned reruns, and unverifiable remotes
///   fail closed as [`ProgressLease::Stale`].
pub fn progress_lease(root: &Path, name: &str) -> Result<ProgressLease, String> {
    inspect_checkpoint(root, name).map(CheckpointStatus::into_lease)
}

fn remote_git(root: &Path, arguments: &[&str]) -> Result<String, String> {
    if let Ok(token) = std::env::var("GH_TOKEN")
        && !token.is_empty()
    {
        return crate::reply::remote_output(root, &token, arguments);
    }
    git(root, arguments)
}

fn parse_ls_remote_oid(output: &str, expected_ref: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (oid, reference) = line.split_once('\t')?;
        if reference.trim() != expected_ref {
            return None;
        }
        let oid = oid.trim();
        is_any_full_oid(oid).then(|| oid.to_owned())
    })
}

/// Queries `origin` freshly for the current default-branch ref and tip OID. Never trusts stale
/// local tracking refs and returns `None` if `origin` is missing or unreachable.
fn fresh_remote_default_tip(root: &Path) -> Option<(String, String)> {
    // 1. Primary path (all GitHub repos and bare repos with HEAD configured): `origin HEAD`.
    if let Ok(symref) = remote_git(root, &["ls-remote", "--symref", "origin", "HEAD"])
        && let Some(oid) = parse_ls_remote_oid(&symref, "HEAD")
    {
        let fetch_ref = symref
            .lines()
            .find_map(|line| {
                let rest = line.strip_prefix("ref: ")?;
                let (target, head) = rest.split_once('\t')?;
                (head.trim() == "HEAD" && target.trim().starts_with("refs/heads/"))
                    .then(|| target.trim().to_owned())
            })
            .unwrap_or_else(|| "HEAD".to_owned());
        return Some((fetch_ref, oid));
    }

    // 2. Fallback only when `origin HEAD` is unborn (e.g. a bare test repo initialized with an
    //    unborn default branch name): determine the branch name to query, then ask `origin`
    //    freshly via `ls-remote` (never reading the stale local tracking OID).
    let branch_ref = std::env::var("GITHUB_REF")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| value.starts_with("refs/heads/"))
        .or_else(|| {
            git(root, &["symbolic-ref", "--quiet", "HEAD"])
                .ok()
                .map(|out| out.trim().to_owned())
                .filter(|value| value.starts_with("refs/heads/"))
        })
        .or_else(|| {
            let refs = git(
                root,
                &["for-each-ref", "--format=%(refname)", "refs/remotes/origin"],
            )
            .ok()?;
            let branches: Vec<&str> = refs
                .lines()
                .map(str::trim)
                .filter_map(|line| line.strip_prefix("refs/remotes/origin/"))
                .filter(|name| !name.is_empty() && *name != "HEAD")
                .collect();
            match branches.as_slice() {
                [only] => Some(format!("refs/heads/{only}")),
                _ => None,
            }
        })?;
    let queried = remote_git(root, &["ls-remote", "origin", &branch_ref]).ok()?;
    let oid = parse_ls_remote_oid(&queried, &branch_ref)?;
    Some((branch_ref, oid))
}

/// Whether a checkpoint whose `base` is not an ancestor of `HEAD` may be CAS-replaced: true only
/// when `base` is a valid non-null full commit OID for this repository's hash format and
/// `origin`'s freshly observed default-branch tip `T` includes `HEAD` and no longer includes
/// `base` (covering both history rewrites and default-branch rewinds, while fencing stale reruns,
/// orphaned reruns, null/wrong-format/malformed bases, shallow checkouts, lookup errors, and
/// unreachable remotes).
fn can_recover_checkpoint_from_fresh_remote_tip(root: &Path, base: &str) -> bool {
    let Some(expected_len) = repo_oid_len(root) else {
        return false;
    };
    if !is_valid_oid(base, expected_len) {
        return false;
    }
    let Some((fetch_ref, remote_tip)) = fresh_remote_default_tip(root) else {
        return false;
    };
    if !is_valid_oid(&remote_tip, expected_len) {
        return false;
    }
    let Ok(head) = git(root, &["rev-parse", "HEAD"]) else {
        return false;
    };
    let tip_rev =
        if head.trim() == remote_tip || lookup_object(root, &remote_tip) == ObjectLookup::Commit {
            remote_tip
        } else {
            if remote_git(
                root,
                &["fetch", "--quiet", "--no-tags", "origin", &fetch_ref],
            )
            .is_err()
            {
                return false;
            }
            "FETCH_HEAD".to_owned()
        };
    let head_on_tip =
        head.trim() == tip_rev || check_ancestry(root, "HEAD", &tip_rev) == Ancestry::Ancestor;
    if !head_on_tip {
        return false;
    }
    match lookup_object(root, base) {
        ObjectLookup::Commit => check_ancestry(root, base, &tip_rev) == Ancestry::NotAncestor,
        // `base` is confirmed absent from a healthy object store: authorize orphan recovery only
        // when Git positively confirms this is a non-shallow checkout.
        ObjectLookup::Missing => git(root, &["rev-parse", "--is-shallow-repository"])
            .is_ok_and(|out| out.trim() == "false"),
        ObjectLookup::Other | ObjectLookup::Error => false,
    }
}

/// The effective package limit for a run.
#[must_use]
pub const fn effective_limit(max_parts: usize, scheduled: bool) -> Option<usize> {
    if max_parts > 0 {
        Some(max_parts)
    } else if scheduled {
        Some(DEFAULT_SCHEDULED_MAX_PARTS)
    } else {
        None
    }
}

/// Caps `parts` to `limit` in three priority tiers so untouched work is never starved by repeated
/// failures:
///
/// * Untouched parts left over from the previous run (in their recorded order).
/// * Newly changed parts (in repository path order).
/// * Parts that were attempted and failed in the previous run (still eligible for retry, rotated
///   behind untouched work).
///
/// Returns `(taken, deferred_names)` with `deferred_names` preserved in priority order.
#[must_use]
pub fn apply_limit(
    parts: Vec<Part>,
    left: &[String],
    failed: &BTreeSet<String>,
    limit: Option<usize>,
) -> (Vec<Part>, Vec<String>) {
    let Some(limit) = limit else {
        return (parts, Vec::new());
    };
    if parts.len() <= limit {
        return (parts, Vec::new());
    }
    let mut untouched_left = Vec::new();
    let mut newly_changed = Vec::new();
    let mut previously_failed = Vec::new();
    for part in parts {
        if failed.contains(&part.name) {
            previously_failed.push(part);
        } else if let Some(pos) = left.iter().position(|name| name == &part.name) {
            untouched_left.push((pos, part));
        } else {
            newly_changed.push(part);
        }
    }
    untouched_left.sort_by_key(|(pos, _)| *pos);
    let mut ordered: Vec<Part> = untouched_left.into_iter().map(|(_, part)| part).collect();
    ordered.extend(newly_changed);
    ordered.extend(previously_failed);
    let deferred = ordered
        .split_off(limit)
        .into_iter()
        .map(|part| part.name)
        .collect();
    (ordered, deferred)
}

/// Whether `login` is a syntactically valid GitHub username suitable for fetching
/// `https://github.com/<login>.keys`.
#[must_use]
pub fn is_github_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 39
        && !login.starts_with('-')
        && !login.ends_with('-')
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Parses and validates comma- or whitespace-separated GitHub reader logins, deduplicating them in
/// order.
pub fn parse_readers(raw: &[String]) -> Result<Vec<String>, String> {
    let mut seen = BTreeSet::new();
    let mut logins = Vec::new();
    for entry in raw {
        for token in entry.split(|ch: char| ch == ',' || ch.is_whitespace()) {
            let login = token.trim();
            if login.is_empty() {
                continue;
            }
            if login.starts_with('@') {
                return Err(format!(
                    "`{login}` is not a valid GitHub login; omit the leading `@`"
                ));
            }
            if !is_github_login(login) {
                return Err(format!("`{login}` is not a valid GitHub login"));
            }
            let lower = login.to_ascii_lowercase();
            if seen.insert(lower) {
                logins.push(login.to_owned());
            }
        }
    }
    Ok(logins)
}

/// Decides which GitHub logins' keys encrypt unfixed confidential findings.
///
/// * Non-confidential jobs need no readers.
/// * Named readers take precedence when provided, on both public and private repositories.
/// * Every scheduled run of a confidential job—public or private—fails when no readers are named.
/// * Manual runs on a private repository without named readers stay unencrypted.
/// * Manual runs on a public repository without named readers fall back to the triggering actor.
pub fn resolve_readers(
    job: &Job,
    scheduled: bool,
    private: bool,
    configured: &[String],
    actor: Option<&str>,
) -> Result<Vec<String>, String> {
    if !job.confidential {
        return Ok(Vec::new());
    }
    let readers = parse_readers(configured)?;
    if !readers.is_empty() {
        return Ok(readers);
    }
    if scheduled {
        return Err(
            "This job may find problems that not everyone should read. For a scheduled run, \
             set `readers` to the GitHub login(s) of who may read them."
                .to_owned(),
        );
    }
    if private {
        return Ok(Vec::new());
    }
    let actor = actor.map_or_default(str::trim);
    if !is_github_login(actor) {
        return Err(
            "This job may find problems that not everyone should read, and neither `readers` nor \
             a valid triggering GitHub login was provided."
                .to_owned(),
        );
    }
    Ok(vec![actor.to_owned()])
}

/// Whether `branch` is a branch pushed by `finish` for `job`: `agents/<job>-<run_id>-<attempt>`.
#[must_use]
pub fn is_job_branch(branch: &str, job: &str) -> bool {
    let Some(rest) = branch
        .strip_prefix("agents/")
        .and_then(|rest| rest.strip_prefix(job))
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return false;
    };
    let Some((run_id, attempt)) = rest.split_once('-') else {
        return false;
    };
    !run_id.is_empty()
        && !attempt.is_empty()
        && run_id.bytes().all(|byte| byte.is_ascii_digit())
        && attempt.bytes().all(|byte| byte.is_ascii_digit())
}

/// Checks open pull requests from the same repository for `job`, up to [`OPEN_PULL_PAGES`] pages.
pub fn open_pull_request(
    github: &dyn GitHub,
    repository: &str,
    job: &str,
) -> Result<OpenPullCheck, String> {
    open_pull_request_within(github, repository, job, OPEN_PULL_PAGES)
}

fn open_pull_request_within(
    github: &dyn GitHub,
    repository: &str,
    job: &str,
    max_pages: usize,
) -> Result<OpenPullCheck, String> {
    const PER_PAGE: usize = 100;
    let mut checked = 0;
    for page in 1..=max_pages {
        let path = format!("repos/{repository}/pulls?state=open&per_page={PER_PAGE}&page={page}");
        let answer = github.get(&path).map_err(|refusal| {
            format!("could not check open pull requests: {}", refusal.message)
        })?;
        let serde_json::Value::Array(pulls) = answer else {
            return Err(format!("GitHub's answer to {path} is no list"));
        };
        let count = pulls.len();
        checked += count;
        for pull in pulls {
            let head_repo = text(&pull["head"]["repo"], "full_name");
            if !head_repo.eq_ignore_ascii_case(repository) {
                continue;
            }
            let branch = text(&pull["head"], "ref");
            if is_job_branch(branch, job) {
                return Ok(OpenPullCheck::Found(OpenPull {
                    number: pull["number"].as_u64().unwrap_or_default(),
                    url: text(&pull, "html_url").to_owned(),
                    branch: branch.to_owned(),
                }));
            }
        }
        if count < PER_PAGE {
            return Ok(OpenPullCheck::None);
        }
    }
    Ok(OpenPullCheck::Incomplete { checked })
}

struct SelectedParts {
    parts: Vec<Part>,
    left: Vec<String>,
    failed: BTreeSet<String>,
}

/// The parts for this job.
#[cfg(test)]
pub fn select(
    root: &Path,
    name: &str,
    job: &Job,
    selection: &Selection,
) -> Result<Vec<Part>, String> {
    select_with_state(root, name, job, selection).map(|selected| selected.parts)
}

/// The parts for this job, together with those left over and those that failed in the previous run.
fn select_with_state(
    root: &Path,
    name: &str,
    job: &Job,
    selection: &Selection,
) -> Result<SelectedParts, String> {
    let all = parts(root, job)?;
    match selection {
        Selection::All => Ok(SelectedParts {
            parts: all,
            left: Vec::new(),
            failed: BTreeSet::new(),
        }),
        Selection::Named(names) => {
            if let Some(unknown) = names
                .iter()
                .find(|name| !all.iter().any(|part| part.name == **name))
            {
                return Err(format!("the job has no part `{unknown}`"));
            }
            Ok(SelectedParts {
                parts: all
                    .into_iter()
                    .filter(|part| names.contains(&part.name))
                    .collect(),
                left: Vec::new(),
                failed: BTreeSet::new(),
            })
        }
        Selection::Changed => {
            let Some(last) = last_run(root, name)? else {
                return Ok(SelectedParts {
                    parts: all,
                    left: Vec::new(),
                    failed: BTreeSet::new(),
                });
            };
            let since = format!("{}..HEAD", last.base);
            let mut arguments = vec![
                "log".to_owned(),
                "--name-only".to_owned(),
                "--format=".to_owned(),
                "--invert-grep".to_owned(),
                format!("--grep=^{JOB} {name}$"),
            ];
            let messages = git(root, &["log", "--format=%B", &since])?;
            let others: BTreeSet<_> = messages
                .lines()
                .filter_map(|line| line.strip_prefix(JOB))
                .map(str::trim)
                .filter(|other| job::is_name(other))
                .filter(|other| !Job::load(root, other).is_ok_and(|job| job.changes_code()))
                .collect();
            arguments.extend(others.iter().map(|other| format!("--grep=^{JOB} {other}$")));
            arguments.push(since);
            let arguments: Vec<_> = arguments.iter().map(String::as_str).collect();
            let files = git(root, &arguments)?;
            let changed: BTreeSet<&str> = files
                .lines()
                .filter_map(|file| owner(&all, file))
                .map(|part| part.name.as_str())
                .collect();
            let pending: BTreeSet<&str> = last
                .left
                .iter()
                .map(String::as_str)
                .chain(last.failed.iter().map(String::as_str))
                .collect();
            let selected = all
                .iter()
                .filter(|part| {
                    changed.contains(part.name.as_str()) || pending.contains(part.name.as_str())
                })
                .cloned()
                .collect();
            Ok(SelectedParts {
                parts: selected,
                left: last.left,
                failed: last.failed,
            })
        }
    }
}

struct LastRun {
    base: String,
    left: Vec<String>,
    failed: BTreeSet<String>,
}

/// What the job's newest commits in this history—or its saved no-edit progress ref—say about their
/// run.
fn last_run(root: &Path, name: &str) -> Result<Option<LastRun>, String> {
    let message = git(
        root,
        &[
            "log",
            "-1",
            "--format=%B",
            "--all-match",
            &format!("--grep=^{JOB} {name}$"),
            // Runs on parts that a user picked say nothing about the others.
            &format!("--grep=^{BASE} "),
        ],
    )?;
    let merged = parse_run_record(root, &message, true);
    let checkpoint = progress_checkpoint(root, name)?;
    Ok(match (merged, checkpoint) {
        (None, None) => None,
        (Some(run), None) | (None, Some(run)) => Some(run),
        (Some(merged), Some(checkpoint)) => {
            if merged.base == checkpoint.base {
                let merged_pending: BTreeSet<&str> = merged
                    .left
                    .iter()
                    .map(String::as_str)
                    .chain(merged.failed.iter().map(String::as_str))
                    .collect();
                let checkpoint_pending: BTreeSet<&str> = checkpoint
                    .left
                    .iter()
                    .map(String::as_str)
                    .chain(checkpoint.failed.iter().map(String::as_str))
                    .collect();
                let still_pending: BTreeSet<String> = merged_pending
                    .intersection(&checkpoint_pending)
                    .map(|name| (*name).to_owned())
                    .collect();
                let mut seen = BTreeSet::new();
                let mut left = Vec::new();
                for name in checkpoint.left.into_iter().chain(merged.left) {
                    if still_pending.contains(&name) && seen.insert(name.clone()) {
                        left.push(name);
                    }
                }
                let failed = still_pending
                    .iter()
                    .filter(|name| {
                        merged.failed.contains(*name) || checkpoint.failed.contains(*name)
                    })
                    .cloned()
                    .collect();
                Some(LastRun {
                    base: merged.base,
                    left,
                    failed,
                })
            } else if git(
                root,
                &[
                    "merge-base",
                    "--is-ancestor",
                    &merged.base,
                    &checkpoint.base,
                ],
            )
            .is_ok()
            {
                Some(checkpoint)
            } else {
                Some(merged)
            }
        }
    })
}

fn progress_checkpoint(root: &Path, name: &str) -> Result<Option<LastRun>, String> {
    let reference = progress_ref(name);
    if git(root, &["rev-parse", "--verify", "--quiet", &reference]).is_err() {
        return Ok(None);
    }
    let message = git(root, &["log", "-1", "--format=%B", &reference])?;
    let expected_job = format!("{JOB} {name}");
    if !message.lines().any(|line| line.trim() == expected_job) {
        return Ok(None);
    }
    Ok(parse_run_record(root, &message, false))
}

fn parse_run_record(
    root: &Path,
    message: &str,
    allow_repeated_identical_base: bool,
) -> Option<LastRun> {
    let values = |key: &str| {
        message
            .lines()
            .filter_map(|line| line.trim().strip_prefix(key))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
    };
    let raw_bases: Vec<&str> = message
        .lines()
        .filter_map(|line| line.trim().strip_prefix(BASE))
        .map(str::trim)
        .collect();
    let base = if allow_repeated_identical_base {
        let first = *raw_bases.first()?;
        if !raw_bases.iter().all(|value| *value == first) {
            return None;
        }
        first
    } else {
        let [only] = raw_bases.as_slice() else {
            return None;
        };
        *only
    };
    let expected_len = repo_oid_len(root)?;
    // A history that was rewritten since does not have it, and invalid/null/wrong-format bases
    // are ignored.
    if !is_valid_oid(base, expected_len) || check_ancestry(root, base, "HEAD") != Ancestry::Ancestor
    {
        return None;
    }
    let base = base.to_owned();
    let failed: BTreeSet<String> = values(FAILED).into_iter().collect();
    let mut seen = BTreeSet::new();
    let mut left = Vec::new();
    for name in values(LEFT) {
        if seen.insert(name.clone()) {
            left.push(name);
        }
    }
    Some(LastRun { base, left, failed })
}

/// The part with the innermost directory around this file.
fn owner<'parts>(parts: &'parts [Part], file: &str) -> Option<&'parts Part> {
    parts
        .iter()
        .filter(|part| {
            part.path != "."
                && file
                    .strip_prefix(&part.path)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|part| part.path.len())
}

fn parts(root: &Path, job: &Job) -> Result<Vec<Part>, String> {
    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
        manifest_path: std::path::PathBuf,
    }
    let root = root.canonicalize().map_err(|error| error.to_string())?;
    let metadata = output(
        &root,
        "cargo",
        &["metadata", "--no-deps", "--format-version", "1"],
    )?;
    let metadata: Metadata = serde_json::from_str(&metadata).map_err(|error| error.to_string())?;
    let mut parts: Vec<_> = metadata
        .packages
        .into_iter()
        .filter_map(|package| {
            let path = package.manifest_path.parent()?.strip_prefix(&root).ok()?;
            let path = path.to_str()?.replace('\\', "/");
            (!path.is_empty()).then_some(Part {
                name: package.name,
                path,
            })
        })
        .collect();
    if job.root {
        parts.push(Part {
            name: "repository".to_owned(),
            path: ".".to_owned(),
        });
    }
    if let Some(needs) = &job.needs {
        parts.retain(|part| root.join(part.file(needs)).exists());
    }
    parts.sort_by(|one, other| one.path.cmp(&other.path));
    Ok(parts)
}

/// Spreads the parts over at most this many runners, with about as much to read on each.
pub fn spread(root: &Path, parts: Vec<Part>, runners: usize, per_runner: usize) -> Vec<Vec<Part>> {
    let count = parts.len().div_ceil(per_runner.max(1)).min(runners.max(1));
    let mut sized: Vec<_> = parts
        .into_iter()
        .map(|part| (size(&root.join(&part.path).join("src")), part))
        .collect();
    sized.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    let mut groups: Vec<(u64, Vec<Part>)> = (0..count).map(|_| (0, Vec::new())).collect();
    for (size, part) in sized {
        // Also a part without code takes an agent some time.
        if let Some(group) = groups.iter_mut().min_by_key(|(sum, _)| *sum) {
            group.0 += size + 20_000;
            group.1.push(part);
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

fn size(directory: &Path) -> u64 {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |data| data.len()),
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("root");
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            std::fs::write(path, text).expect("file");
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = ['one', 'one/models', 'two']\nresolver = '2'\n",
        );
        for (path, name) in [("one", "one"), ("one/models", "one_models"), ("two", "two")] {
            write(
                &format!("{path}/Cargo.toml"),
                &format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2021'\n"),
            );
            write(&format!("{path}/src/lib.rs"), "pub fn a() {}\n");
        }
        git(root.path(), &["init", "-q"]).expect("init");
        commit(root.path(), "begin");
        root
    }

    fn commit(root: &Path, message: &str) {
        git(root, &["add", "-A"]).expect("add");
        git(
            root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                message,
            ],
        )
        .expect("commit");
    }

    fn names(root: &Path, selection: &Selection) -> Vec<String> {
        let job = Job::load(root, "rustdoc").expect("job");
        select(root, "rustdoc", &job, selection)
            .expect("parts")
            .into_iter()
            .map(|part| part.name)
            .collect()
    }

    #[test]
    fn a_later_run_takes_what_changed_and_what_was_left() {
        let root = repository();
        let root = root.path();
        assert_eq!(
            names(root, &Selection::Changed),
            ["one", "one_models", "two"]
        );
        let base = git(root, &["rev-parse", "HEAD"]).expect("commit");
        std::fs::write(root.join("one/src/lib.rs"), "/// A.\npub fn a() {}\n").expect("file");
        commit(
            root,
            &format!("docs\n\n{JOB} rustdoc\n{BASE} {base}{LEFT} two"),
        );
        assert_eq!(
            names(root, &Selection::Changed),
            ["two"],
            "its own changes do not count"
        );
        std::fs::write(root.join("one/README.md"), "One.\n").expect("file");
        commit(root, &format!("docs of another job\n\n{JOB} readme"));
        assert_eq!(names(root, &Selection::Changed), ["two"]);
        std::fs::write(root.join("one/models/src/lib.rs"), "pub fn b() {}\n").expect("file");
        commit(root, "code");
        std::fs::write(root.join("one/src/lib.rs"), "/// B.\npub fn a() {}\n").expect("file");
        commit(root, &format!("docs of a picked part\n\n{JOB} rustdoc"));
        assert_eq!(names(root, &Selection::Changed), ["one_models", "two"]);
        std::fs::write(root.join("one/src/lib.rs"), "pub fn c() {}\n").expect("file");
        commit(root, &format!("a fix\n\n{JOB} security"));
        assert_eq!(
            names(root, &Selection::Changed),
            ["one", "one_models", "two"],
            "another job changed the code"
        );
        assert_eq!(names(root, &Selection::Named(vec!["one".into()])), ["one"]);
        let job = Job::load(root, "rustdoc").expect("job");
        assert!(
            select(
                root,
                "rustdoc",
                &job,
                &Selection::Named(vec!["three".into()])
            )
            .is_err()
        );
    }

    #[test]
    fn every_part_gets_a_runner() {
        let root = repository();
        let job = Job::load(root.path(), "rustdoc").expect("job");
        let parts = select(root.path(), "rustdoc", &job, &Selection::All).expect("parts");
        assert_eq!(
            spread(root.path(), parts.clone(), 2, 1).len(),
            2,
            "as many as allowed"
        );
        let groups = spread(root.path(), parts, 9, 2);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups.iter().map(Vec::len).sum::<usize>(), 3);
        assert_eq!(
            spread(root.path(), Vec::new(), 9, 2),
            Vec::<Vec<Part>>::new()
        );
    }

    fn scheduled_request<'a>(
        root: &'a Path,
        name: &'a str,
        job: &'a Job,
        readers: &'a [String],
    ) -> PlanRequest<'a> {
        PlanRequest {
            root,
            name,
            job,
            selection: Selection::Changed,
            runners: 10,
            per_runner: 8,
            max_parts: 0,
            scheduled: true,
            private: false,
            readers,
            actor: Some("someone"),
            repository: Some(crate::reply::fake::REPOSITORY),
            checkpoint_error: None,
        }
    }

    #[test]
    fn scheduled_run_skips_when_nothing_changed() {
        let root = repository();
        let root = root.path();
        let base = git(root, &["rev-parse", "HEAD"]).expect("commit");
        std::fs::write(root.join("one/src/lib.rs"), "/// A.\npub fn a() {}\n").expect("file");
        commit(root, &format!("docs\n\n{JOB} rustdoc\n{BASE} {base}"));
        let job = Job::load(root, "rustdoc").expect("job");
        let github = crate::reply::fake::Fake::default();
        let request = scheduled_request(root, "rustdoc", &job, &[]);
        let outcome = plan(&request, Some(&github)).expect("plan");
        match outcome {
            PlanOutcome::Skip { reason } => {
                assert!(reason.contains("Nothing changed"), "{reason}");
            }
            PlanOutcome::Run { .. } => panic!("expected skip when nothing changed"),
        }
    }

    #[test]
    fn scheduled_run_skips_when_a_pull_request_of_the_same_job_is_open() {
        let root = repository();
        let job = Job::load(root.path(), "rustdoc").expect("job");
        let world = crate::reply::fake::world();

        // An open PR of another job, a closed PR of this job, a prefix-colliding job, and a fork
        // PR with the same branch name must NOT block the scheduled run.
        world.commit("agents/readme-100-1", &[("a.rs", "fn readme() {}\n")]);
        world.pull(
            10,
            "bot",
            crate::reply::fake::REPOSITORY,
            "agents/readme-100-1",
        );

        world.commit("agents/rustdoc-extra-101-1", &[("a.rs", "fn extra() {}\n")]);
        world.pull(
            11,
            "bot",
            crate::reply::fake::REPOSITORY,
            "agents/rustdoc-extra-101-1",
        );

        world.commit("agents/rustdoc-102-1", &[("a.rs", "fn fork() {}\n")]);
        world.pull(12, "eve", "eve/r", "agents/rustdoc-102-1");

        world.commit("agents/rustdoc-103-1", &[("a.rs", "fn closed() {}\n")]);
        world.pull(
            13,
            "bot",
            crate::reply::fake::REPOSITORY,
            "agents/rustdoc-103-1",
        );
        world.github.pulls.borrow_mut().get_mut(&13).expect("pr")["state"] =
            serde_json::json!("closed");

        let request = scheduled_request(root.path(), "rustdoc", &job, &[]);
        let outcome = plan(&request, Some(&world.github)).expect("plan");
        assert!(
            matches!(outcome, PlanOutcome::Run { .. }),
            "unrelated PRs must not block: {outcome:?}"
        );

        // Now open a real PR from the same repository for `rustdoc`.
        world.commit("agents/rustdoc-200-1", &[("a.rs", "fn open_pr() {}\n")]);
        world.pull(
            42,
            "bot",
            crate::reply::fake::REPOSITORY,
            "agents/rustdoc-200-1",
        );

        let outcome = plan(&request, Some(&world.github)).expect("plan");
        match outcome {
            PlanOutcome::Skip { reason } => {
                assert!(reason.contains("#42"), "{reason}");
                assert!(reason.contains("rustdoc"), "{reason}");
                assert!(reason.contains("still open"), "{reason}");
            }
            PlanOutcome::Run { .. } => panic!("expected skip when job PR is open"),
        }
    }

    #[test]
    fn package_limit_caps_run_and_prioritizes_previously_left_parts() {
        let root = repository();
        let root = root.path();
        let job = Job::load(root, "rustdoc").expect("job");
        let github = crate::reply::fake::Fake::default();

        // First scheduled run with limit of 2 out of 3 packages.
        let mut request = scheduled_request(root, "rustdoc", &job, &[]);
        request.max_parts = 2;
        let outcome = plan(&request, Some(&github)).expect("plan");
        let PlanOutcome::Run {
            groups, deferred, ..
        } = outcome
        else {
            panic!("expected run");
        };
        let planned: Vec<_> = groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        assert_eq!(planned, ["one", "one_models"]);
        assert_eq!(deferred, ["two"]);

        // Simulate merging that run (recording `Agent-Left: two`), then editing `one` and
        // `one_models` again. The next run with limit 2 must pick `two` first so it never starves.
        let base = git(root, &["rev-parse", "HEAD"]).expect("commit");
        std::fs::write(root.join("one/src/lib.rs"), "/// A.\npub fn a() {}\n").expect("file");
        commit(
            root,
            &format!("docs\n\n{JOB} rustdoc\n{BASE} {base}\n{LEFT} two"),
        );
        std::fs::write(root.join("one/src/lib.rs"), "pub fn a2() {}\n").expect("file");
        std::fs::write(root.join("one/models/src/lib.rs"), "pub fn b2() {}\n").expect("file");
        commit(root, "edit one and one_models");

        let outcome = plan(&request, Some(&github)).expect("plan");
        let PlanOutcome::Run {
            groups, deferred, ..
        } = outcome
        else {
            panic!("expected run");
        };
        let planned: Vec<_> = groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        assert!(
            planned.contains(&"two"),
            "left part runs first: {planned:?}"
        );
        assert_eq!(planned.len(), 2);
        assert_eq!(deferred.len(), 1);
        assert!(!deferred.contains(&"two".to_owned()));

        // Default limit: 8 when scheduled, unlimited when manual.
        assert_eq!(effective_limit(0, true), Some(DEFAULT_SCHEDULED_MAX_PARTS));
        assert_eq!(effective_limit(0, false), None);
        assert_eq!(effective_limit(3, true), Some(3));
        assert_eq!(effective_limit(3, false), Some(3));
    }

    #[test]
    fn security_job_requires_named_reader_on_every_schedule() {
        let root = repository();
        let job = Job::load(root.path(), "security").expect("job");
        assert!(job.confidential);
        let github = crate::reply::fake::Fake::default();

        // Scheduled on a public repository without a named reader must fail before agents start.
        let no_readers = scheduled_request(root.path(), "security", &job, &[]);
        let error = plan(&no_readers, Some(&github)).expect_err("must require readers");
        assert!(error.contains("readers"), "{error}");

        // Scheduled on a private repository without a named reader must ALSO fail.
        let mut private_no_readers = scheduled_request(root.path(), "security", &job, &[]);
        private_no_readers.private = true;
        let error =
            plan(&private_no_readers, Some(&github)).expect_err("private schedule needs readers");
        assert!(error.contains("readers"), "{error}");

        // Invalid reader logins are rejected (no path traversal or `@` prefix).
        for bad in ["@alice", "../etc", "a/b", "-alice", "alice-"] {
            let list = vec![bad.to_owned()];
            let req = scheduled_request(root.path(), "security", &job, &list);
            assert!(plan(&req, Some(&github)).is_err(), "{bad}");
        }

        // Scheduled on a public repository WITH named readers succeeds and deduplicates them.
        let named = vec!["alice, bob".to_owned(), "Alice".to_owned()];
        let with_readers = scheduled_request(root.path(), "security", &job, &named);
        match plan(&with_readers, Some(&github)).expect("plan") {
            PlanOutcome::Run { readers, .. } => assert_eq!(readers, ["alice", "bob"]),
            PlanOutcome::Skip { reason } => panic!("unexpected skip: {reason}"),
        }

        // Scheduled on a private repository WITH named readers preserves them for encryption.
        let mut private_with_readers = scheduled_request(root.path(), "security", &job, &named);
        private_with_readers.private = true;
        match plan(&private_with_readers, Some(&github)).expect("plan") {
            PlanOutcome::Run { readers, .. } => assert_eq!(readers, ["alice", "bob"]),
            PlanOutcome::Skip { reason } => panic!("unexpected skip: {reason}"),
        }

        // Manual run on a private repository without named readers preserves unencrypted behavior.
        let mut manual_private = scheduled_request(root.path(), "security", &job, &[]);
        manual_private.scheduled = false;
        manual_private.private = true;
        match plan(&manual_private, None).expect("plan") {
            PlanOutcome::Run { readers, .. } => assert_eq!(readers, Vec::<String>::new()),
            PlanOutcome::Skip { reason } => panic!("unexpected skip: {reason}"),
        }

        // Manual run on a private repository WITH explicit named readers keeps them.
        let mut manual_private_named = scheduled_request(root.path(), "security", &job, &named);
        manual_private_named.scheduled = false;
        manual_private_named.private = true;
        match plan(&manual_private_named, None).expect("plan") {
            PlanOutcome::Run { readers, .. } => assert_eq!(readers, ["alice", "bob"]),
            PlanOutcome::Skip { reason } => panic!("unexpected skip: {reason}"),
        }

        // Manual run on a public repository without named readers falls back to the actor.
        let mut manual_public = scheduled_request(root.path(), "security", &job, &[]);
        manual_public.scheduled = false;
        manual_public.actor = Some("starter");
        match plan(&manual_public, None).expect("plan") {
            PlanOutcome::Run { readers, .. } => assert_eq!(readers, ["starter"]),
            PlanOutcome::Skip { reason } => panic!("unexpected skip: {reason}"),
        }
    }

    #[test]
    fn scheduled_security_override_disabling_confidentiality_fails_closed() {
        use crate::{agent::Agents, seal::Readers, work::Work};
        use std::time::Duration;

        let full_replacement = "\
title = \"Custom security\"
prompt = \"Find security bugs in {package}.\"
edits = [\"src/**\"]
commit = \"fix: security\"
";
        let cases = [
            ("security", "extends = \"security\"\nconfidential = false\n"),
            ("security", full_replacement),
            ("audit", "extends = \"security\"\nconfidential = false\n"),
        ];
        let github = crate::reply::fake::Fake::default();
        let named = vec!["alice".to_owned()];

        for (job_name, toml) in cases {
            let root = repository();
            let agents_dir = root.path().join(".github/agents");
            std::fs::create_dir_all(&agents_dir).expect("agents dir");
            std::fs::write(agents_dir.join(format!("{job_name}.toml")), toml).expect("write toml");
            let job = Job::load(root.path(), job_name).expect("load override");
            assert!(
                !job.confidential,
                "{job_name} override should be non-confidential"
            );

            // Every scheduled combination (public/private, with/without readers) must fail closed
            // in `plan` so no agent work can start and no `confidential=false` output is emitted.
            for private in [false, true] {
                for readers in [&[][..], named.as_slice()] {
                    let mut req = scheduled_request(root.path(), job_name, &job, readers);
                    req.private = private;
                    let err = plan(&req, Some(&github)).expect_err("must fail closed");
                    assert!(
                        err.contains("confidential = true") && err.contains(job_name),
                        "case=({job_name}, private={private}, readers={readers:?}): {err}"
                    );
                }
            }

            // Direct `Work::run` with `--readers` must also fail before starting agents or writing
            // any plaintext report files.
            let reports_dir = root.path().join("reports");
            let keys = root.path().join("readers.keys");
            std::fs::write(&keys, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAItest\n").expect("keys");
            let work = Work {
                root: root.path(),
                job: &job,
                agents: &Agents {
                    program: "false".into(),
                    model: None,
                    time: Duration::from_secs(60),
                    writes: true,
                },
                guidance: "",
                readers: Some(Readers {
                    program: "age".into(),
                    keys,
                }),
            };
            let err = work
                .run(
                    vec![Part {
                        name: "a".to_owned(),
                        path: "a".to_owned(),
                    }],
                    1,
                    &reports_dir,
                )
                .expect_err("work with readers on non-confidential job must fail closed");
            assert!(err.contains("confidential = true"), "{err}");
            assert!(
                !reports_dir.exists(),
                "failed work must not create plaintext report directory"
            );
        }

        // Extending `security` while keeping `confidential = true` still schedules normally with
        // named readers.
        let root = repository();
        let agents_dir = root.path().join(".github/agents");
        std::fs::create_dir_all(&agents_dir).expect("agents dir");
        std::fs::write(
            agents_dir.join("security.toml"),
            "extends = \"security\"\ntitle = \"Repo security\"\n",
        )
        .expect("write safe override");
        let safe_job = Job::load(root.path(), "security").expect("load safe override");
        assert!(safe_job.confidential);
        let req = scheduled_request(root.path(), "security", &safe_job, &named);
        match plan(&req, Some(&github)).expect("safe override should plan") {
            PlanOutcome::Run { readers, .. } => assert_eq!(readers, ["alice"]),
            PlanOutcome::Skip { reason } => panic!("unexpected skip: {reason}"),
        }
    }

    #[test]
    fn open_pull_request_stops_when_bounded_search_is_incomplete() {
        let github = crate::reply::fake::Fake::default();
        let insert_pr = |number: u64, branch: &str| {
            github.pulls.borrow_mut().insert(
                number,
                serde_json::json!({
                    "number": number,
                    "state": "open",
                    "html_url": format!("https://github.com/o/r/pull/{number}"),
                    "head": {
                        "ref": branch,
                        "repo": { "full_name": crate::reply::fake::REPOSITORY },
                    },
                }),
            );
        };
        for number in 1..=99 {
            insert_pr(number, &format!("feat/{number}"));
        }
        assert_eq!(
            open_pull_request_within(&github, crate::reply::fake::REPOSITORY, "rustdoc", 1)
                .expect("99 prs"),
            OpenPullCheck::None
        );

        // Full final page (100 items on page 1 with limit 1): cannot establish absence.
        insert_pr(100, "feat/100");
        assert_eq!(
            open_pull_request_within(&github, crate::reply::fake::REPOSITORY, "rustdoc", 1)
                .expect("full page"),
            OpenPullCheck::Incomplete { checked: 100 }
        );

        // Adding a match on page 2 is found when max_pages covers it.
        insert_pr(101, "agents/rustdoc-999-1");
        let found = open_pull_request_within(&github, crate::reply::fake::REPOSITORY, "rustdoc", 2)
            .expect("page 2 match");
        assert!(matches!(found, OpenPullCheck::Found(pr) if pr.number == 101));

        // Full 10 pages (1,000 non-matching PRs) causes `plan` to skip with explanation.
        github.pulls.borrow_mut().remove(&101);
        for number in 101..=1000 {
            insert_pr(number, &format!("feat/{number}"));
        }
        let root = repository();
        let job = Job::load(root.path(), "rustdoc").expect("job");
        let request = scheduled_request(root.path(), "rustdoc", &job, &[]);
        match plan(&request, Some(&github)).expect("plan") {
            PlanOutcome::Skip { reason } => {
                assert!(reason.contains("1000"), "{reason}");
                assert!(reason.contains("could not confirm"), "{reason}");
            }
            PlanOutcome::Run { .. } => panic!("must not start run when PR search is incomplete"),
        }
    }

    fn nine_package_repository() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("root");
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            std::fs::write(path, text).expect("file");
        };
        let names: Vec<String> = (1..=9).map(|n| format!("pkg{n}")).collect();
        let members: Vec<String> = names.iter().map(|n| format!("'{n}'")).collect();
        write(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [{}]\nresolver = '2'\n",
                members.join(", ")
            ),
        );
        for name in &names {
            write(
                &format!("{name}/Cargo.toml"),
                &format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2021'\n"),
            );
            write(&format!("{name}/src/lib.rs"), "pub fn a() {}\n");
        }
        git(root.path(), &["init", "-q"]).expect("init");
        commit(root.path(), "begin");
        root
    }

    fn save_no_edit_batch(root: &Path, job: &Job, groups: &[Vec<Part>], deferred: &[String]) {
        use crate::work::{Report, State};
        let mut reports: Vec<Report> = groups
            .iter()
            .flatten()
            .cloned()
            .map(|part| Report {
                part,
                state: State::Unchanged,
                note: "No changes needed.".to_owned(),
                elsewhere: Vec::new(),
                unchecked: Vec::new(),
                withheld: false,
                cost: 0.0,
                patch: String::new(),
                unfinished: false,
            })
            .collect();
        let (commits, record) =
            crate::finish::commit(root, "rustdoc", job, &mut reports, false, deferred)
                .expect("commit");
        assert_eq!(commits, 0);
        crate::finish::save_progress_local(root, "rustdoc", &record).expect("save progress");
    }

    #[test]
    fn capped_no_edit_runs_advance_through_exhaustion_and_pick_up_newer_changes() {
        let temp = nine_package_repository();
        let root = temp.path();
        let job = Job::load(root, "rustdoc").expect("job");
        let github = crate::reply::fake::Fake::default();
        let request = scheduled_request(root, "rustdoc", &job, &[]);

        // Run 1 (default cap 8 on 9 packages): examines pkg1..=pkg8, defers pkg9, 0 commits.
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&request, Some(&github)).expect("run 1")
        else {
            panic!("expected run 1");
        };
        assert_eq!(groups.iter().map(Vec::len).sum::<usize>(), 8);
        assert_eq!(deferred, ["pkg9"]);
        save_no_edit_batch(root, &job, &groups, &deferred);

        // Run 2: examines ONLY pkg9 (no starvation!), 0 commits.
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&request, Some(&github)).expect("run 2")
        else {
            panic!("expected run 2");
        };
        let names: Vec<_> = groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        assert_eq!(names, ["pkg9"]);
        assert_eq!(deferred, Vec::<String>::new());
        save_no_edit_batch(root, &job, &groups, &deferred);

        // Run 3: all 9 examined with 0 commits; next run skips cheaply.
        match plan(&request, Some(&github)).expect("run 3") {
            PlanOutcome::Skip { reason } => assert!(reason.contains("Nothing changed"), "{reason}"),
            PlanOutcome::Run { .. } => panic!("expected skip after exhaustion"),
        }

        // Edit pkg3 in a newer commit: Run 4 picks up only pkg3.
        std::fs::write(root.join("pkg3/src/lib.rs"), "pub fn updated() {}\n").expect("write");
        commit(root, "edit pkg3");
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&request, Some(&github)).expect("run 4")
        else {
            panic!("expected run 4");
        };
        let names: Vec<_> = groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        assert_eq!(names, ["pkg3"]);
        assert_eq!(deferred, Vec::<String>::new());
    }

    #[test]
    fn capped_no_edit_runs_include_mid_cycle_edits_without_starving_deferred_parts() {
        let temp = nine_package_repository();
        let root = temp.path();
        let job = Job::load(root, "rustdoc").expect("job");
        let github = crate::reply::fake::Fake::default();
        let mut capped = scheduled_request(root, "rustdoc", &job, &[]);
        capped.max_parts = 4;

        // Batch A: pkg1..=pkg4, defers pkg5..=pkg9.
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&capped, Some(&github)).expect("batch a")
        else {
            panic!("expected batch a");
        };
        save_no_edit_batch(root, &job, &groups, &deferred);

        // Mid-cycle edit to pkg1 while pkg5..=pkg9 are deferred.
        std::fs::write(root.join("pkg1/src/lib.rs"), "pub fn v2() {}\n").expect("write");
        commit(root, "mid-cycle edit pkg1");

        // Batch B: takes deferred pkg5..=pkg8 first, defers pkg9 and newly edited pkg1.
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&capped, Some(&github)).expect("batch b")
        else {
            panic!("expected batch b");
        };
        let mut batch_b: Vec<_> = groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        batch_b.sort_unstable();
        assert_eq!(batch_b, ["pkg5", "pkg6", "pkg7", "pkg8"]);
        let mut deferred_sorted = deferred.clone();
        deferred_sorted.sort_unstable();
        assert_eq!(deferred_sorted, ["pkg1", "pkg9"]);
        save_no_edit_batch(root, &job, &groups, &deferred);

        // Batch C: finishes pkg1 and pkg9.
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&capped, Some(&github)).expect("batch c")
        else {
            panic!("expected batch c");
        };
        let mut batch_c: Vec<_> = groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        batch_c.sort_unstable();
        assert_eq!(batch_c, ["pkg1", "pkg9"]);
        assert_eq!(deferred, Vec::<String>::new());
        save_no_edit_batch(root, &job, &groups, &deferred);

        // Batch D: exhausted -> skips cleanly.
        assert!(matches!(
            plan(&capped, Some(&github)).expect("batch d"),
            PlanOutcome::Skip { .. }
        ));
    }

    #[test]
    fn failed_package_rotates_behind_untouched_work_and_remains_eligible() {
        use crate::work::{Report, State};

        let temp = repository();
        let root = temp.path();
        let job = Job::load(root, "rustdoc").expect("job");
        let github = crate::reply::fake::Fake::default();
        let mut req = scheduled_request(root, "rustdoc", &job, &[]);
        req.max_parts = 1;

        let make_report = |part: Part, state: State| Report {
            part,
            state,
            note: "note".to_owned(),
            elsewhere: Vec::new(),
            unchecked: Vec::new(),
            withheld: false,
            cost: 0.0,
            patch: String::new(),
            unfinished: false,
        };

        // Run 1 (cap 1 on `one`, `one_models`, `two`): picks `one`, which fails (entire batch
        // fails, 0 commits). Progress is still saved with `one` rotated behind `one_models` & `two`.
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&req, Some(&github)).expect("run 1")
        else {
            panic!("expected run 1");
        };
        let first = groups[0][0].clone();
        assert_eq!(first.name, "one");
        assert_eq!(deferred, ["one_models", "two"]);
        let mut reports = vec![make_report(first, State::Failed)];
        let (commits, record) =
            crate::finish::commit(root, "rustdoc", &job, &mut reports, false, &deferred)
                .expect("commit 1");
        assert_eq!(commits, 0);
        assert!(record.contains("Agent-Failed: one\n"), "{record}");
        crate::finish::save_progress_local(root, "rustdoc", &record).expect("save 1");

        // Run 2: `one_models` gets its turn (untouched work ahead of failed `one`).
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&req, Some(&github)).expect("run 2")
        else {
            panic!("expected run 2");
        };
        assert_eq!(groups[0][0].name, "one_models");
        assert_eq!(deferred, ["two", "one"]);
        save_no_edit_batch(root, &job, &groups, &deferred);

        // Run 3: `two` gets its turn before `one` is retried.
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&req, Some(&github)).expect("run 3")
        else {
            panic!("expected run 3");
        };
        assert_eq!(groups[0][0].name, "two");
        assert_eq!(deferred, ["one"]);
        save_no_edit_batch(root, &job, &groups, &deferred);

        // Run 4: `one` remains eligible and gets retried once untouched packages finished.
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&req, Some(&github)).expect("run 4")
        else {
            panic!("expected run 4");
        };
        assert_eq!(groups[0][0].name, "one");
        assert_eq!(deferred, Vec::<String>::new());
        save_no_edit_batch(root, &job, &groups, &deferred);

        // Run 5: all three done -> skips cleanly.
        assert!(matches!(
            plan(&req, Some(&github)).expect("run 5"),
            PlanOutcome::Skip { .. }
        ));
    }

    #[test]
    fn progress_ref_pushes_from_shallow_finish_and_fetches_on_fresh_plan_runner() {
        let place = tempfile::tempdir().expect("place");
        let origin = place.path().join("origin.git");
        let origin_url = origin.display().to_string();
        git(place.path(), &["init", "--bare", "-q", &origin_url]).expect("bare");

        let seed = repository();
        git(seed.path(), &["remote", "add", "origin", &origin_url]).expect("remote");
        git(
            seed.path(),
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        )
        .expect("push main");

        // Runner 1 (`finish` uses shallow fetch-depth: 1): saves and pushes progress ref.
        let finish_runner = place.path().join("finish-runner");
        let clone_args = [
            "clone",
            "-q",
            "--depth=1",
            "--branch",
            "main",
            &format!("file://{origin_url}"),
            &finish_runner.display().to_string(),
        ];
        git(place.path(), &clone_args).expect("shallow clone");
        let job = Job::load(&finish_runner, "rustdoc").expect("job");
        let mut req = scheduled_request(&finish_runner, "rustdoc", &job, &[]);
        req.max_parts = 2;
        let github = crate::reply::fake::Fake::default();
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&req, Some(&github)).expect("plan 1")
        else {
            panic!("expected run 1");
        };
        assert_eq!(deferred, ["two"]);
        let mut reports: Vec<crate::work::Report> = groups
            .iter()
            .flatten()
            .cloned()
            .map(|part| crate::work::Report {
                part,
                state: crate::work::State::Unchanged,
                note: "Unchanged.".to_owned(),
                elsewhere: Vec::new(),
                unchecked: Vec::new(),
                withheld: false,
                cost: 0.0,
                patch: String::new(),
                unfinished: false,
            })
            .collect();
        let (commits, record) = crate::finish::commit(
            &finish_runner,
            "rustdoc",
            &job,
            &mut reports,
            false,
            &deferred,
        )
        .expect("commit");
        assert_eq!(commits, 0);
        crate::finish::publish_progress(&finish_runner, "rustdoc", &record)
            .expect("publish progress");

        // Runner 2 (fresh full clone): fetches progress ref and sees only `two`.
        let plan_runner = place.path().join("plan-runner");
        let fresh_args = [
            "clone",
            "-q",
            "--branch",
            "main",
            &origin_url,
            &plan_runner.display().to_string(),
        ];
        git(place.path(), &fresh_args).expect("fresh clone");
        let reference = progress_ref("rustdoc");
        let refspec = format!("+{reference}:{reference}");
        git(
            &plan_runner,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch");
        let mut req2 = scheduled_request(&plan_runner, "rustdoc", &job, &[]);
        req2.max_parts = 2;
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&req2, Some(&github)).expect("plan 2")
        else {
            panic!("expected run 2");
        };
        let names: Vec<_> = groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        assert_eq!(names, ["two"]);
        assert_eq!(deferred, Vec::<String>::new());
    }

    fn commit_unchanged_record(
        root: &Path,
        job: &Job,
        groups: &[Vec<Part>],
        deferred: &[String],
    ) -> String {
        let mut reports: Vec<crate::work::Report> = groups
            .iter()
            .flatten()
            .cloned()
            .map(|part| crate::work::Report {
                part,
                state: crate::work::State::Unchanged,
                note: "Unchanged.".to_owned(),
                elsewhere: Vec::new(),
                unchecked: Vec::new(),
                withheld: false,
                cost: 0.0,
                patch: String::new(),
                unfinished: false,
            })
            .collect();
        let (commits, record) =
            crate::finish::commit(root, "rustdoc", job, &mut reports, false, deferred)
                .expect("commit");
        assert_eq!(commits, 0);
        record
    }

    fn seed_origin_with_divergent_feature_branch(place: &Path) -> String {
        let origin = place.join("origin.git");
        let origin_url = origin.display().to_string();
        git(place, &["init", "--bare", "-q", &origin_url]).expect("bare");
        let seed = repository();
        git(seed.path(), &["remote", "add", "origin", &origin_url]).expect("remote");
        git(
            seed.path(),
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        )
        .expect("push main");
        git(seed.path(), &["checkout", "-q", "-b", "feature/divergent"]).expect("branch");
        std::fs::write(seed.path().join("one/src/lib.rs"), "pub fn branch() {}\n").expect("write");
        commit(seed.path(), "divergent feature commit");
        git(
            seed.path(),
            &["push", "-q", "origin", "HEAD:refs/heads/feature/divergent"],
        )
        .expect("push feature");
        origin_url
    }

    fn clone_branch(
        place: &Path,
        origin_url: &str,
        dir_name: &str,
        branch: &str,
    ) -> std::path::PathBuf {
        let dest = place.join(dir_name);
        let dest_str = dest.display().to_string();
        git(
            place,
            &["clone", "-q", "--branch", branch, origin_url, &dest_str],
        )
        .expect("clone");
        dest
    }

    #[test]
    fn divergent_branch_dispatch_does_not_erase_default_branch_scheduled_progress() {
        let place = tempfile::tempdir().expect("place");
        let origin_url = seed_origin_with_divergent_feature_branch(place.path());

        // 1. Capped no-edit scheduled run on `main` publishes the shared checkpoint.
        let main_runner = clone_branch(place.path(), &origin_url, "main-runner", "main");
        let job = Job::load(&main_runner, "rustdoc").expect("job");
        let github = crate::reply::fake::Fake::default();
        let mut sched_req = scheduled_request(&main_runner, "rustdoc", &job, &[]);
        sched_req.max_parts = 2;
        let PlanOutcome::Run {
            groups,
            deferred,
            progress_lease,
            ..
        } = plan(&sched_req, Some(&github)).expect("main plan 1")
        else {
            panic!("expected main run 1");
        };
        assert_eq!(deferred, ["two"]);
        let record = commit_unchanged_record(&main_runner, &job, &groups, &deferred);
        assert_eq!(
            crate::finish::publish_progress_for_branch(
                &main_runner,
                "rustdoc",
                &record,
                Some("refs/heads/main"),
                "main",
                Some(&progress_lease),
            )
            .expect("publish main checkpoint"),
            crate::finish::ProgressPublish::Published
        );

        // 2. Manual `all` dispatch on the divergent feature branch with no edits must NOT
        //    overwrite the shared progress ref.
        let feature_runner = clone_branch(
            place.path(),
            &origin_url,
            "feature-runner",
            "feature/divergent",
        );
        let feature_job = Job::load(&feature_runner, "rustdoc").expect("feature job");
        let feature_req = PlanRequest {
            root: &feature_runner,
            job: &feature_job,
            selection: Selection::All,
            max_parts: 0,
            scheduled: false,
            ..sched_req
        };
        let PlanOutcome::Run {
            groups: feature_groups,
            deferred: feature_deferred,
            ..
        } = plan(&feature_req, Some(&github)).expect("feature plan")
        else {
            panic!("expected feature run");
        };
        let feature_record = commit_unchanged_record(
            &feature_runner,
            &feature_job,
            &feature_groups,
            &feature_deferred,
        );
        for current_ref in [Some("refs/heads/feature/divergent"), None] {
            assert_eq!(
                crate::finish::publish_progress_for_branch(
                    &feature_runner,
                    "rustdoc",
                    &feature_record,
                    current_ref,
                    "main",
                    None,
                )
                .expect("skip non-default branch"),
                crate::finish::ProgressPublish::SkippedBranch
            );
        }

        // 3. Next scheduled run on a fresh `main` runner resumes directly at `two`.
        let resume_runner = clone_branch(place.path(), &origin_url, "resume-runner", "main");
        let reference = progress_ref("rustdoc");
        let refspec = format!("+{reference}:{reference}");
        git(
            &resume_runner,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch checkpoint");
        let resume_job = Job::load(&resume_runner, "rustdoc").expect("resume job");
        let mut resume_req = scheduled_request(&resume_runner, "rustdoc", &resume_job, &[]);
        resume_req.max_parts = 2;
        let PlanOutcome::Run {
            groups: resume_groups,
            deferred: resume_deferred,
            ..
        } = plan(&resume_req, Some(&github)).expect("resume plan")
        else {
            panic!("expected resume run");
        };
        let names: Vec<_> = resume_groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        assert_eq!(names, ["two"]);
        assert_eq!(resume_deferred, Vec::<String>::new());
    }

    fn plan_and_commit_unchanged(
        root: &Path,
        github: &crate::reply::fake::Fake,
    ) -> (String, ProgressLease) {
        let job = Job::load(root, "rustdoc").expect("job");
        let req = scheduled_request(root, "rustdoc", &job, &[]);
        let PlanOutcome::Run {
            groups,
            deferred,
            progress_lease,
            ..
        } = plan(&req, Some(github)).expect("plan")
        else {
            panic!("expected run");
        };
        let record = commit_unchanged_record(root, &job, &groups, &deferred);
        (record, progress_lease)
    }

    fn assert_stale_scheduled_and_manual(
        root: &Path,
        github: &crate::reply::fake::Fake,
    ) -> (String, ProgressLease) {
        let job = Job::load(root, "rustdoc").expect("job");
        let sched = scheduled_request(root, "rustdoc", &job, &[]);
        assert!(
            plan(&sched, Some(github)).is_err(),
            "stale/orphaned scheduled rerun must fail closed before starting agents"
        );
        let manual = PlanRequest {
            scheduled: false,
            ..sched
        };
        let PlanOutcome::Run {
            groups,
            deferred,
            progress_lease,
            ..
        } = plan(&manual, None).expect("manual stale plan")
        else {
            panic!("expected manual run");
        };
        assert_eq!(progress_lease, ProgressLease::Stale);
        let record = commit_unchanged_record(root, &job, &groups, &deferred);
        (record, progress_lease)
    }

    #[test]
    fn stale_rerun_at_older_commit_and_concurrent_same_base_run_cannot_roll_back_checkpoint() {
        use crate::finish::{ProgressPublish, publish_progress_for_branch};

        let place = tempfile::tempdir().expect("place");
        let origin_url = place.path().join("origin.git").display().to_string();
        git(place.path(), &["init", "--bare", "-q", &origin_url]).expect("bare");
        let seed = repository();
        git(seed.path(), &["remote", "add", "origin", &origin_url]).expect("remote");
        git(
            seed.path(),
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        )
        .expect("push A");
        let commit_a = git(seed.path(), &["rev-parse", "HEAD"])
            .expect("rev A")
            .trim()
            .to_owned();

        let github = crate::reply::fake::Fake::default();
        let refspec = format!("+{r}:{r}", r = progress_ref("rustdoc"));
        let push_main = |root: &Path, rec: &str, lease: Option<&ProgressLease>| {
            publish_progress_for_branch(
                root,
                "rustdoc",
                rec,
                Some("refs/heads/main"),
                "main",
                lease,
            )
            .expect("publish_progress_for_branch")
        };

        // 1. Complete no-edit run at A -> publishes checkpoint C_A.
        let run_a = clone_branch(place.path(), &origin_url, "run-a", "main");
        let (rec_a, lease_a) = plan_and_commit_unchanged(&run_a, &github);
        assert_eq!(lease_a, ProgressLease::Absent);
        assert_eq!(
            push_main(&run_a, &rec_a, Some(&lease_a)),
            ProgressPublish::Published
        );

        // 2. Advance `main` to B, plan & finish at B -> publishes C_B; concurrent same-base run
        //    carrying the same lease C_A is fenced out as SkippedConflict.
        std::fs::write(seed.path().join("one/src/lib.rs"), "pub fn v2() {}\n").expect("edit B");
        commit(seed.path(), "commit B");
        git(
            seed.path(),
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        )
        .expect("push B");

        let run_b = clone_branch(place.path(), &origin_url, "run-b", "main");
        git(
            &run_b,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch C_A");
        let (rec_b, lease_b) = plan_and_commit_unchanged(&run_b, &github);
        assert!(matches!(lease_b, ProgressLease::Expected(_)));
        assert_eq!(
            push_main(&run_b, &rec_b, Some(&lease_b)),
            ProgressPublish::Published
        );
        // A concurrent same-base run B2 that planned against the same lease C_A and produced a
        // different record (e.g. leaving `one` unfinished) must be fenced out as SkippedConflict.
        let rec_b_concurrent = format!("{rec_b}{LEFT} one\n");
        assert_eq!(
            push_main(&run_b, &rec_b_concurrent, Some(&lease_b)),
            ProgressPublish::SkippedConflict
        );

        // 3. Re-run the older workflow at A (still on `refs/heads/main`): scheduled changed-only
        //    planning fails closed without starting agents, while a manual rerun gets a Stale
        //    lease and finish refuses to roll back C_B (with or without a plan-time lease).
        let rerun_a = clone_branch(place.path(), &origin_url, "rerun-a", "main");
        git(&rerun_a, &["checkout", "--quiet", "--detach", &commit_a]).expect("checkout A");
        git(
            &rerun_a,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch C_B");
        let (rec_rerun, lease_rerun) = assert_stale_scheduled_and_manual(&rerun_a, &github);
        for lease in [Some(&lease_rerun), None] {
            assert_eq!(
                push_main(&rerun_a, &rec_rerun, lease),
                ProgressPublish::SkippedStale
            );
        }

        // 4. Next scheduled run on a fresh `main` runner at B still sees C_B and skips cleanly.
        let verify_b = clone_branch(place.path(), &origin_url, "verify-b", "main");
        git(
            &verify_b,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch preserved C_B");
        let job_verify = Job::load(&verify_b, "rustdoc").expect("job verify");
        let req_verify = scheduled_request(&verify_b, "rustdoc", &job_verify, &[]);
        assert!(matches!(
            plan(&req_verify, Some(&github)).expect("B still skips"),
            PlanOutcome::Skip { .. }
        ));
    }

    fn seed_and_rewrite_main(
        place: &Path,
        github: &crate::reply::fake::Fake,
    ) -> (String, String, std::path::PathBuf, String) {
        use crate::finish::{ProgressPublish, publish_progress_for_branch};

        let origin_path = place.join("origin.git");
        let origin_url = origin_path.display().to_string();
        git(place, &["init", "--bare", "-q", &origin_url]).expect("bare");
        let seed = repository();
        git(seed.path(), &["remote", "add", "origin", &origin_url]).expect("remote");
        git(
            seed.path(),
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        )
        .expect("push B");
        let old_b = git(seed.path(), &["rev-parse", "HEAD"])
            .expect("rev B")
            .trim()
            .to_owned();

        // Publish checkpoint C_B at original `main` tip B.
        let run_b = clone_branch(place, &origin_url, "run-b", "main");
        let (rec_b, lease_b) = plan_and_commit_unchanged(&run_b, github);
        assert_eq!(
            publish_progress_for_branch(
                &run_b,
                "rustdoc",
                &rec_b,
                Some("refs/heads/main"),
                "main",
                Some(&lease_b),
            )
            .expect("publish C_B"),
            ProgressPublish::Published
        );
        let c_b_oid = git(&origin_path, &["rev-parse", &progress_ref("rustdoc")])
            .expect("C_B oid")
            .trim()
            .to_owned();

        // Rewrite `main` history (force-push a brand-new root commit) so B is unreachable.
        git(seed.path(), &["checkout", "-q", "--orphan", "rewritten"]).expect("orphan");
        git(seed.path(), &["add", "."]).expect("add");
        commit(seed.path(), "rewritten main history");
        git(
            seed.path(),
            &["push", "-q", "--force", "origin", "HEAD:refs/heads/main"],
        )
        .expect("force-push rewritten main");
        (origin_url, old_b, run_b, c_b_oid)
    }

    #[test]
    fn rewritten_default_branch_recovers_checkpoint_while_fencing_orphaned_rerun() {
        use crate::finish::{ProgressPublish, publish_progress_for_branch};

        let place = tempfile::tempdir().expect("place");
        let github = crate::reply::fake::Fake::default();
        let (origin_url, old_b, run_b, c_b_oid) = seed_and_rewrite_main(place.path(), &github);
        let origin_path = place.path().join("origin.git");
        let refspec = format!("+{r}:{r}", r = progress_ref("rustdoc"));

        // 1. Plan -> finish on the rewritten `main` tip recovers via CAS against C_B's OID.
        let run_new = clone_branch(place.path(), &origin_url, "run-new", "main");
        git(
            &run_new,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch C_B");
        let (rec_new, lease_new) = plan_and_commit_unchanged(&run_new, &github);
        assert_eq!(lease_new, ProgressLease::Expected(c_b_oid));
        assert_eq!(
            publish_progress_for_branch(
                &run_new,
                "rustdoc",
                &rec_new,
                Some("refs/heads/main"),
                "main",
                Some(&lease_new),
            )
            .expect("recover checkpoint"),
            ProgressPublish::Published
        );
        let c_new_oid = git(&origin_path, &["rev-parse", &progress_ref("rustdoc")])
            .expect("C_new oid")
            .trim()
            .to_owned();

        // 2. Subsequent scheduled run on the rewritten `main` skips unchanged work.
        let verify_new = clone_branch(place.path(), &origin_url, "verify-new", "main");
        git(
            &verify_new,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch C_new");
        let verify_job = Job::load(&verify_new, "rustdoc").expect("job");
        let verify_req = scheduled_request(&verify_new, "rustdoc", &verify_job, &[]);
        assert!(matches!(
            plan(&verify_req, Some(&github)).expect("rewritten main skips"),
            PlanOutcome::Skip { .. }
        ));

        // 3. An orphaned rerun at old pre-rewrite commit B whose local `origin/main` is STILL
        //    pinned to stale B — fetching ONLY the notes ref (matching production) — must verify
        //    against the fresh remote tip, fail closed on scheduled runs, stay fenced as Stale
        //    for manual runs, and leave C_new intact.
        git(
            &run_b,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch only C_new into stale old clone");
        assert_eq!(
            git(&run_b, &["rev-parse", "refs/remotes/origin/main"])
                .expect("stale local tracking ref")
                .trim(),
            old_b
        );
        let (rec_orphan, lease_orphan) = assert_stale_scheduled_and_manual(&run_b, &github);
        assert_eq!(
            publish_progress_for_branch(
                &run_b,
                "rustdoc",
                &rec_orphan,
                Some("refs/heads/main"),
                "main",
                Some(&lease_orphan),
            )
            .expect("orphan fenced"),
            ProgressPublish::SkippedStale
        );
        assert_eq!(
            git(&origin_path, &["rev-parse", &progress_ref("rustdoc")])
                .expect("remote C_new unchanged")
                .trim(),
            c_new_oid
        );

        // 4. When the remote tip cannot be freshly observed (missing/unreachable remote),
        //    unrelated checkpoints fail closed as Stale rather than authorizing replacement.
        git(&run_b, &["remote", "remove", "origin"]).expect("remove origin");
        assert_eq!(
            progress_lease(&run_b, "rustdoc").expect("offline lease"),
            ProgressLease::Stale
        );
    }

    fn seed_nine_pkg_origin_with_tagged_b(place: &Path) -> (String, String, tempfile::TempDir) {
        let origin_url = place.join("origin.git").display().to_string();
        git(place, &["init", "--bare", "-q", &origin_url]).expect("bare");
        let seed = nine_package_repository();
        let commit_a = git(seed.path(), &["rev-parse", "HEAD"])
            .expect("rev A")
            .trim()
            .to_owned();
        std::fs::write(seed.path().join("pkg1/src/lib.rs"), "pub fn b() {}\n").expect("edit B");
        commit(seed.path(), "commit B");
        git(seed.path(), &["tag", "keep-b"]).expect("tag B");
        git(seed.path(), &["remote", "add", "origin", &origin_url]).expect("remote");
        git(
            seed.path(),
            &[
                "push",
                "-q",
                "origin",
                "HEAD:refs/heads/main",
                "refs/tags/keep-b",
            ],
        )
        .expect("push B and tag");
        (origin_url, commit_a, seed)
    }

    #[test]
    fn rewound_default_branch_with_retained_descendant_recovers_while_stale_rerun_stays_fenced() {
        use crate::finish::{ProgressPublish, publish_progress_for_branch};

        let place = tempfile::tempdir().expect("place");
        let (origin_url, commit_a, seed) = seed_nine_pkg_origin_with_tagged_b(place.path());
        let origin_path = place.path().join("origin.git");
        let github = crate::reply::fake::Fake::default();
        let refspec = format!("+{r}:{r}", r = progress_ref("rustdoc"));

        // 1. Complete batch 1 at B -> publishes C_B (`Agent-Base: B`).
        let run_b = clone_branch(place.path(), &origin_url, "run-b", "main");
        let (rec_b, lease_b) = plan_and_commit_unchanged(&run_b, &github);
        assert_eq!(
            publish_progress_for_branch(
                &run_b,
                "rustdoc",
                &rec_b,
                Some("refs/heads/main"),
                "main",
                Some(&lease_b),
            )
            .expect("publish C_B"),
            ProgressPublish::Published
        );
        let c_b_oid = git(&origin_path, &["rev-parse", &progress_ref("rustdoc")])
            .expect("C_B oid")
            .trim()
            .to_owned();

        // 2. While B is still current on `main`, a stale rerun at A stays fenced as Stale.
        let stale_a = clone_branch(place.path(), &origin_url, "stale-a", "main");
        git(&stale_a, &["checkout", "--quiet", "--detach", &commit_a]).expect("detach A");
        git(
            &stale_a,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch C_B");
        assert_eq!(
            progress_lease(&stale_a, "rustdoc").expect("stale lease"),
            ProgressLease::Stale
        );

        // 3. Rewind `origin`'s `main` back to A while `refs/tags/keep-b` retains B.
        git(
            seed.path(),
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{commit_a}:refs/heads/main"),
            ],
        )
        .expect("rewind main to A");

        // 4. Fresh runner at A (still has B via tag `keep-b`) recovers via CAS and advances.
        let rewind_1 = clone_branch(place.path(), &origin_url, "rewind-1", "main");
        git(&rewind_1, &["fetch", "--quiet", "--tags", "origin"]).expect("fetch tags");
        git(
            &rewind_1,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch C_B");
        let job_1 = Job::load(&rewind_1, "rustdoc").expect("job");
        let first_req = scheduled_request(&rewind_1, "rustdoc", &job_1, &[]);
        let PlanOutcome::Run {
            groups,
            deferred,
            progress_lease: lease_1,
            ..
        } = plan(&first_req, Some(&github)).expect("rewind batch 1")
        else {
            panic!("expected rewind batch 1");
        };
        assert_eq!(deferred, ["pkg9"]);
        assert_eq!(lease_1, ProgressLease::Expected(c_b_oid));
        let first_record = commit_unchanged_record(&rewind_1, &job_1, &groups, &deferred);
        assert_eq!(
            publish_progress_for_branch(
                &rewind_1,
                "rustdoc",
                &first_record,
                Some("refs/heads/main"),
                "main",
                Some(&lease_1),
            )
            .expect("publish rewound batch 1"),
            ProgressPublish::Published
        );

        let rewind_2 = clone_branch(place.path(), &origin_url, "rewind-2", "main");
        git(
            &rewind_2,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        )
        .expect("fetch C_A");
        let job_2 = Job::load(&rewind_2, "rustdoc").expect("job 2");
        let second_req = scheduled_request(&rewind_2, "rustdoc", &job_2, &[]);
        let PlanOutcome::Run {
            groups: groups_2,
            deferred: deferred_2,
            ..
        } = plan(&second_req, Some(&github)).expect("rewind batch 2")
        else {
            panic!("expected rewind batch 2");
        };
        let names: Vec<_> = groups_2.iter().flatten().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["pkg9"]);
        assert_eq!(deferred_2, Vec::<String>::new());
    }

    #[test]
    fn capped_manual_named_selection_rejects_oversized_batch_and_preserves_checkpoint() {
        let place = repository();
        let root = place.path();
        let job = Job::load(root, "rustdoc").expect("job");
        let github = crate::reply::fake::Fake::default();

        // Run and save an up-to-date checkpoint covering all packages so scheduled runs skip.
        let sched_req = scheduled_request(root, "rustdoc", &job, &[]);
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&sched_req, Some(&github)).expect("initial scheduled run")
        else {
            panic!("expected initial run");
        };
        save_no_edit_batch(root, &job, &groups, &deferred);
        assert!(matches!(
            plan(&sched_req, Some(&github)).expect("scheduled skip"),
            PlanOutcome::Skip { .. }
        ));

        // Manually requesting two unchanged packages with `max_parts = 1` must fail clearly
        // instead of silently dropping the second package.
        let oversized = PlanRequest {
            root,
            name: "rustdoc",
            job: &job,
            selection: Selection::Named(vec!["one".to_owned(), "two".to_owned()]),
            runners: 10,
            per_runner: 8,
            max_parts: 1,
            scheduled: false,
            private: false,
            readers: &[],
            actor: Some("alice"),
            repository: Some("owner/repo"),
            checkpoint_error: None,
        };
        let Err(err) = plan(&oversized, Some(&github)) else {
            panic!("oversized explicit selection must be rejected");
        };
        assert!(err.contains("2 packages") && err.contains("(1)"), "{err}");
        assert!(err.contains("Split"), "{err}");

        // Splitting the manual request into batches within the cap runs each package cleanly
        // without corrupting the general checkpoint.
        for name in ["one", "two"] {
            let single = PlanRequest {
                selection: Selection::Named(vec![name.to_owned()]),
                ..oversized
            };
            let PlanOutcome::Run {
                groups, deferred, ..
            } = plan(&single, Some(&github)).expect("single batch")
            else {
                panic!("expected run for {name}");
            };
            assert_eq!(groups[0][0].name, name);
            assert_eq!(deferred, Vec::<String>::new());
        }

        // Manual run with default `max_parts = 0` (unlimited) runs both requested packages.
        let unlimited = PlanRequest {
            max_parts: 0,
            ..oversized
        };
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&unlimited, Some(&github)).expect("unlimited manual")
        else {
            panic!("expected unlimited run");
        };
        let names: Vec<_> = groups
            .iter()
            .flatten()
            .map(|part| part.name.as_str())
            .collect();
        assert_eq!(names, ["one", "two"]);
        assert_eq!(deferred, Vec::<String>::new());

        // The general scheduled checkpoint was untouched, so scheduled runs still skip cleanly.
        assert!(matches!(
            plan(&sched_req, Some(&github)).expect("scheduled still skips"),
            PlanOutcome::Skip { .. }
        ));
    }

    #[test]
    fn job_branch_matching_is_exact() {
        assert!(is_job_branch("agents/readme-51878783825-1", "readme"));
        assert!(is_job_branch("agents/my-job-12-3", "my-job"));
        assert!(!is_job_branch("agents/my-job-12-3", "my"));
        assert!(!is_job_branch("agents/readme-12", "readme"));
        assert!(!is_job_branch("agents/readme-abc-1", "readme"));
        assert!(!is_job_branch("feature/readme-12-1", "readme"));
    }

    #[test]
    fn squash_commit_with_repeated_identical_bases_resumes_deferred_and_rejects_conflicting() {
        let place = tempfile::tempdir().expect("place");
        let root = place.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"2\"\n",
        )
        .expect("workspace");
        for name in ["a", "b", "c"] {
            std::fs::create_dir_all(root.join(name).join("src")).expect("dir");
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
            )
            .expect("pkg");
            std::fs::write(root.join(name).join("src/lib.rs"), "pub fn f() {}\n").expect("lib");
        }
        git(root, &["init", "-q", "-b", "main"]).expect("init");
        commit(root, "initial");
        let base_1 = git(root, &["rev-parse", "HEAD"])
            .expect("base 1")
            .trim()
            .to_owned();

        // 1. Squash-style commit combining two package commit messages (each carrying the same
        //    generated record with `Agent-Left: c`): next run resumes ONLY `c`.
        let record_1 = format!("{JOB} rustdoc\n{BASE} {base_1}\n{LEFT} c\n");
        std::fs::write(root.join("a/src/lib.rs"), "/// A.\npub fn f() {}\n").expect("a");
        std::fs::write(root.join("b/src/lib.rs"), "/// B.\npub fn f() {}\n").expect("b");
        commit(
            root,
            &format!(
                "Squashed PR (#1)\n\n\
                 * docs(a): x\n\n{record_1}\n\
                 * docs(b): x\n\n{record_1}"
            ),
        );
        let job = Job::load(root, "rustdoc").expect("job");
        let github = crate::reply::fake::Fake::default();
        let mut req = scheduled_request(root, "rustdoc", &job, &[]);
        req.max_parts = 2;
        let PlanOutcome::Run {
            groups, deferred, ..
        } = plan(&req, Some(&github)).expect("resume after squash")
        else {
            panic!("expected run for deferred c");
        };
        let names: Vec<_> = groups.iter().flatten().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["c"]);
        assert_eq!(deferred, Vec::<String>::new());

        // 2. Squash-style commit with repeated identical bases and NO deferred work: next run
        //    skips cleanly instead of restarting packages.
        let base_2 = git(root, &["rev-parse", "HEAD"])
            .expect("base 2")
            .trim()
            .to_owned();
        let record_2 = format!("{JOB} rustdoc\n{BASE} {base_2}\n");
        std::fs::write(root.join("c/src/lib.rs"), "/// C.\npub fn f() {}\n").expect("c");
        commit(
            root,
            &format!(
                "Squashed PR (#2)\n\n\
                 * docs(c): x\n\n{record_2}\n\
                 * docs(c): y\n\n{record_2}"
            ),
        );
        assert!(matches!(
            plan(&req, Some(&github)).expect("skip after complete squash"),
            PlanOutcome::Skip { .. }
        ));

        // 3. Conflicting `Agent-Base:` lines in a merged commit are rejected.
        let conflicting = format!("{JOB} rustdoc\n{BASE} {base_1}\n{BASE} {base_2}\n");
        assert!(parse_run_record(root, &conflicting, true).is_none());

        // 4. Lookup helper distinguishes Commit / Other / Missing / Error and recovery rejects
        //    null and wrong-format OIDs.
        let tree = git(root, &["rev-parse", "HEAD:"]).expect("tree");
        assert_eq!(lookup_object(root, &base_2), ObjectLookup::Commit);
        assert_eq!(lookup_object(root, tree.trim()), ObjectLookup::Other);
        assert_eq!(lookup_object(root, &"1".repeat(40)), ObjectLookup::Missing);
        let non_repo = tempfile::tempdir().expect("non repo");
        assert_eq!(lookup_object(non_repo.path(), &base_2), ObjectLookup::Error);
        assert!(!can_recover_checkpoint_from_fresh_remote_tip(
            root,
            &"0".repeat(40)
        ));
        assert!(!can_recover_checkpoint_from_fresh_remote_tip(
            root,
            &"a".repeat(64)
        ));
    }
}
