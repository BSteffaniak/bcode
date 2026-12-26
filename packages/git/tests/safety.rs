//! Operations never touch work that was not chosen. Every test runs on real temporary
//! repositories.

use std::path::Path;
use std::process::Command;

use bcode_git::models::{RepoOperation, StatusEntryKind};
use bcode_git::{CommandLog, ConflictSide, DiffTarget, LogQuery, Repository, StashOptions};
use tempfile::TempDir;

/// Names git would read as patterns, magic or options, each with the neighbors it would match.
const NAMES: &[(&str, &[&str])] = &[
    ("app/[id]/page.tsx", &["app/i/page.tsx", "app/d/page.tsx"]),
    ("*.txt", &["a.txt", "sub/b.txt"]),
    ("what?", &["whats"]),
    (":(top)x", &["x"]),
    (":!keep", &["keep", "other"]),
    ("-f", &["f"]),
];

struct TempRepo {
    dir: TempDir,
    repo: Repository,
}

impl TempRepo {
    fn init() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            &["init", "--quiet", "--initial-branch", "main"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
            &["config", "commit.gpgsign", "false"],
            &["config", "core.autocrlf", "false"],
        ] {
            git(dir.path(), args);
        }
        let repo = Repository::discover(dir.path(), CommandLog::default()).unwrap();
        Self { dir, repo }
    }

    fn git(&self, args: &[&str]) -> String {
        git(self.dir.path(), args)
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap()
    }

    fn exists(&self, name: &str) -> bool {
        self.dir.path().join(name).exists()
    }

    fn commit(&self, name: &str, content: &str) -> String {
        self.write(name, content);
        self.commit_all(name)
    }

    fn commit_all(&self, message: &str) -> String {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--allow-empty", "-m", message]);
        self.head()
    }

    fn head(&self) -> String {
        self.repo.rev_parse("HEAD").unwrap()
    }

    fn status(&self) -> Vec<(String, String)> {
        let status = self.repo.status().unwrap();
        status
            .entries
            .iter()
            .map(|entry| (entry.short_code(), entry.path.clone()))
            .collect()
    }

    /// Paths of status entries with `code`.
    fn with_code(&self, code: &str) -> Vec<String> {
        let entries = self.status().into_iter();
        entries
            .filter(|(found, _)| found == code)
            .map(|(_, path)| path)
            .collect()
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn sorted(names: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    names.sort();
    names
}

/// A repository with `name` and `neighbors` committed (as "old") and then changed to "new".
fn changed(name: &str, neighbors: &[&str]) -> TempRepo {
    let repo = TempRepo::init();
    let all = || neighbors.iter().copied().chain([name]);
    for path in all() {
        repo.write(path, "old\n");
    }
    repo.commit_all("old");
    for path in all() {
        repo.write(path, "new\n");
    }
    repo
}

#[test]
fn tracked_paths_are_literal() {
    for (name, neighbors) in NAMES {
        let untouched = |repo: &TempRepo| {
            for neighbor in *neighbors {
                assert_eq!(repo.read(neighbor), "new\n", "{name} hit {neighbor}");
            }
            assert_eq!(repo.with_code(" M"), sorted(neighbors), "{name}");
        };

        let repo = changed(name, neighbors);
        repo.repo.discard(&[name], &[]).unwrap();
        assert_eq!(repo.read(name), "old\n");
        untouched(&repo);

        let repo = changed(name, neighbors);
        repo.repo.discard_unstaged(&[name]).unwrap();
        assert_eq!(repo.read(name), "old\n");
        untouched(&repo);

        let repo = changed(name, neighbors);
        repo.repo.checkout_path("HEAD", name).unwrap();
        assert_eq!(repo.read(name), "old\n");
        untouched(&repo);

        let repo = changed(name, neighbors);
        repo.repo.stage(&[name]).unwrap();
        assert_eq!(repo.with_code("M "), [*name]);
        untouched(&repo);
        repo.repo.stage_all().unwrap();
        repo.repo.unstage(&[name]).unwrap();
        assert_eq!(repo.with_code(" M"), [*name]);
        assert_eq!(repo.with_code("M "), sorted(neighbors));

        let repo = changed(name, neighbors);
        repo.repo
            .stash_push(&StashOptions {
                paths: vec![(*name).to_owned()],
                include_untracked: true,
                ..StashOptions::default()
            })
            .unwrap();
        assert_eq!(repo.read(name), "old\n");
        untouched(&repo);
    }
}

#[test]
fn untracked_paths_are_literal() {
    for (name, neighbors) in NAMES {
        let create = || {
            let repo = TempRepo::init();
            repo.commit("tracked", "");
            for path in neighbors.iter().copied().chain([*name]) {
                repo.write(path, "untracked\n");
            }
            repo
        };
        let repo = create();
        repo.repo.discard(&[], &[name]).unwrap();
        assert!(!repo.exists(name));
        assert_eq!(repo.with_code("??"), sorted(neighbors), "{name}");

        let repo = create();
        repo.repo.intent_to_add(&[name]).unwrap();
        assert_eq!(repo.with_code("??"), sorted(neighbors), "{name}");

        let repo = create();
        repo.repo
            .stash_push(&StashOptions {
                paths: vec![(*name).to_owned()],
                include_untracked: true,
                ..StashOptions::default()
            })
            .unwrap();
        assert!(!repo.exists(name));
        assert_eq!(repo.with_code("??"), sorted(neighbors), "{name}");
    }
}

#[test]
fn paths_are_literal_before_the_first_commit() {
    for (name, neighbors) in NAMES {
        let repo = TempRepo::init();
        for path in neighbors.iter().copied().chain([*name]) {
            repo.write(path, "staged\n");
        }
        repo.repo.stage_all().unwrap();
        repo.repo.unstage(&[name]).unwrap();
        assert_eq!(repo.with_code("??"), [*name]);
        assert_eq!(repo.with_code("A "), sorted(neighbors));
        repo.repo.stage(&[name]).unwrap();
        repo.repo.discard(&[name], &[]).unwrap();
        assert_eq!(repo.with_code("A "), sorted(neighbors));
    }
}

#[test]
fn a_conflict_is_resolved_for_the_chosen_path_only() {
    for (name, neighbors) in NAMES {
        for (side, expected) in [
            (ConflictSide::Ours, "ours\n"),
            (ConflictSide::Theirs, "theirs\n"),
        ] {
            let repo = TempRepo::init();
            let write = |content: &str| {
                for path in neighbors.iter().copied().chain([*name]) {
                    repo.write(path, content);
                }
                repo.commit_all(content);
            };
            write("base\n");
            repo.git(&["checkout", "--quiet", "-b", "side"]);
            write("theirs\n");
            repo.git(&["checkout", "--quiet", "main"]);
            write("ours\n");
            repo.repo.merge("side", false, false).unwrap_err();

            repo.repo.resolve_conflict(name, side).unwrap();
            assert_eq!(repo.read(name), expected);
            assert_eq!(repo.with_code("UU"), sorted(neighbors), "{name}");
            for neighbor in *neighbors {
                assert!(repo.read(neighbor).contains("<<<<<<<"), "{name}");
            }
        }
    }
}

#[test]
fn diffs_and_history_show_the_chosen_path_only() {
    for (name, neighbors) in NAMES {
        let repo = changed(name, neighbors);
        let paths = |target: &DiffTarget| -> Vec<String> {
            let files = repo.repo.diff(target, &[name], 3).unwrap();
            files.iter().map(|file| file.path().to_owned()).collect()
        };
        assert_eq!(paths(&DiffTarget::Unstaged), [*name]);
        repo.repo.stage_all().unwrap();
        assert_eq!(paths(&DiffTarget::Staged), [*name]);
        let oid = repo.commit_all("new");
        assert_eq!(paths(&DiffTarget::Commit(oid)), [*name]);

        repo.write(neighbors[0], "newer\n");
        repo.commit_all("a neighbor");
        let query = LogQuery {
            path: Some((*name).to_owned()),
            ..LogQuery::default()
        };
        assert_eq!(repo.repo.log(&query).unwrap().len(), 2, "{name}");
    }
}

#[test]
fn a_merge_conflict_shows_its_hunks() {
    let repo = TempRepo::init();
    repo.commit("my notes.sql", "-- base\nsame\n");
    repo.git(&["checkout", "--quiet", "-b", "side"]);
    repo.commit("my notes.sql", "-- theirs\nsame\n");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.commit("my notes.sql", "-- ours\nsame\n");
    repo.repo.merge("side", false, false).unwrap_err();
    let status = repo.repo.status().unwrap();
    assert!(matches!(
        status.entries[0].kind,
        StatusEntryKind::Unmerged(_)
    ));
    let diff = |paths: &[&str]| repo.repo.diff(&DiffTarget::Unstaged, paths, 3).unwrap();
    let file = diff(&["my notes.sql"]).remove(0);
    assert_eq!(file.path(), "my notes.sql");
    let lines: Vec<&str> = file.hunks[0]
        .lines
        .iter()
        .map(|line| line.content.as_str())
        .collect();
    assert_eq!(
        lines,
        [
            "<<<<<<< HEAD",
            "-- ours",
            "=======",
            "-- theirs",
            ">>>>>>> side",
            "same"
        ]
    );
    let all = bcode_git::patch::hunk_selection(&file, 0);
    repo.repo.stage_lines(&file, &all).unwrap_err();

    // Resolved to neither side, the lines both had are removed: `--- …`, like a file name.
    repo.write("my notes.sql", "same\n");
    let file = diff(&[]).remove(0);
    assert_eq!(file.path(), "my notes.sql");
    assert_eq!(file.old_path.as_deref(), Some("my notes.sql"));
}

#[test]
fn a_worktree_shows_its_own_bisect_only() {
    let repo = TempRepo::init();
    let good = repo.commit("a", "");
    repo.commit("b", "");
    repo.commit("c", "");
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("linked");
    repo.repo.add_worktree(&path, "linked", true, None).unwrap();
    let linked = Repository::discover(&path, CommandLog::default()).unwrap();
    repo.repo.bisect_start("HEAD", &good).unwrap();
    assert_eq!(repo.repo.operation(), RepoOperation::Bisecting);
    assert_eq!(linked.operation(), RepoOperation::None);
    repo.repo.bisect_reset().unwrap();
    linked.bisect_start("HEAD", &good).unwrap();
    assert_eq!(linked.operation(), RepoOperation::Bisecting);
    assert_eq!(repo.repo.operation(), RepoOperation::None);
}
