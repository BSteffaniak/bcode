//! Turning reports into commits and a pull request.
use crate::{
    check::{Failure, new_failures, shell},
    git::{check_changes, git, output, run, run_with},
    job::{Job, Part},
    plan::{BASE, FAILED, JOB, LEFT},
    work::{Report, State},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt::Write as _, path::Path, time::Duration};

/// The reports below this directory, by part.
pub fn reports(directory: &Path) -> Result<Vec<Report>, String> {
    fn collect(directory: &Path, found: &mut Vec<Report>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                collect(&path, found)?;
            } else if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                found.push(serde_json::from_str(&std::fs::read_to_string(&path)?)?);
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    // No runner may have got to the point of writing any.
    if !directory.exists() {
        return Ok(found);
    }
    collect(directory, &mut found).map_err(|error| format!("{}: {error}", directory.display()))?;
    found.sort_by(|one, other| one.part.path.cmp(&other.part.path));
    Ok(found)
}

/// Adds the parts that no report tells of, because their runner ended early. Changes to a part that was
/// not planned are refused: a report comes from where code of an agent ran, and the part that it names
/// decides which files may change.
pub fn add_missing(reports: &mut Vec<Report>, planned: &[Vec<Part>]) {
    for report in reports.iter_mut() {
        let is_planned = planned.iter().flatten().any(|part| *part == report.part);
        if report.state == State::Changed && !is_planned {
            report.state = State::Failed;
            "This part was not planned.".clone_into(&mut report.note);
        }
    }
    for part in planned.iter().flatten() {
        if !reports.iter().any(|report| report.part == *part) {
            reports.push(Report {
                part: part.clone(),
                state: State::Left,
                note: "Its runner ended early.".to_owned(),
                elsewhere: Vec::new(),
                unchecked: Vec::new(),
                withheld: false,
                cost: 0.0,
                patch: String::new(),
                unfinished: false,
            });
        }
    }
}

/// Refuses changes of a report that the job does not allow for its part. It looks at them in an index of
/// its own on top of this tree, so that no file is written before.
fn check_patch(root: &Path, job: &Job, report: &Report, tree: &str) -> Result<(), String> {
    let editable = job.editable()?;
    let place = tempfile::tempdir().map_err(|error| error.to_string())?;
    let index = place.path().join("index").display().to_string();
    let git = |arguments: &[&str], input: Option<&str>| {
        run_with(root, "git", arguments, input, &[("GIT_INDEX_FILE", &index)])
    };
    git(&["read-tree", tree], None)?;
    git(&["apply", "--cached", "-"], Some(&report.patch))?;
    let changed = git(
        &[
            "diff",
            "--cached",
            "--raw",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
            tree,
        ],
        None,
    )?;
    check_changes(&changed, |file| {
        report
            .part
            .within(file)
            .is_some_and(|file| editable.is_match(file))
    })
}

