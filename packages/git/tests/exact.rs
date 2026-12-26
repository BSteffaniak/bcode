//! Operations act on exactly what was asked and never wait for an editor. Every test runs on
//! real temporary repositories.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use bcode_git::models::{HeadState, RebaseAction, RebaseTodoItem, RepoOperation};
use bcode_git::{CommandLog, CommitOptions, GitError, LogQuery, Repository};
use tempfile::TempDir;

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
            &["config", "tag.gpgsign", "false"],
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
        std::fs::write(self.dir.path().join(name), content).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap()
    }

    fn commit(&self, name: &str, content: &str, message: &str) -> String {
        self.write(name, content);
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", message]);
        self.repo.rev_parse("HEAD").unwrap()
    }

    fn head(&self) -> HeadState {
        self.repo.head().unwrap()
    }

    fn summaries(&self) -> Vec<String> {
        let log = self.repo.log(&LogQuery::default()).unwrap();
        log.into_iter().map(|commit| commit.summary).collect()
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
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn on(name: &str) -> HeadState {
    HeadState::Branch { name: name.into() }
}

#[test]
fn checkout_never_restores_a_file() {
    let repo = TempRepo::init();
    let first = repo.commit("notes", "old\n", "first");
    repo.git(&["branch", "topic"]);
    repo.git(&["tag", "v1"]);
    repo.write("notes", "unsaved\n");
    for name in ["notes", "HEAD:notes", "HEAD:", "missing", "", "."] {
        repo.repo.checkout(name).unwrap_err();
        assert_eq!(repo.read("notes"), "unsaved\n", "{name}");
        assert_eq!(repo.head(), on("main"), "{name}");
    }
    // Branches and revisions still are checked out, also when a file has the same name.
    repo.git(&["branch", "notes"]);
    for (name, head) in [
        ("notes", on("notes")),
        ("topic", on("topic")),
        ("-", on("notes")),
        ("v1", HeadState::Detached { oid: first.clone() }),
        (&first[..10], HeadState::Detached { oid: first.clone() }),
    ] {
        repo.repo.checkout(name).unwrap();
        assert_eq!(repo.head(), head, "{name}");
        assert_eq!(repo.read("notes"), "unsaved\n", "{name}");
    }
}

#[test]
fn checkout_follows_a_branch_only_a_remote_has() {
    let remote = TempRepo::init();
    remote.commit("a", "1\n", "first");
    remote.git(&["branch", "theirs"]);
    let repo = TempRepo::init();
    repo.commit("b", "1\n", "mine");
    repo.repo
        .add_remote("origin", &remote.dir.path().to_string_lossy())
        .unwrap();
    repo.repo.fetch(None).unwrap();
    repo.repo.checkout("theirs").unwrap();
    assert_eq!(repo.head(), on("theirs"));
    let upstream = repo.git(&["rev-parse", "--abbrev-ref", "@{upstream}"]);
    assert_eq!(upstream.trim(), "origin/theirs");
}

/// Configure editors that note their start and return only once `repo` is gone.
fn endless_editor(repo: &TempRepo) {
    let script = repo.repo.paths().git_dir.join("editor.sh");
    let started = repo.repo.paths().git_dir.join("editor-started");
    let (script, started) = (script.to_string_lossy(), started.to_string_lossy());
    std::fs::write(
        &*script,
        format!("touch '{started}'\nwhile [ -e '{started}' ]; do sleep 0.1; done\n"),
    )
    .unwrap();
    let editor = format!("sh '{script}'");
    repo.git(&["config", "core.editor", &editor]);
    repo.git(&["config", "sequence.editor", &editor]);
}

/// Run `operation`, which must end without an editor.
fn finishes(
    repo: &TempRepo,
    name: &str,
    operation: impl FnOnce(&Repository) -> Result<(), GitError> + Send + 'static,
) -> Result<(), GitError> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let repository = repo.repo.clone();
    std::thread::spawn(move || sender.send(operation(&repository)));
    let result = receiver
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("{name} waits for an editor"));
    let started = repo.repo.paths().git_dir.join("editor-started");
    assert!(!started.exists(), "{name} opened an editor");
    result
}

/// A rebase stopped at a conflict, with a reword and a squash still to come.
fn stopped_rebase() -> TempRepo {
    let repo = TempRepo::init();
    let base = repo.commit("f", "1\n", "base");
    repo.commit("f", "2\n", "dropped");
    let mut todo = vec![
        (RebaseAction::Drop, repo.repo.rev_parse("HEAD").unwrap()),
        (RebaseAction::Pick, repo.commit("f", "3\n", "conflict")),
        (RebaseAction::Reword, repo.commit("g", "1\n", "reworded")),
        (RebaseAction::Squash, repo.commit("h", "1\n", "squashed")),
    ];
    let todo: Vec<RebaseTodoItem> = todo
        .drain(..)
        .map(|(action, oid)| RebaseTodoItem {
            action,
            oid,
            summary: String::new(),
        })
        .collect();
    endless_editor(&repo);
    finishes(&repo, "rebase", move |repo| {
        repo.rebase_interactive(Some(&base), &todo)
    })
    .unwrap_err();
    assert_eq!(repo.repo.operation(), RepoOperation::Rebasing);
    repo
}

