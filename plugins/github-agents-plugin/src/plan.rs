//! Selecting the parts of a repository and spreading them over runners.
use crate::{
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

/// Plans a run: checks confidential readers, skips scheduled runs when a pull request of the same
/// job is still open or nothing changed, applies any package limit, and spreads parts over runners.
pub fn plan(request: &PlanRequest<'_>, github: Option<&dyn GitHub>) -> Result<PlanOutcome, String> {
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
        if let Some(pull) = open_pull_request(github, repository, request.name)? {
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
    }
    let (selected, left) =
        select_with_left(request.root, request.name, request.job, &request.selection)?;
    if selected.is_empty() {
        let reason = match request.selection {
            Selection::Changed => {
                format!(
                    "Nothing changed since the last merged run of `{}`.",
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
    let (parts, deferred) = apply_limit(selected, &left, limit);
    let groups = spread(request.root, parts, request.runners, request.per_runner);
    Ok(PlanOutcome::Run {
        groups,
        deferred,
        readers,
    })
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

/// Caps `parts` to `limit`, prioritizing parts left over from the previous run so none starve.
/// Returns `(taken, deferred_names)`.
#[must_use]
pub fn apply_limit(
    parts: Vec<Part>,
    left: &BTreeSet<String>,
    limit: Option<usize>,
) -> (Vec<Part>, Vec<String>) {
    let Some(limit) = limit else {
        return (parts, Vec::new());
    };
    if parts.len() <= limit {
        return (parts, Vec::new());
    }
    let (mut prioritized, rest): (Vec<_>, Vec<_>) = parts
        .into_iter()
        .partition(|part| left.contains(&part.name));
    prioritized.extend(rest);
    let deferred = prioritized
        .split_off(limit)
        .into_iter()
        .map(|part| part.name)
        .collect();
    (prioritized, deferred)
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
/// * Non-confidential jobs and private repositories need no readers.
/// * Named readers take precedence when provided.
/// * Scheduled runs of a confidential job on a public repository fail when no readers are named.
/// * Manual runs fall back to the triggering actor.
pub fn resolve_readers(
    job: &Job,
    scheduled: bool,
    private: bool,
    configured: &[String],
    actor: Option<&str>,
) -> Result<Vec<String>, String> {
    if !job.confidential || private {
        return Ok(Vec::new());
    }
    let readers = parse_readers(configured)?;
    if !readers.is_empty() {
        return Ok(readers);
    }
    if scheduled {
        return Err(
            "This job may find problems that not everyone should read. For a scheduled run on a \
             public repository, set `readers` to the GitHub login(s) of who may read them."
                .to_owned(),
        );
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

/// Returns an open pull request from the same repository for `job`, if one exists.
pub fn open_pull_request(
    github: &dyn GitHub,
    repository: &str,
    job: &str,
) -> Result<Option<OpenPull>, String> {
    let path = format!("repos/{repository}/pulls?state=open");
    let pulls = github
        .list(&path, None, OPEN_PULL_PAGES)
        .map_err(|refusal| format!("could not check open pull requests: {}", refusal.message))?;
    for pull in pulls {
        let head_repo = text(&pull["head"]["repo"], "full_name");
        if !head_repo.eq_ignore_ascii_case(repository) {
            continue;
        }
        let branch = text(&pull["head"], "ref");
        if is_job_branch(branch, job) {
            return Ok(Some(OpenPull {
                number: pull["number"].as_u64().unwrap_or_default(),
                url: text(&pull, "html_url").to_owned(),
                branch: branch.to_owned(),
            }));
        }
    }
    Ok(None)
}

/// The parts for this job.
#[cfg(test)]
pub fn select(
    root: &Path,
    name: &str,
    job: &Job,
    selection: &Selection,
) -> Result<Vec<Part>, String> {
    select_with_left(root, name, job, selection).map(|(selected, _)| selected)
}

/// The parts for this job, together with those left over from the previous merged run.
fn select_with_left(
    root: &Path,
    name: &str,
    job: &Job,
    selection: &Selection,
) -> Result<(Vec<Part>, BTreeSet<String>), String> {
    let all = parts(root, job)?;
    match selection {
        Selection::All => Ok((all, BTreeSet::new())),
        Selection::Named(names) => {
            if let Some(unknown) = names
                .iter()
                .find(|name| !all.iter().any(|part| part.name == **name))
            {
                return Err(format!("the job has no part `{unknown}`"));
            }
            Ok((
                all.into_iter()
                    .filter(|part| names.contains(&part.name))
                    .collect(),
                BTreeSet::new(),
            ))
        }
        Selection::Changed => {
            let Some(last) = last_run(root, name)? else {
                return Ok((all, BTreeSet::new()));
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
            let selected = all
                .iter()
                .filter(|part| {
                    changed.contains(part.name.as_str()) || last.left.contains(&part.name)
                })
                .cloned()
                .collect();
            Ok((selected, last.left))
        }
    }
}

struct LastRun {
    base: String,
    left: BTreeSet<String>,
}

/// What the job's newest commits in this history say about their run.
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
    let values = |key: &str| {
        message
            .lines()
            .filter_map(|line| line.trim().strip_prefix(key))
            .map(|value| value.trim().to_owned())
            .collect::<Vec<_>>()
    };
    let Some(base) = values(BASE).pop() else {
        return Ok(None);
    };
    // A history that was rewritten since does not have it.
    if git(root, &["merge-base", "--is-ancestor", &base, "HEAD"]).is_err() {
        return Ok(None);
    }
    Ok(Some(LastRun {
        base,
        left: values(LEFT).into_iter().collect(),
    }))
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
    fn security_job_requires_named_reader_on_public_schedule() {
        let root = repository();
        let job = Job::load(root.path(), "security").expect("job");
        assert!(job.confidential);
        let github = crate::reply::fake::Fake::default();

        // Scheduled on a public repository without a named reader must fail before agents start.
        let no_readers = scheduled_request(root.path(), "security", &job, &[]);
        let error = plan(&no_readers, Some(&github)).expect_err("must require readers");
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

        // Scheduled on a private repository does not require named readers.
        let mut private_req = scheduled_request(root.path(), "security", &job, &[]);
        private_req.private = true;
        match plan(&private_req, Some(&github)).expect("plan") {
            PlanOutcome::Run { readers, .. } => assert_eq!(readers, Vec::<String>::new()),
            PlanOutcome::Skip { reason } => panic!("unexpected skip: {reason}"),
        }

        // Manual run on a public repository without named readers falls back to the actor.
        let mut manual_req = scheduled_request(root.path(), "security", &job, &[]);
        manual_req.scheduled = false;
        manual_req.actor = Some("starter");
        match plan(&manual_req, None).expect("plan") {
            PlanOutcome::Run { readers, .. } => assert_eq!(readers, ["starter"]),
            PlanOutcome::Skip { reason } => panic!("unexpected skip: {reason}"),
        }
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
}