/// Commits each part's changes and returns their number. A part whose changes do not apply, or are none
/// that the job allows, becomes a failed one. The commits tell the next run what this one covered,
/// unless a user `picked` its parts. Any `deferred` parts (not started because of a package limit)
/// are also recorded as left for the next run. The pull request needs the same words, which are
/// returned too, because it may be all that is left of the commits once it is merged.
pub fn commit(
    root: &Path,
    name: &str,
    job: &Job,
    reports: &mut [Report],
    picked: bool,
    deferred: &[String],
) -> Result<(usize, String), String> {
    let base = git(root, &["rev-parse", "HEAD"])?.trim().to_owned();
    // Every commit names the parts that are left, so first see which changes apply.
    let mut changed = Vec::new();
    let mut tree = git(root, &["write-tree"])?.trim().to_owned();
    for (index, report) in reports.iter_mut().enumerate() {
        if report.state != State::Changed {
            continue;
        }
        let applied = check_patch(root, job, report, &tree)
            .and_then(|()| run(root, "git", &["apply", "--index", "-"], Some(&report.patch)));
        match applied {
            Ok(_) => {
                git(root, &["write-tree"])?.trim().clone_into(&mut tree);
                changed.push((index, tree.clone()));
            }
            Err(error) => {
                report.state = State::Failed;
                report.note = error;
            }
        }
    }
    let failed_names: BTreeSet<&str> = reports
        .iter()
        .filter(|report| report.unfinished || matches!(report.state, State::Left | State::Failed))
        .map(|report| report.part.name.as_str())
        .collect();
    // Preserve deferred order first (untouched work), then append attempted failures so `plan`
    // rotates failures behind untouched packages while keeping `Agent-Left:` complete.
    let mut seen_left = BTreeSet::new();
    let mut left_ordered = Vec::new();
    for part in deferred
        .iter()
        .map(String::as_str)
        .filter(|part| !part.is_empty())
        .chain(failed_names.iter().copied())
    {
        if seen_left.insert(part) {
            left_ordered.push(part);
        }
    }
    let left: String = left_ordered
        .into_iter()
        .fold(String::new(), |mut text, part| {
            let _ = writeln!(text, "{LEFT} {part}");
            text
        });
    let failed: String = failed_names
        .into_iter()
        .fold(String::new(), |mut text, part| {
            let _ = writeln!(text, "{FAILED} {part}");
            text
        });
    let record = if picked {
        format!("{JOB} {name}\n")
    } else {
        format!("{JOB} {name}\n{BASE} {base}\n{left}{failed}")
    };
    let commits = changed.len();
    for (index, tree) in changed {
        let report = &reports[index];
        // The working tree has all changes already.
        git(root, &["read-tree", &tree])?;
        let message = format!(
            "{}\n\n{}\n\n{record}",
            report.part.fill(&job.commit),
            plain(&report.note),
        );
        run(
            root,
            "git",
            &[
                "-c",
                "user.name=github-actions[bot]",
                "-c",
                "user.email=41898282+github-actions[bot]@users.noreply.github.com",
                "commit",
                "--quiet",
                "--file=-",
            ],
            Some(&message),
        )?;
    }
    Ok((commits, record))
}

/// What a run did, for its summary and the pull request. `verified` is what `verify` found,
/// `download` the command that gets the reports, `deferred` the parts skipped for this run's
/// package limit, and `readers` the GitHub logins that may decrypt withheld findings.
pub fn describe(
    reports: &[Report],
    verified: Option<&Verified>,
    download: &str,
    deferred: &[String],
    readers: &[String],
) -> String {
    let count = |state| {
        reports
            .iter()
            .filter(|report| report.state == state)
            .count()
    };
    let mut text = format!(
        "{} changed, {} needed no change, {} failed, {} left for the next run.\n",
        count(State::Changed),
        count(State::Unchanged),
        count(State::Failed),
        count(State::Left) + deferred.len(),
    );
    match verified {
        Some(Verified::Passed) => {
            text.push_str("\nThe whole repository was checked with these changes.\n");
        }
        Some(Verified::Failed(what)) => {
            let _ = write!(
                text,
                "\n**The check of the whole repository fails because of these changes.** Without them \
                 it succeeds.\n\n{}",
                block(what)
            );
        }
        Some(Verified::FailedBefore(new)) => {
            text.push_str(
                "\nThe check of the whole repository fails without these changes too, so it says \
                 little about them.\n",
            );
            if !new.is_empty() {
                let _ = write!(text, "Only with them it also says:\n\n{}", block(new));
            }
        }
        None => {}
    }
    let sections = [
        (State::Changed, "Changed"),
        (State::Failed, "Failed"),
        (State::Left, "Left for the next run"),
    ];
    for (state, title) in sections {
        let has_deferred = state == State::Left && !deferred.is_empty();
        if count(state) == 0 && !has_deferred {
            continue;
        }
        let _ = write!(text, "\n### {title}\n\n");
        for report in reports.iter().filter(|report| report.state == state) {
            // GitHub refuses descriptions beyond 65,536 characters.
            if text.len() > 50_000 {
                text.push_str("* and more\n");
                break;
            }
            let _ = write!(text, "* `{}`: {}", report.part.name, plain(&report.note));
            for command in &report.unchecked {
                let _ = write!(
                    text,
                    " **Not checked by `{command}`**, which fails without this too."
                );
            }
            text.push('\n');
        }
        if has_deferred && text.len() <= 50_000 {
            write_deferred(&mut text, deferred);
        }
    }
    if reports.iter().any(|report| report.withheld) {
        write_withheld(&mut text, download, readers);
    }
    let noticed: BTreeSet<_> = reports
        .iter()
        .flat_map(|report| &report.elsewhere)
        .map(|problem| plain(problem))
        .collect();
    if !noticed.is_empty() {
        text.push_str("\n### Noticed elsewhere\n\nNobody has changed or confirmed these.\n\n");
        for problem in noticed {
            if text.len() > 58_000 {
                text.push_str("* and more\n");
                break;
            }
            let _ = writeln!(text, "* {problem}");
        }
    }
    let cost: f64 = reports.iter().map(|report| report.cost).sum();
    if cost > 0.0 {
        let _ = write!(text, "\nThis use would cost ${cost:.2} at API prices.\n");
    }
    text
}

