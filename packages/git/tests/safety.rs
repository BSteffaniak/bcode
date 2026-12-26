//! Operations never touch work that was not chosen. Every test runs on real temporary
//! repositories.

use std::path::Path;
use std::process::Command;

use bcode_git::models::{DiffLineKind, RepoOperation, StashEntry, StatusEntryKind};
use bcode_git::{
    CommandLog, ConflictSide, DiffTarget, GitError, LogQuery, Repository, StashOptions,
};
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

    fn stash(&self, name: &str, content: &str) {
        self.write(name, content);
        self.git(&["stash", "push", "--quiet", "-m", content]);
    }

    fn stash_messages(&self) -> Vec<String> {
        self.stashes()
            .into_iter()
            .map(|entry| entry.message)
            .collect()
    }

    fn stashes(&self) -> Vec<StashEntry> {
        self.repo.stashes().unwrap()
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

fn assert_refused(result: Result<(), GitError>, reason: &str) {
    match result {
        Err(GitError::Unsupported(message)) => assert!(message.contains(reason), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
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
fn a_stash_is_chosen_by_its_commit() {
    let repo = TempRepo::init();
    repo.commit("f", "base");
    repo.stash("f", "one");
    repo.stash("f", "two");
    let seen = repo.stashes();
    // Someone else stashes: every selector now names the next entry.
    repo.stash("f", "three");
    let before = repo.stash_messages();
    let listed = |entry: &StashEntry| {
        assert_refused(repo.repo.stash_drop(entry), "list changed");
        assert_refused(repo.repo.stash_apply(entry, true), "list changed");
        assert_refused(repo.repo.stash_apply(entry, false), "list changed");
        assert_refused(repo.repo.stash_rename(entry, "new"), "list changed");
        assert_refused(repo.repo.stash_branch("b", entry), "list changed");
    };
    listed(&seen[0]);
    listed(&seen[1]);
    assert_eq!(repo.stash_messages(), before);
    assert_eq!(repo.read("f"), "base");
    assert_eq!(repo.repo.branches().unwrap().len(), 1);

    // With the current list each operation takes the entry it was given.
    repo.repo.stash_drop(&repo.stashes()[1]).unwrap();
    assert_eq!(repo.stash_messages(), ["On main: three", "On main: one"]);
    // The entry is gone altogether.
    repo.repo.stash_drop(&repo.stashes()[1]).unwrap();
    assert_refused(repo.repo.stash_drop(&seen[1]), "list changed");
    repo.repo.stash_apply(&repo.stashes()[0], true).unwrap();
    assert_eq!(repo.read("f"), "three");
    assert!(repo.stashes().is_empty());
}

#[test]
fn renaming_a_stash_keeps_its_content_wherever_it_is() {
    let repo = TempRepo::init();
    repo.commit("f", "base");
    repo.stash("f", "one");
    repo.stash("f", "two");
    repo.repo
        .stash_rename(&repo.stashes()[0], "top # renamed")
        .unwrap();
    assert_eq!(repo.stash_messages(), ["top # renamed", "On main: one"]);
    repo.repo.stash_rename(&repo.stashes()[1], "low").unwrap();
    assert_eq!(repo.stash_messages(), ["low", "top # renamed"]);
    repo.repo.stash_rename(&repo.stashes()[0], "low").unwrap();
    assert_eq!(repo.stash_messages(), ["low", "top # renamed"]);
    repo.repo.stash_apply(&repo.stashes()[1], true).unwrap();
    assert_eq!(repo.read("f"), "two");
}

#[test]
fn a_stash_becomes_a_branch() {
    let repo = TempRepo::init();
    repo.commit("f", "base");
    repo.stash("f", "one");
    repo.commit("f", "later");
    repo.repo
        .stash_branch("from-stash", &repo.stashes()[0])
        .unwrap();
    assert_eq!(repo.read("f"), "one");
    assert_eq!(repo.repo.head().unwrap().branch(), Some("from-stash"));
    assert!(repo.stashes().is_empty());
}

#[test]
fn a_conflicting_stash_says_so_and_is_kept() {
    let repo = TempRepo::init();
    repo.commit("f", "base\n");
    repo.stash("f", "stashed\n");
    repo.commit("f", "committed\n");
    let applied = repo.repo.command_log().len();
    let error = repo
        .repo
        .stash_apply(&repo.stashes()[0], true)
        .unwrap_err()
        .message();
    assert!(error.contains("CONFLICT (content)"), "{error}");
    assert!(error.contains("kept"), "{error}");
    assert_eq!(repo.repo.command_log().len(), applied + 1, "one attempt");
    assert_eq!(repo.with_code("UU"), ["f"]);
    assert_eq!(repo.stashes().len(), 1);
}

#[test]
fn local_changes_in_the_way_of_a_stash_stay() {
    let repo = TempRepo::init();
    repo.commit("f", "base\n");
    repo.stash("f", "stashed\n");
    repo.write("f", "local\n");
    let error = repo.repo.stash_apply(&repo.stashes()[0], true).unwrap_err();
    assert!(error.message().contains("overwritten"), "{error}");
    assert_eq!(repo.read("f"), "local\n");
    assert_eq!(repo.stashes().len(), 1);
}

#[test]
fn a_stash_whose_staged_state_no_longer_fits_is_applied_but_kept() {
    let repo = TempRepo::init();
    let lines = |second: &str, last: &str| format!("1\n{second}\n3\n4\n5\n6\n7\n8\n{last}\n");
    repo.commit("f", &lines("2", "9"));
    // Staged and then taken back, so only the index has it.
    repo.write("f", &lines("staged", "9"));
    repo.git(&["add", "f"]);
    repo.write("f", &lines("2", "stashed"));
    repo.git(&["stash", "push", "--quiet"]);
    repo.commit("f", &lines("other", "9"));

    assert_refused(
        repo.repo.stash_apply(&repo.stashes()[0], true),
        "the stash is kept",
    );
    assert_eq!(repo.read("f"), lines("other", "stashed"));
    assert_eq!(repo.stashes().len(), 1);
}

#[test]
fn a_stash_shows_the_diff_of_one_path_untracked_included() {
    let repo = TempRepo::init();
    repo.write("[a]", "old\n");
    repo.write("a", "old\n");
    repo.commit_all("old");
    repo.write("[a]", "new\n");
    repo.write("a", "new\n");
    repo.write("new*", "untracked\n");
    repo.git(&["stash", "push", "--quiet", "--include-untracked"]);
    let target = DiffTarget::Stash(repo.stashes()[0].oid.clone());
    let content = |path: &str| -> Vec<String> {
        let files = repo.repo.diff(&target, &[path], 3).unwrap();
        assert_eq!(files.len(), 1, "{path}");
        assert_eq!(files[0].path(), path);
        let lines = files[0].hunks[0].lines.iter();
        lines
            .filter(|line| line.kind == DiffLineKind::Added)
            .map(|line| line.content.clone())
            .collect()
    };
    assert_eq!(content("[a]"), ["new"]);
    assert_eq!(content("new*"), ["untracked"]);
    assert_eq!(repo.repo.diff(&target, &[], 3).unwrap().len(), 3);
    assert_eq!(repo.repo.changed_files(&target).unwrap().len(), 3);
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
