//! Operations act on exactly what was asked and never wait for an editor. Every test runs on
//! real temporary repositories.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use bcode_git::models::{
    DiffFile, DiffLineId, DiffLineKind, HeadState, RebaseAction, RebaseTodoItem, RepoOperation,
};
use bcode_git::patch::hunk_selection;
use bcode_git::{
    CommandLog, CommitOptions, DiffTarget, GitError, LogQuery, PushOptions, Repository,
};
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

    /// The diff of `f` without context.
    fn diff(&self, target: &DiffTarget) -> DiffFile {
        self.repo.diff(target, &["f"], 0).unwrap().remove(0)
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
fn a_branch_that_shares_its_name_with_a_tag_stays_a_branch() {
    let repo = TempRepo::init();
    repo.commit("f", "1\n", "one");
    repo.git(&["tag", "x"]);
    repo.git(&["checkout", "--quiet", "-b", "x"]);
    let tip = repo.commit("f", "2\n", "two");
    assert_eq!(repo.head(), on("x"));
    repo.git(&["checkout", "--quiet", "main"]);
    let find = || {
        let branches = repo.repo.branches().unwrap();
        branches.into_iter().find(|branch| branch.oid == tip)
    };
    let branch = find().unwrap();
    assert_eq!(branch.name, "x");
    // As a revision, the name alone means the tag.
    assert_eq!(repo.repo.rev_parse(&branch.revision).unwrap(), tip);
    repo.repo.checkout(&branch.name).unwrap();
    assert_eq!(repo.head(), on("x"));
    repo.git(&["checkout", "--quiet", "main"]);
    repo.repo.merge(&branch.revision, false, false).unwrap();
    assert_eq!(repo.repo.rev_parse("HEAD").unwrap(), tip);
    assert!(repo.repo.merged_branches().unwrap().contains("x"));
    repo.repo.delete_branch(&branch.name, false).unwrap();
    assert_eq!(find().unwrap().name, "main");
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
fn a_continued_merge_leaves_out_the_comments_of_git() {
    let repo = TempRepo::init();
    let base = repo.commit("f", "1\n", "base");
    repo.commit("f", "2\n", "ours");
    repo.git(&["checkout", "--quiet", "-b", "side", &base]);
    repo.commit("f", "3\n", "theirs");
    repo.git(&["checkout", "--quiet", "main"]);
    endless_editor(&repo);
    finishes(&repo, "merge", |repo| repo.merge("side", false, false)).unwrap_err();
    repo.repo.continue_operation().unwrap_err();
    repo.write("f", "4\n");
    repo.git(&["add", "f"]);
    finishes(&repo, "continue", Repository::continue_operation).unwrap();
    assert_eq!(repo.repo.operation(), RepoOperation::None);
    let message = repo.git(&["log", "-1", "--format=%B"]);
    assert_eq!(message.trim_end(), "Merge branch 'side'");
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
fn history_that_cannot_be_read_is_an_error() {
    let repo = TempRepo::init();
    let log = |revision: Option<&str>| {
        repo.repo.log(&LogQuery {
            revision: revision.map(str::to_owned),
            ..LogQuery::default()
        })
    };
    // Before the first commit there is no history, which is no error.
    assert!(log(None).unwrap().is_empty());
    assert!(log(Some("HEAD")).unwrap().is_empty());
    let first = repo.commit("a", "1\n", "first");
    assert_eq!(log(Some("HEAD")).unwrap().len(), 1);
    let error = log(Some("gone")).unwrap_err().message();
    assert!(error.contains("bad revision 'gone'"), "{error}");
    // The branch exists, but not what it names.
    let reference = repo.repo.paths().git_dir.join("refs/heads/main");
    std::fs::write(&reference, "garbage\n").unwrap();
    let error = log(None).unwrap_err().message();
    assert!(error.contains("broken"), "{error}");
    std::fs::write(&reference, first.replace(|_: char| true, "1") + "\n").unwrap();
    log(None).unwrap_err();
}

#[test]
fn a_lightweight_tag_needs_no_message_where_tags_are_signed() {
    let repo = TempRepo::init();
    let oid = repo.commit("f", "1\n", "one");
    repo.git(&["config", "tag.gpgsign", "true"]);
    repo.repo.create_tag("light", "HEAD", None).unwrap();
    let tag = repo.repo.tags().unwrap().remove(0);
    assert_eq!((tag.annotated, tag.target), (false, oid));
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

/// `lines` with only the selected lines of `file` changed, by the line numbers of the diff.
/// Forward `lines` is the old side, in `reverse` the new one.
fn changed(
    lines: &str,
    file: &DiffFile,
    selection: &BTreeSet<DiffLineId>,
    reverse: bool,
) -> String {
    let lines: Vec<&str> = lines.lines().collect();
    let mut output: Vec<&str> = Vec::new();
    let mut next = 0;
    for (hunk_index, hunk) in file.hunks.iter().enumerate() {
        let (start, count) = if reverse {
            (hunk.new_start, hunk.new_count)
        } else {
            (hunk.old_start, hunk.old_count)
        };
        // An empty range names the line before it.
        let start = start as usize - usize::from(count > 0);
        output.extend(&lines[next..start]);
        next = start + count as usize;
        for (line_index, line) in hunk.lines.iter().enumerate() {
            let selected = selection.contains(&DiffLineId {
                hunk: hunk_index,
                line: line_index,
            });
            let present = match line.kind {
                DiffLineKind::Context => true,
                DiffLineKind::Added => selected != reverse,
                DiffLineKind::Removed => selected == reverse,
            };
            if present {
                output.push(&line.content);
            }
        }
    }
    output.extend(&lines[next..]);
    output.iter().map(|line| format!("{line}\n")).collect()
}

/// Every hunk alone, every changed line alone, and every two hunks.
fn selections(file: &DiffFile) -> Vec<BTreeSet<DiffLineId>> {
    let hunks: Vec<_> = (0..file.hunks.len())
        .map(|hunk| hunk_selection(file, hunk))
        .collect();
    let lines = hunks.iter().flatten().map(|line| BTreeSet::from([*line]));
    let pairs = hunks.iter().enumerate().flat_map(|(index, first)| {
        let later = hunks[index + 1..].iter();
        later.map(move |second| first.union(second).copied().collect())
    });
    hunks.iter().cloned().chain(lines).chain(pairs).collect()
}

#[test]
fn hunks_without_context_change_their_own_lines_only() {
    // Lines written as single letters. Each change leaves the same lines elsewhere.
    let cases = [
        ("a a a a a a a a", "a a b a a a a b a a"),
        ("x y x y x y x y x y", "x y x x y x y y x y"),
        ("a b a b a b a b", "a b c b a a b a c"),
        ("a b a b a b", "n a b a n b a b n"),
        ("a b c a b c a b c", "b c a b c n n a b"),
        ("a b", "c d e"),
    ];
    let text = |letters: &str| letters.replace(' ', "\n") + "\n";
    for joined in ["0", "1"] {
        for (old, new) in cases {
            let (old, new) = (text(old), text(new));
            let repo = TempRepo::init();
            // Joins hunks that are close, with the lines between them as context.
            repo.git(&["config", "diff.interHunkContext", joined]);
            repo.commit("f", &old, "old");
            repo.write("f", &new);
            let index = || repo.git(&["show", ":f"]);

            let unstaged = repo.diff(&DiffTarget::Unstaged);
            for selection in selections(&unstaged) {
                repo.repo.stage_lines(&unstaged, &selection).unwrap();
                let expected = changed(&old, &unstaged, &selection, false);
                assert_eq!(index(), expected, "stage {selection:?} of {old:?} {new:?}");
                assert_eq!(repo.read("f"), new);
                repo.git(&["reset", "--quiet"]);

                repo.repo.discard_lines(&unstaged, &selection).unwrap();
                let expected = changed(&new, &unstaged, &selection, true);
                assert_eq!(
                    repo.read("f"),
                    expected,
                    "discard {selection:?} of {old:?} {new:?}"
                );
                assert_eq!(index(), old);
                repo.write("f", &new);
            }

            repo.git(&["add", "f"]);
            let staged = repo.diff(&DiffTarget::Staged);
            for selection in selections(&staged) {
                repo.repo.unstage_lines(&staged, &selection).unwrap();
                let expected = changed(&new, &staged, &selection, true);
                assert_eq!(
                    index(),
                    expected,
                    "unstage {selection:?} of {old:?} {new:?}"
                );
                repo.git(&["add", "f"]);
            }
        }
    }
}

#[test]
fn lines_are_staged_as_the_file_has_them() {
    let repo = TempRepo::init();
    repo.write(".gitattributes", "f diff=upper\n");
    repo.commit("f", "first\n", "one");
    repo.git(&["config", "diff.upper.textconv", "tr a-z A-Z <"]);
    repo.write("f", "second\n");
    for context in [0, 3] {
        let file = repo
            .repo
            .diff(&DiffTarget::Unstaged, &["f"], context)
            .unwrap()
            .remove(0);
        repo.repo
            .stage_lines(&file, &hunk_selection(&file, 0))
            .unwrap();
        assert_eq!(repo.git(&["show", ":f"]), "second\n");
        let file = repo
            .repo
            .diff(&DiffTarget::Staged, &["f"], context)
            .unwrap()
            .remove(0);
        repo.repo
            .unstage_lines(&file, &hunk_selection(&file, 0))
            .unwrap();
        assert_eq!(repo.git(&["show", ":f"]), "first\n");
    }
    // A commit is shown converted, but patches are made from what it holds.
    let commit = DiffTarget::Commit(repo.commit("f", "second\n", "two"));
    let added = |files: Vec<DiffFile>| files[0].hunks[0].lines[1].content.clone();
    let shown = repo.repo.diff(&commit, &["f"], 3).unwrap();
    assert_eq!(added(shown).trim_end(), "SECOND");
    let stored = repo.repo.diff_for_patch(&commit, &["f"], 3).unwrap();
    assert_eq!(added(stored).trim_end(), "second");
}

#[test]
fn hunks_without_context_keep_line_endings() {
    let repo = TempRepo::init();
    repo.commit("f", "a\r\nb\r\na\r\nb", "old");
    repo.write("f", "a\r\nb\r\nn\r\na\r\nc");
    let file = repo.diff(&DiffTarget::Unstaged);
    assert_eq!(file.hunks.len(), 2);
    repo.repo
        .stage_lines(&file, &hunk_selection(&file, 1))
        .unwrap();
    assert_eq!(repo.git(&["show", ":f"]), "a\r\nb\r\na\r\nc");
    let file = repo.diff(&DiffTarget::Unstaged);
    repo.repo
        .discard_lines(&file, &hunk_selection(&file, 0))
        .unwrap();
    assert_eq!(repo.read("f"), "a\r\nb\r\na\r\nc");
}

#[test]
fn a_hunk_without_context_is_refused_once_the_file_changed() {
    let repo = TempRepo::init();
    repo.commit("f", "a\nb\na\nb\n", "old");
    repo.write("f", "a\nb\nb\n");
    let file = repo.diff(&DiffTarget::Unstaged);
    let all = hunk_selection(&file, 0);
    // The same lines exist, but no longer where the diff saw them.
    let moved = "n\nn\na\nb\nb\n";
    repo.write("f", moved);
    for result in [
        repo.repo.discard_lines(&file, &all),
        repo.repo.stage_lines(&file, &all),
    ] {
        let error = result.unwrap_err().message();
        assert!(error.contains("f changed since"), "{error}");
    }
    assert_eq!(repo.read("f"), moved);
    assert_eq!(repo.git(&["show", ":f"]), "a\nb\na\nb\n");
}

/// Add a remote whose name starts with that of another. Newer versions of git refuse to, but
/// older ones and edited configurations have them.
fn nested_remote(repo: &TempRepo, name: &str, url: &str) {
    let fetch = format!("+refs/heads/*:refs/remotes/{name}/*");
    repo.git(&["config", &format!("remote.{name}.url"), url]);
    repo.git(&["config", &format!("remote.{name}.fetch"), &fetch]);
}

#[test]
fn an_upstream_is_read_from_the_configuration_when_two_remotes_fit() {
    let parent = tempfile::tempdir().unwrap();
    let repo = TempRepo::init();
    repo.commit("f", "1\n", "one");
    for name in ["team", "team/fork"] {
        let url = parent
            .path()
            .join(format!("{}.git", name.replace('/', "-")));
        let url = url.to_str().unwrap();
        git(parent.path(), &["init", "--quiet", "--bare", url]);
        nested_remote(&repo, name, url);
    }
    // `team/fork/x` can be `fork/x` of `team` or `x` of `team/fork`.
    repo.git(&["push", "--quiet", "team/fork", "main:x"]);
    repo.git(&["update-ref", "-d", "refs/remotes/team/fork/x"]);
    repo.git(&["push", "--quiet", "team", "main:fork/x"]);
    repo.git(&["config", "branch.main.remote", "team"]);
    repo.git(&["config", "branch.main.merge", "refs/heads/fork/x"]);
    // A tag of the same name is neither fetched nor deleted instead.
    repo.git(&["push", "--quiet", "team", "HEAD:refs/tags/fork/x"]);
    let old = repo.repo.rev_parse("HEAD").unwrap();
    let tip = repo.commit("f", "2\n", "two");
    repo.git(&["push", "--quiet", "team", "main:refs/heads/fork/x"]);
    repo.git(&["reset", "--quiet", "--hard", &old]);

    let branch = repo.repo.branches().unwrap().remove(0);
    let Some(upstream) = &branch.upstream_branch else {
        panic!("no upstream: {branch:?}");
    };
    assert_eq!(
        (upstream.remote.as_str(), upstream.name.as_str()),
        ("team", "fork/x")
    );
    repo.repo.fast_forward(&branch).unwrap();
    assert_eq!(repo.repo.rev_parse("HEAD").unwrap(), tip);
    repo.repo
        .delete_remote_branch(&upstream.remote, &upstream.name)
        .unwrap();
    let left = |remote: &str| repo.git(&["ls-remote", remote]);
    assert_eq!(left("team"), format!("{old}\trefs/tags/fork/x\n"));
    assert!(left("team/fork").contains("refs/heads/x"));

    // Only a branch of a remote can be deleted there.
    repo.git(&["branch", "base"]);
    repo.git(&["branch", "--quiet", "--set-upstream-to=base", "main"]);
    let branches = repo.repo.branches().unwrap();
    let main = branches.iter().find(|branch| branch.is_head).unwrap();
    assert_eq!(main.upstream.as_deref(), Some("base"));
    assert_eq!(main.upstream_branch, None);
}

#[test]
fn remotes_may_have_spaces_in_addresses_and_slashes_in_names() {
    let parent = tempfile::tempdir().unwrap();
    let repo = TempRepo::init();
    repo.commit("f", "1\n", "one");
    // One name starts with the other.
    for name in ["team", "team/fork"] {
        let url = parent.path().join(format!("my {name}  (copy).git"));
        let url = url.to_str().unwrap();
        git(parent.path(), &["init", "--quiet", "--bare", url]);
        if name == "team" {
            repo.repo.add_remote(name, url).unwrap();
        } else {
            nested_remote(&repo, name, url);
        }
        repo.repo
            .push(&PushOptions {
                remote: Some(name.into()),
                refspec: Some("main:feature/x".into()),
                ..PushOptions::default()
            })
            .unwrap();
        let remotes = repo.repo.remotes().unwrap();
        let remote = remotes.iter().find(|remote| remote.name == name).unwrap();
        assert_eq!(remote.fetch_url.as_deref(), Some(url));
        assert_eq!(remote.push_url.as_deref(), Some(url));
        repo.git(&["remote", "set-head", name, "feature/x"]);
    }
    assert_eq!(repo.repo.remotes().unwrap().len(), 2);
    let branches = repo.repo.remote_branches().unwrap();
    let names: Vec<_> = branches
        .iter()
        .map(|branch| (branch.remote.as_str(), branch.name.as_str()))
        .collect();
    assert_eq!(names, [("team", "feature/x"), ("team/fork", "feature/x")]);

    // Check out, fast-forward and delete a branch of the remote with a slash. Git itself refuses
    // to track one while another remote's branches could have the same name.
    repo.repo.remove_remote("team").unwrap();
    repo.repo.fetch(Some("team/fork")).unwrap();
    repo.repo.checkout_remote_branch(&branches[1]).unwrap();
    repo.commit("f", "2\n", "two");
    repo.git(&["push", "--quiet", "team/fork", "HEAD:feature/x"]);
    let tip = repo.repo.rev_parse("HEAD").unwrap();
    repo.git(&["reset", "--quiet", "--hard", "HEAD~1"]);
    let branch = repo.repo.branches().unwrap();
    let branch = branch.iter().find(|branch| branch.is_head).unwrap();
    assert_eq!(branch.upstream.as_deref(), Some("team/fork/feature/x"));
    repo.repo.fast_forward(branch).unwrap();
    assert_eq!(repo.repo.rev_parse("HEAD").unwrap(), tip);
    repo.repo
        .delete_remote_branch(&branches[1].remote, &branches[1].name)
        .unwrap();
    assert!(repo.repo.remote_branches().unwrap().is_empty());
}