/// A program's words as they are.
fn block(output: &str) -> String {
    let text: String = output.replace("~~~", "~ ~ ~").chars().take(6000).collect();
    format!("~~~text\n{text}\n~~~\n")
}

fn write_deferred(text: &mut String, deferred: &[String]) {
    let listed: Vec<_> = deferred
        .iter()
        .take(20)
        .map(|part| format!("`{part}`"))
        .collect();
    let extra = deferred.len().saturating_sub(listed.len());
    let _ = write!(
        text,
        "* Deferred by this run's package limit ({}): {}",
        deferred.len(),
        listed.join(", ")
    );
    if extra > 0 {
        let _ = write!(text, ", and {extra} more");
    }
    text.push_str(".\n");
}

fn write_withheld(text: &mut String, download: &str, readers: &[String]) {
    let who = if readers.is_empty() {
        "The one who started the run".to_owned()
    } else {
        let list: Vec<_> = readers.iter().map(|login| format!("`{login}`")).collect();
        format!("Those named as readers ({})", list.join(", "))
    };
    let _ = write!(
        text,
        "\n### Found and not fixed\n\nThere is something that these changes do not fix. Everyone \
         can read this page, so it says no more. {who} can read it for seven \
         days, with [age](https://age-encryption.org) and the SSH key of their GitHub account:\n\n\
         ```sh\n{download} --pattern 'reports-*' --dir reports\n\
         find reports -name '*.age' -exec age --decrypt --identity ~/.ssh/id_ed25519 {{}} \\;\n```\n"
    );
}

/// An agent's words on one line, which notify nobody.
fn plain(note: &str) -> String {
    let words = note.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut text: String = words.chars().take(600).collect();
    if text.len() < words.len() {
        text.push('…');
    }
    text.replace('@', "@\u{200b}").replace("<!--", "&lt;!--")
}

/// Git ref where progress of a job's no-edit runs is kept without touching any branch.
#[must_use]
pub fn progress_ref(job: &str) -> String {
    format!("refs/notes/agents-{job}")
}

/// Plan-time lease guarding shared `refs/notes/agents-<job>` updates against stale reruns and
/// concurrent runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgressLease {
    /// The progress ref did not exist when `plan` ran; `finish` may create it only if still absent.
    Absent,
    /// The progress ref was at or behind `HEAD` with this exact commit OID; `finish` may advance
    /// it only if the remote ref still matches this OID.
    Expected(String),
    /// The existing progress ref is ahead of or unrelated to `HEAD` (or could not be fetched);
    /// `finish` must not overwrite it.
    Stale,
}

impl ProgressLease {
    /// Serializes the lease for workflow step outputs and `--progress-lease`.
    #[must_use]
    pub fn as_output(&self) -> &str {
        match self {
            Self::Absent => "absent",
            Self::Stale => "stale",
            Self::Expected(oid) => oid,
        }
    }

    /// Parses a lease value from `--progress-lease`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        match trimmed {
            "absent" => Ok(Self::Absent),
            "stale" => Ok(Self::Stale),
            oid if (40..=64).contains(&oid.len())
                && oid.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                Ok(Self::Expected(oid.to_owned()))
            }
            _ => Err(format!(
                "invalid `--progress-lease` value `{trimmed}` (expected `absent`, `stale`, or a \
                 Git commit OID)"
            )),
        }
    }
}

/// Outcome of attempting to publish a shared progress checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressPublish {
    /// Shared checkpoint ref was updated on `origin`.
    Published,
    /// Run did not target the repository's default branch; shared checkpoint left untouched.
    SkippedBranch,
    /// Run is stale relative to an existing checkpoint; shared checkpoint left untouched.
    SkippedStale,
    /// Another run updated the remote checkpoint concurrently (`--force-with-lease` rejected).
    SkippedConflict,
}

