//! Turning reports into commits and a pull request.
use crate::{
    git::{git, output, run},
    job::{Job, Part},
    plan::{BASE, JOB, LEFT},
    work::{Report, State},
};
use std::{collections::BTreeSet, fmt::Write as _, path::Path};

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

/// Adds the parts that no report tells of, because their runner ended early.
pub fn add_missing(reports: &mut Vec<Report>, planned: &[Vec<Part>]) {
    for part in planned.iter().flatten() {
        if !reports.iter().any(|report| report.part == *part) {
            reports.push(Report {
                part: part.clone(),
                state: State::Left,
                note: "Its runner ended early.".to_owned(),
                elsewhere: Vec::new(),
                cost: 0.0,
                patch: String::new(),
                unfinished: false,
            });
        }
    }
}

/// Commits each part's changes and returns their number. A part whose changes do not apply becomes
/// a failed one. The commits tell the next run what this one covered, unless a user `picked` its
/// parts. The pull request needs the same words, which are returned too, because it may be all
/// that is left of the commits once it is merged.
pub fn commit(
    root: &Path,
    name: &str,
    job: &Job,
    reports: &mut [Report],
    picked: bool,
) -> Result<(usize, String), String> {
    let base = git(root, &["rev-parse", "HEAD"])?.trim().to_owned();
    let changed: Vec<_> = (0..reports.len())
        .filter(|index| reports[*index].state == State::Changed)
        .collect();
    let left: String = reports
        .iter()
        .filter(|report| report.unfinished || matches!(report.state, State::Left | State::Failed))
        .fold(String::new(), |mut text, report| {
            let _ = writeln!(text, "{LEFT} {}", report.part.name);
            text
        });
    let record = if picked {
        format!("{JOB} {name}\n")
    } else {
        format!("{JOB} {name}\n{BASE} {base}\n{left}")
    };
    let mut commits = 0;
    for index in changed {
        let report = &mut reports[index];
        let applied = run(root, "git", &["apply", "--index", "-"], Some(&report.patch));
        if let Err(error) = applied {
            report.state = State::Failed;
            report.note = error;
            continue;
        }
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
        commits += 1;
    }
    Ok((commits, record))
}

/// What a run did, for its summary and the pull request.
pub fn describe(reports: &[Report], verified: Option<bool>) -> String {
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
        count(State::Left),
    );
    match verified {
        Some(true) => text.push_str("\nThe whole repository was checked with these changes.\n"),
        Some(false) => text.push_str(
            "\n**The check of the whole repository failed with these changes.** See the run.\n",
        ),
        None => {}
    }
    let sections = [
        (State::Changed, "Changed"),
        (State::Failed, "Failed"),
        (State::Left, "Left for the next run"),
    ];
    for (state, title) in sections {
        if count(state) == 0 {
            continue;
        }
        let _ = write!(text, "\n### {title}\n\n");
        for report in reports.iter().filter(|report| report.state == state) {
            // GitHub refuses descriptions beyond 65,536 characters.
            if text.len() > 50_000 {
                text.push_str("* and more\n");
                break;
            }
            let _ = writeln!(text, "* `{}`: {}", report.part.name, plain(&report.note));
        }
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

/// An agent's words on one line, which notify nobody.
fn plain(note: &str) -> String {
    let words = note.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut text: String = words.chars().take(600).collect();
    if text.len() < words.len() {
        text.push('…');
    }
    text.replace('@', "@\u{200b}").replace("<!--", "&lt;!--")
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

/// Runs the job's check of the whole repository.
pub fn verify(root: &Path, command: &str) -> Result<bool, String> {
    std::process::Command::new("bash")
        .args(["-c", command])
        .current_dir(root)
        .status()
        .map(|status| status.success())
        .map_err(|error| error.to_string())
}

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
