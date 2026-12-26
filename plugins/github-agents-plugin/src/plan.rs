//! Selecting the parts of a repository and spreading them over runners.
use crate::{
    git::{git, output},
    job::{self, Job, Part},
};
use serde::Deserialize;
use std::{collections::BTreeSet, path::Path};

/// Marks the commits of a job, so that the next run knows what happened since.
pub const JOB: &str = "Agent-Job:";
/// The commit whose content the agents of a run looked at.
pub const BASE: &str = "Agent-Base:";
/// A part that the next run has to take again: left, failed or not finished in time.
pub const LEFT: &str = "Agent-Left:";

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

/// The parts for this job.
pub fn select(
    root: &Path,
    name: &str,
    job: &Job,
    selection: &Selection,
) -> Result<Vec<Part>, String> {
    let all = parts(root, job)?;
    match selection {
        Selection::All => Ok(all),
        Selection::Named(names) => {
            if let Some(unknown) = names
                .iter()
                .find(|name| !all.iter().any(|part| part.name == **name))
            {
                return Err(format!("the job has no part `{unknown}`"));
            }
            Ok(all
                .into_iter()
                .filter(|part| names.contains(&part.name))
                .collect())
        }
        Selection::Changed => {
            let Some(last) = last_run(root, name)? else {
                return Ok(all);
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
            Ok(all
                .iter()
                .filter(|part| {
                    changed.contains(part.name.as_str()) || last.left.contains(&part.name)
                })
                .cloned()
                .collect())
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
}