/// Creates an orphan commit object with an empty tree carrying `record`, without moving any ref.
fn create_progress_commit(root: &Path, record: &str) -> Result<String, String> {
    let empty_tree = run(root, "git", &["mktree"], Some(""))?.trim().to_owned();
    let commit = run(
        root,
        "git",
        &[
            "-c",
            "user.name=github-actions[bot]",
            "-c",
            "user.email=41898282+github-actions[bot]@users.noreply.github.com",
            "commit-tree",
            &empty_tree,
        ],
        Some(record),
    )?;
    Ok(commit.trim().to_owned())
}

/// Records `record` in the local progress ref for `job` as an orphan commit with an empty tree,
/// returning the new commit SHA.
#[cfg(test)]
pub fn save_progress_local(root: &Path, job: &str, record: &str) -> Result<String, String> {
    let commit = create_progress_commit(root, record)?;
    let reference = progress_ref(job);
    git(root, &["update-ref", &reference, &commit])?;
    Ok(commit)
}

/// Whether a run on `current_ref` (or `HEAD`'s symbolic ref when `None`) targets
/// `default_branch` (`refs/heads/<default_branch>`).
#[must_use]
pub fn is_default_branch_run(root: &Path, current_ref: Option<&str>, default_branch: &str) -> bool {
    let expected = format!("refs/heads/{default_branch}");
    let actual = current_ref
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            git(root, &["symbolic-ref", "--quiet", "HEAD"])
                .ok()
                .map(|out| out.trim().to_owned())
        });
    actual.as_deref() == Some(expected.as_str())
}

fn is_lease_rejection(error: &str) -> bool {
    error.contains("stale info") || error.contains("[rejected]")
}

/// Inspects `origin`'s current progress ref when no plan-time lease was supplied, failing closed
/// as [`ProgressLease::Stale`] whenever `HEAD` cannot be proven at or ahead of the remote base.
fn resolve_remote_lease(root: &Path, job: &str) -> Result<ProgressLease, String> {
    let reference = progress_ref(job);
    match git(
        root,
        &["fetch", "--quiet", "--no-tags", "origin", &reference],
    ) {
        Ok(_) => {}
        Err(error) if error.contains("couldn't find remote ref") => {
            return Ok(ProgressLease::Absent);
        }
        Err(error) => return Err(error),
    }
    let remote_oid = git(root, &["rev-parse", "--verify", "--quiet", "FETCH_HEAD"])?
        .trim()
        .to_owned();
    let message = git(root, &["log", "-1", "--format=%B", "FETCH_HEAD"])?;
    let expected_job = format!("{JOB} {job}");
    if !message.lines().any(|line| line.trim() == expected_job) {
        return Ok(ProgressLease::Stale);
    }
    let Some(remote_base) = message
        .lines()
        .filter_map(|line| line.trim().strip_prefix(BASE))
        .map(|value| value.trim().to_owned())
        .rfind(|value| !value.is_empty())
    else {
        return Ok(ProgressLease::Stale);
    };
    let head = git(root, &["rev-parse", "HEAD"])?.trim().to_owned();
    if remote_base == head
        || git(root, &["merge-base", "--is-ancestor", &remote_base, "HEAD"]).is_ok()
    {
        Ok(ProgressLease::Expected(remote_oid))
    } else {
        Ok(ProgressLease::Stale)
    }
}

/// Pushes a job's no-edit run progress ref to `origin` atomically using `lease`, returning
/// [`ProgressPublish::SkippedStale`] or [`ProgressPublish::SkippedConflict`] instead of rolling
/// back a newer or concurrent checkpoint.
pub fn publish_progress_with_lease(
    root: &Path,
    job: &str,
    record: &str,
    lease: &ProgressLease,
) -> Result<ProgressPublish, String> {
    let reference = progress_ref(job);
    let lease_arg = match lease {
        ProgressLease::Stale => return Ok(ProgressPublish::SkippedStale),
        ProgressLease::Absent => format!("--force-with-lease={reference}:"),
        ProgressLease::Expected(oid) => format!("--force-with-lease={reference}:{oid}"),
    };
    let commit = create_progress_commit(root, record)?;
    match git(
        root,
        &[
            "push",
            "--quiet",
            &lease_arg,
            "origin",
            &format!("{commit}:{reference}"),
        ],
    ) {
        Ok(_) => {
            git(root, &["update-ref", &reference, &commit])?;
            Ok(ProgressPublish::Published)
        }
        Err(error) if is_lease_rejection(&error) => Ok(ProgressPublish::SkippedConflict),
        Err(error) => Err(error),
    }
}