#[test]
fn a_stopped_rebase_goes_on_without_an_editor() {
    let repo = stopped_rebase();
    finishes(&repo, "skip", Repository::skip_operation).unwrap();
    assert_eq!(repo.repo.operation(), RepoOperation::None);
    assert_eq!(repo.summaries(), ["reworded", "base"]);

    let repo = stopped_rebase();
    repo.write("f", "3\n");
    repo.git(&["add", "f"]);
    finishes(&repo, "continue", Repository::continue_operation).unwrap();
    assert_eq!(repo.repo.operation(), RepoOperation::None);
    assert_eq!(repo.summaries(), ["reworded", "conflict", "base"]);

    let repo = stopped_rebase();
    finishes(&repo, "abort", Repository::abort_operation).unwrap();
    assert_eq!(repo.summaries()[0], "squashed");
}

#[test]
fn commits_merges_and_reverts_open_no_editor() {
    let repo = TempRepo::init();
    let base = repo.commit("f", "1\n", "base");
    let second = repo.commit("f", "2\n", "second");
    repo.git(&["checkout", "--quiet", "-b", "side", &base]);
    repo.commit("g", "1\n", "side");
    repo.git(&["checkout", "--quiet", "-b", "clash", &base]);
    repo.commit("f", "3\n", "clash");
    repo.git(&["checkout", "--quiet", "main"]);
    endless_editor(&repo);

    let oid = second.clone();
    finishes(&repo, "reword", move |repo| repo.reword(&oid, "renamed")).unwrap();
    let last = repo.commit("h", "1\n", "last");
    let older = repo.repo.rev_parse("HEAD~1").unwrap();
    finishes(&repo, "older reword", move |repo| {
        repo.reword(&older, "again")
    })
    .unwrap();
    assert_ne!(repo.repo.rev_parse("HEAD").unwrap(), last);
    assert_eq!(repo.summaries(), ["last", "again", "base"]);
    for (message, no_edit) in [("amended", false), ("", true)] {
        let options = CommitOptions {
            message: message.into(),
            amend: true,
            allow_empty: true,
            no_edit,
            ..CommitOptions::default()
        };
        finishes(&repo, "amend", move |repo| repo.commit(&options)).unwrap();
        assert_eq!(repo.summaries()[0], "amended");
    }
    finishes(&repo, "merge", |repo| repo.merge("side", false, true)).unwrap();
    assert_eq!(repo.summaries()[0], "Merge branch 'side'");
    finishes(&repo, "revert", |repo| repo.revert(&["HEAD"])).unwrap();
    assert!(repo.summaries()[0].starts_with("Revert"));

    // Conflicts, each resolved and continued, or skipped.
    let resolve = |name: &'static str| {
        repo.write("f", &format!("{name}\n"));
        repo.git(&["add", "f"]);
        finishes(&repo, name, Repository::continue_operation).unwrap();
        assert_eq!(repo.repo.operation(), RepoOperation::None, "{name}");
    };
    finishes(&repo, "merge", |repo| repo.merge("clash", false, false)).unwrap_err();
    resolve("continued merge");
    let renamed = repo.repo.rev_parse(":/^again").unwrap();
    let oid = renamed.clone();
    finishes(&repo, "revert", move |repo| repo.revert(&[&oid])).unwrap_err();
    resolve("continued revert");
    finishes(&repo, "revert", move |repo| repo.revert(&[&renamed])).unwrap_err();
    finishes(&repo, "skipped revert", Repository::skip_operation).unwrap();
    assert_eq!(repo.repo.operation(), RepoOperation::None);
    finishes(&repo, "pick", |repo| repo.cherry_pick(&["clash"])).unwrap_err();
    resolve("continued pick");
}

#[test]
fn a_pull_configured_as_interactive_rebase_opens_no_editor() {
    let remote = TempRepo::init();
    remote.commit("a", "1\n", "first");
    let repo = TempRepo::init();
    let url = remote.dir.path().to_string_lossy().into_owned();
    repo.git(&["remote", "add", "origin", &url]);
    repo.git(&["pull", "--quiet", "origin", "main"]);
    repo.git(&["fetch", "--quiet", "origin"]);
    repo.git(&["branch", "--set-upstream-to=origin/main"]);
    repo.commit("b", "1\n", "mine");
    remote.commit("a", "2\n", "theirs");
    repo.git(&["config", "pull.rebase", "interactive"]);
    endless_editor(&repo);
    finishes(&repo, "pull", |repo| repo.pull(None)).unwrap();
    assert_eq!(repo.summaries(), ["mine", "theirs", "first"]);
}

#[test]
fn tag_messages_arrive_as_typed() {
    let repo = TempRepo::init();
    repo.commit("a", "1\n", "first");
    let messages = [
        "# Release\n\n#12 fixed\n\n\n  indented  \n; note",
        "one line",
        "ended\n",
    ];
    for (index, message) in messages.into_iter().enumerate() {
        let name = format!("v{index}");
        repo.repo.create_tag(&name, "HEAD", Some(message)).unwrap();
        let object = repo.git(&["cat-file", "tag", &name]);
        let (_, stored) = object.split_once("\n\n").unwrap();
        assert_eq!(stored, format!("{}\n", message.trim_end_matches('\n')));
    }
}