/// Saves and pushes a job's no-edit run progress ref to `origin` using a defensive remote lease
/// so stale or concurrent runs cannot roll back newer checkpoints.
#[cfg(test)]
pub fn publish_progress(root: &Path, job: &str, record: &str) -> Result<ProgressPublish, String> {
    let lease = resolve_remote_lease(root, job)?;
    publish_progress_with_lease(root, job, record, &lease)
}

/// Publishes a job's no-edit run progress ref to `origin` only when the run targets
/// `default_branch` and passes lease validation, preventing divergent branches, stale reruns, and
/// concurrent same-base runs from erasing or rolling back scheduled progress.
pub fn publish_progress_for_branch(
    root: &Path,
    job: &str,
    record: &str,
    current_ref: Option<&str>,
    default_branch: &str,
    lease: Option<&ProgressLease>,
) -> Result<ProgressPublish, String> {
    if !is_default_branch_run(root, current_ref, default_branch) {
        return Ok(ProgressPublish::SkippedBranch);
    }
    let effective = match lease {
        Some(lease) => lease.clone(),
        None => resolve_remote_lease(root, job)?,
    };
    publish_progress_with_lease(root, job, record, &effective)
}

/// Pushes the commits to a new branch and opens the pull request. Returns where to find it, or,
/// when it could not be opened, where to open it.
pub fn publish(
    root: &Path,
    repository: &str,
    base: &str,
    branch: &str,
    title: &str,
    body: &str,
) -> Result<String, String> {
    git(
        root,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("HEAD:refs/heads/{branch}"),
        ],
    )?;
    let opened = run(
        root,
        "gh",
        &[
            "pr",
            "create",
            "--repo",
            repository,
            "--base",
            base,
            "--head",
            branch,
            "--title",
            title,
            "--body-file",
            "-",
        ],
        Some(body),
    );
    match opened {
        Ok(address) => Ok(address.trim().to_owned()),
        Err(error) => {
            // The work is safe on the branch. Repositories can forbid workflows to do the rest.
            println!(
                "::warning::The branch {branch} has the changes, without a pull request: {error}"
            );
            Ok(format!(
                "https://github.com/{repository}/compare/{base}...{branch}?expand=1"
            ))
        }
    }
}

/// What the check of the whole repository found. The workflow carries it from job to job.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Verified {
    /// It succeeds with the changes.
    Passed,
    /// It fails because of them, with this.
    Failed(String),
    /// It fails without them too. These failures are new, if any.
    FailedBefore(String),
}

/// Runs the job's check of the whole repository, and if it fails once more on the commit `before`
/// the changes, which is checked out then. What the first run built is used again.
pub fn verify(root: &Path, command: &str, before: &str) -> Result<Verified, String> {
    let fails = || -> Result<Option<Failure>, String> {
        let failure = shell(root, command, VERIFY_TIME)?;
        if let Some(failure) = &failure {
            println!("{}", failure.output());
        }
        Ok(failure)
    };
    println!("Running `{command}` with the changes.");
    let Some(failure) = fails()? else {
        return Ok(Verified::Passed);
    };
    println!("\nIt fails. Running it without the changes.");
    git(
        root,
        &["checkout", "--quiet", "--force", "--detach", before],
    )?;
    Ok(fails()?.map_or_else(
        || Verified::Failed(failure.gist()),
        |known| Verified::FailedBefore(new_failures(&known, &failure).join("\n")),
    ))
}

/// Time for one run of that check. A job of a workflow ends after six hours.
const VERIFY_TIME: Duration = Duration::from_mins(160);

/// The branch that pull requests of this checkout go to.
pub fn default_branch(root: &Path, repository: &str) -> Result<String, String> {
    output(
        root,
        "gh",
        &[
            "repo",
            "view",
            repository,
            "--json",
            "defaultBranchRef",
            "--jq",
            ".defaultBranchRef.name",
        ],
    )
    .map(|name| name.trim().to_owned())
}
