//! Following comments through real Git histories.

use super::super::ReviewData;
use crate::document::DocAnchor;
use crate::testing::fixture::GitFixture;
use bcode_code_review_models::{
    DraftAnchor, ReviewCommentsFollowRequest, ReviewContentPinRequest, ReviewFollowComment,
    ReviewFollowOutcome, ReviewFollowedComment, ReviewLineKind, ReviewPinnedLine, RevisionRef,
};
use std::fmt::Write as _;
use std::time::Instant;

struct Repo {
    git: GitFixture,
    data: ReviewData,
}

/// `count` lines that are all different.
fn text(count: usize) -> Vec<String> {
    (1..=count)
        .map(|line| format!("let value_{line} = {line};"))
        .collect()
}

impl Repo {
    fn new() -> Self {
        let git = GitFixture::empty();
        git.run(&["config", "user.name", "t"]);
        git.run(&["config", "user.email", "t@example.com"]);
        Self {
            git,
            data: ReviewData::default(),
        }
    }

    fn write(&self, path: &str, lines: &[String]) {
        std::fs::write(self.git.root().join(path), lines.join("\n") + "\n").expect("write");
    }

    /// Commit `lines` as the whole of `path`.
    fn commit(&self, path: &str, lines: &[String]) -> String {
        self.write(path, lines);
        self.commit_all()
    }

    fn commit_all(&self) -> String {
        self.git.run(&["add", "-A"]);
        self.git
            .run(&["commit", "-q", "--allow-empty", "-m", "change"]);
        self.oid("HEAD")
    }

    fn oid(&self, rev: &str) -> String {
        self.git.git(&["rev-parse", rev]).trim().to_owned()
    }

    /// A comment on new-side lines `start..=end` of `path` at `commit`.
    fn on_new(&self, path: &str, commit: &str, start: u32, end: u32) -> DraftAnchor {
        DraftAnchor {
            kind: bcode_code_review_models::ReviewAnchorKind::Range,
            file_path: path.to_owned(),
            new_start: Some(start),
            new_end: Some(end),
            new_line: Some(end),
            line_kind: ReviewLineKind::Added,
            head_oid: Some(commit.to_owned()),
            blob_oid: Some(self.oid(&format!("{commit}:{path}"))),
            ..DocAnchor::review().to_draft_anchor()
        }
    }

    /// A comment on removed lines `start..=end` of `path` at base `commit`.
    fn on_old(&self, path: &str, commit: &str, start: u32, end: u32) -> DraftAnchor {
        DraftAnchor {
            new_start: None,
            new_end: None,
            new_line: None,
            old_start: Some(start),
            old_end: Some(end),
            old_line: Some(end),
            line_kind: ReviewLineKind::Removed,
            ..self.on_new(path, commit, start, end)
        }
    }

    fn follow_all(
        &self,
        anchors: &[&DraftAnchor],
        base: &RevisionRef,
        head: &RevisionRef,
    ) -> Vec<ReviewFollowedComment> {
        self.data
            .comments_follow(&ReviewCommentsFollowRequest {
                repo_path: self.git.root().display().to_string(),
                comments: anchors
                    .iter()
                    .map(|anchor| ReviewFollowComment {
                        anchor: (*anchor).clone(),
                        base: base.clone(),
                        head: head.clone(),
                        path: None,
                        old_path: None,
                    })
                    .collect(),
            })
            .expect("follow")
            .comments
    }

    fn follow(&self, anchor: &DraftAnchor, base: &str, head: &str) -> ReviewFollowedComment {
        let commit = |oid: &str| RevisionRef::Commit { oid: self.oid(oid) };
        self.follow_all(&[anchor], &commit(base), &commit(head))
            .remove(0)
    }
}

fn new_place(answer: &ReviewFollowedComment) -> (ReviewFollowOutcome, Option<(u32, u32)>) {
    (answer.outcome, answer.new_start.zip(answer.new_end))
}

fn old_place(answer: &ReviewFollowedComment) -> (ReviewFollowOutcome, Option<(u32, u32)>) {
    (answer.outcome, answer.old_start.zip(answer.old_end))
}

fn original(answer: &ReviewFollowedComment) -> Vec<&str> {
    answer
        .original
        .iter()
        .map(|line| line.text.as_str())
        .collect()
}

const FOUND: ReviewFollowOutcome = ReviewFollowOutcome::Found;
const CHANGED: ReviewFollowOutcome = ReviewFollowOutcome::Changed;
const UNCLEAR: ReviewFollowOutcome = ReviewFollowOutcome::Unclear;

#[test]
fn lines_inserted_or_deleted_above_move_the_comment() {
    let repo = Repo::new();
    let first = repo.commit("a.rs", &text(30));
    let anchor = repo.on_new("a.rs", &first, 10, 12);

    let mut lines = text(30);
    lines.splice(0..0, ["one".to_owned(), "two".to_owned()]);
    repo.commit("a.rs", &lines);
    assert_eq!(
        new_place(&repo.follow(&anchor, &first, "HEAD")),
        (FOUND, Some((12, 14)))
    );

    lines.drain(0..6);
    repo.commit("a.rs", &lines);
    // Both changes together: the original content is compared, not the version between.
    assert_eq!(
        new_place(&repo.follow(&anchor, &first, "HEAD")),
        (FOUND, Some((6, 8)))
    );

    // Changes below leave it where it is.
    let mut below = text(30);
    below[25] = "changed".to_owned();
    repo.commit("a.rs", &below);
    assert_eq!(
        new_place(&repo.follow(&anchor, &first, "HEAD")),
        (FOUND, Some((10, 12)))
    );
}

#[test]
fn an_edit_inside_makes_it_outdated_with_the_old_text_and_a_revert_brings_it_back() {
    let repo = Repo::new();
    let first = repo.commit("a.rs", &text(30));
    let anchor = repo.on_new("a.rs", &first, 10, 12);
    let mut lines = text(30);
    lines[10] = "let changed = true;".to_owned();
    repo.commit("a.rs", &lines);
    let answer = repo.follow(&anchor, &first, "HEAD");
    assert_eq!(new_place(&answer), (CHANGED, None));
    assert_eq!(original(&answer), &text(30)[9..12]);
    assert_eq!(answer.original[0].line, 10);

    repo.git.run(&["revert", "--no-edit", "HEAD"]);
    assert_eq!(
        new_place(&repo.follow(&anchor, &first, "HEAD")),
        (FOUND, Some((10, 12)))
    );
}

#[test]
fn a_moved_block_takes_its_comment_along() {
    let repo = Repo::new();
    let first = repo.commit("a.rs", &text(40));
    let anchor = repo.on_new("a.rs", &first, 6, 7);
    let mut lines = text(40);
    let block: Vec<String> = lines.drain(3..9).collect();
    lines.splice(25..25, block);
    repo.commit("a.rs", &lines);
    // Lines 4 to 9 are now 26 to 31.
    assert_eq!(
        new_place(&repo.follow(&anchor, &first, "HEAD")),
        (FOUND, Some((28, 29)))
    );
}

#[test]
fn a_renamed_file_keeps_its_comment() {
    let repo = Repo::new();
    let first = repo.commit("a.rs", &text(30));
    let anchor = repo.on_new("a.rs", &first, 10, 10);
    repo.git.run(&["mv", "a.rs", "b.rs"]);
    let mut lines = text(30);
    lines.insert(0, "new".to_owned());
    repo.commit("b.rs", &lines);
    let answer = repo.follow(&anchor, &first, "HEAD");
    assert_eq!(answer.path.as_deref(), Some("b.rs"));
    assert_eq!(new_place(&answer), (FOUND, Some((11, 11))));

    repo.git.run(&["rm", "-q", "b.rs"]);
    repo.commit_all();
    let answer = repo.follow(&anchor, &first, "HEAD");
    assert_eq!(new_place(&answer), (ReviewFollowOutcome::FileMissing, None));
    assert_eq!(original(&answer), ["let value_10 = 10;"]);
}

#[test]
fn a_rebase_moves_both_sides_and_only_a_change_of_the_lines_outdates() {
    let repo = Repo::new();
    let base = repo.commit("a.rs", &text(30));
    repo.git.run(&["branch", "trunk"]);
    let mut lines = text(30);
    lines[19] = "let mine = 1;".to_owned();
    let made = repo.commit("a.rs", &lines);
    let added = repo.on_new("a.rs", &made, 20, 20);
    let removed = repo.on_old("a.rs", &base, 20, 20);
    let both = DraftAnchor {
        old_start: Some(19),
        old_end: Some(20),
        old_line: Some(20),
        other_blob_oid: removed.blob_oid.clone(),
        ..repo.on_new("a.rs", &made, 19, 20)
    };

    let branch = repo
        .git
        .git(&["rev-parse", "--abbrev-ref", "HEAD"])
        .trim()
        .to_owned();
    repo.git.run(&["checkout", "-q", "trunk"]);
    let mut trunk = text(30);
    trunk.splice(0..0, ["top".to_owned(), "top two".to_owned()]);
    repo.commit("a.rs", &trunk);
    repo.git.run(&["checkout", "-q", &branch]);
    repo.git.run(&["rebase", "-q", "trunk"]);

    assert_eq!(
        new_place(&repo.follow(&added, "trunk", "HEAD")),
        (FOUND, Some((22, 22)))
    );
    assert_eq!(
        old_place(&repo.follow(&removed, "trunk", "HEAD")),
        (FOUND, Some((22, 22)))
    );
    let answer = repo.follow(&both, "trunk", "HEAD");
    assert_eq!(new_place(&answer), (FOUND, Some((21, 22))));
    assert_eq!(old_place(&answer), (FOUND, Some((21, 22))));
    let kinds: Vec<ReviewLineKind> = answer.original.iter().map(|line| line.kind).collect();
    assert_eq!(
        kinds,
        [
            ReviewLineKind::Context,
            ReviewLineKind::Removed,
            ReviewLineKind::Added
        ]
    );

    // The base's own line changes: comments that include the removed line are outdated.
    repo.git.run(&["checkout", "-q", "--detach", "trunk"]);
    trunk[21] = "let theirs = 1;".to_owned();
    let theirs = repo.commit("a.rs", &trunk);
    assert_eq!(
        old_place(&repo.follow(&removed, &theirs, &branch)),
        (CHANGED, None)
    );
    assert_eq!(
        new_place(&repo.follow(&both, &theirs, &branch)),
        (CHANGED, None)
    );
    assert_eq!(
        new_place(&repo.follow(&added, &theirs, &branch)),
        (FOUND, Some((22, 22)))
    );
}

#[test]
fn a_selection_whose_other_side_is_unknown_is_not_guessed() {
    let repo = Repo::new();
    let base = repo.commit("a.rs", &text(30));
    let mut lines = text(30);
    lines[19] = "let mine = 1;".to_owned();
    let made = repo.commit("a.rs", &lines);
    let anchor = DraftAnchor {
        old_start: Some(19),
        old_end: Some(20),
        ..repo.on_new("a.rs", &made, 19, 20)
    };
    lines.insert(0, "top".to_owned());
    repo.commit("a.rs", &lines);
    let answer = repo.follow(&anchor, &base, "HEAD");
    assert_eq!(answer.outcome, ReviewFollowOutcome::Unavailable);
    assert_eq!(original(&answer), ["let value_19 = 19;", "let mine = 1;"]);
}

#[test]
fn repeated_lines_are_followed_only_when_one_place_is_certain() {
    let repo = Repo::new();
    let arm = ["{", "    return None;", "}"].map(str::to_owned);
    let mut lines = text(3);
    lines.extend(arm.clone());
    lines.extend(text(6).split_off(3));
    let first = repo.commit("a.rs", &lines);
    let anchor = repo.on_new("a.rs", &first, 5, 5);

    // Another arm elsewhere: this one still stands between its neighbours.
    let mut other = lines.clone();
    other.extend(arm.clone());
    repo.commit("a.rs", &other);
    assert_eq!(
        new_place(&repo.follow(&anchor, &first, "HEAD")),
        (FOUND, Some((5, 5)))
    );

    // The arm twice in a row: which of the two is the old one is not known.
    let mut twice = lines.clone();
    twice.splice(3..3, arm);
    repo.commit("a.rs", &twice);
    let answer = repo.follow(&anchor, &first, "HEAD");
    assert_eq!(new_place(&answer), (UNCLEAR, None));
    assert_eq!(original(&answer), ["    return None;"]);
}

#[test]
fn anchors_without_a_blob_use_the_commit_and_missing_content_is_said() {
    let repo = Repo::new();
    let first = repo.commit("a.rs", &text(30));
    let mut lines = text(30);
    lines.insert(0, "top".to_owned());
    repo.commit("a.rs", &lines);
    let mut anchor = repo.on_new("a.rs", &first, 10, 10);
    anchor.blob_oid = None;
    assert_eq!(
        new_place(&repo.follow(&anchor, &first, "HEAD")),
        (FOUND, Some((11, 11)))
    );
    anchor.head_oid = None;
    assert_eq!(
        repo.follow(&anchor, &first, "HEAD").outcome,
        ReviewFollowOutcome::Unavailable
    );
    anchor.blob_oid = Some("1".repeat(40));
    let answer = repo.follow(&anchor, &first, "HEAD");
    assert_eq!(answer.outcome, ReviewFollowOutcome::Unavailable);
    assert_eq!(original(&answer), [""; 0]);
    // A line past the end of the original content has no text and no place.
    let past = repo.on_new("a.rs", &first, 99, 99);
    assert_eq!(
        repo.follow(&past, &first, "HEAD").outcome,
        ReviewFollowOutcome::Unavailable
    );
}

#[test]
fn a_pinned_working_tree_file_is_followed_like_a_commit() {
    let repo = Repo::new();
    let first = repo.commit("a.rs", &text(30));
    let mut lines = text(30);
    lines[9] = "let draft = 1;".to_owned();
    repo.write("a.rs", &lines);
    let pin = |line, text: &str| {
        repo.data
            .content_pin(&ReviewContentPinRequest {
                repo_path: repo.git.root().display().to_string(),
                path: "a.rs".to_owned(),
                lines: vec![ReviewPinnedLine {
                    line,
                    text: text.to_owned(),
                }],
            })
            .expect("pin")
            .blob_oid
    };
    assert_eq!(pin(10, "not what is there"), None);
    let blob = pin(10, "let draft = 1;").expect("pinned");
    assert_eq!(blob, repo.git.git(&["hash-object", "a.rs"]).trim());

    let anchor = DraftAnchor {
        head_oid: None,
        blob_oid: Some(blob),
        ..repo.on_new("a.rs", &first, 10, 10)
    };
    lines.insert(0, "top".to_owned());
    repo.write("a.rs", &lines);
    let base = RevisionRef::Commit { oid: first };
    let answer = repo.follow_all(&[&anchor], &base, &RevisionRef::WorkingTree);
    assert_eq!(new_place(&answer[0]), (FOUND, Some((11, 11))));
}

#[test]
fn long_comments_return_a_bounded_excerpt() {
    let repo = Repo::new();
    let first = repo.commit("a.rs", &text(100));
    let anchor = repo.on_new("a.rs", &first, 1, 100);
    let answer = repo.follow(&anchor, &first, "HEAD");
    assert_eq!(new_place(&answer), (FOUND, Some((1, 100))));
    assert_eq!((answer.original.len(), answer.omitted), (20, 80));
}

/// Numbers for the documentation: many comments on a large file, and on many files.
#[test]
#[ignore = "benchmark: run with --release --run-ignored only"]
fn follow_comments_benchmark() {
    let repo = Repo::new();
    let large = text(50_000);
    let files = 200;
    repo.write("large.rs", &large);
    for file in 0..files {
        repo.write(&format!("f{file}.rs"), &text(1_000));
    }
    let first = repo.commit_all();
    let mut edited = large;
    for at in (0..500).map(|at| at * 100) {
        edited[at] = format!("let edited_{at} = 0;");
        edited.insert(at + 50, String::new());
    }
    repo.write("large.rs", &edited);
    for file in 0..files {
        let mut lines = text(1_000);
        lines.insert(0, "top".to_owned());
        repo.write(&format!("f{file}.rs"), &lines);
    }
    let head = repo.commit_all();
    let commit = |oid: &str| RevisionRef::Commit {
        oid: oid.to_owned(),
    };
    let mut report = String::new();
    let on_large: Vec<DraftAnchor> = (0..1_000)
        .map(|at| repo.on_new("large.rs", &first, at * 49 + 1, at * 49 + 3))
        .collect();
    let on_many: Vec<DraftAnchor> = (0..files)
        .flat_map(|file| {
            let anchor = repo.on_new(&format!("f{file}.rs"), &first, 1, 1);
            (0..5).map(move |at| DraftAnchor {
                new_start: Some(at * 150 + 1),
                new_end: Some(at * 150 + 1),
                new_line: Some(at * 150 + 1),
                ..anchor.clone()
            })
        })
        .collect();
    for (name, anchors) in [
        (
            "1,000 comments on one file of 50,000 lines, 1,000 edits",
            on_large,
        ),
        ("1,000 comments on 200 files of 1,000 lines", on_many),
    ] {
        let anchors: Vec<&DraftAnchor> = anchors.iter().collect();
        let start = Instant::now();
        let answers = repo.follow_all(&anchors, &commit(&first), &commit(&head));
        let found = answers
            .iter()
            .filter(|answer| answer.outcome == FOUND)
            .count();
        let _ = writeln!(report, "{name}: {:?} ({found} found)", start.elapsed());
        assert!(found > 800, "{report}");
    }
    println!("{report}");
}

#[test]
fn a_damaged_file_does_not_fail_the_check_of_other_removed_lines() {
    let repo = Repo::new();
    repo.write("a.rs", &text(900));
    repo.write("b.rs", &text(900));
    let base = repo.commit_all();
    let mut lines = text(900);
    lines.remove(9);
    repo.write("a.rs", &lines);
    lines.push("let more = 1;".to_owned());
    repo.write("b.rs", &lines);
    let head = repo.commit_all();
    let anchors = ["a.rs", "b.rs"].map(|path| repo.on_old(path, &base, 10, 10));
    repo.git.damage_object(&repo.oid(&format!("{head}:a.rs")));
    let commit = |oid: &str| RevisionRef::Commit { oid: oid.into() };
    let answers = repo.follow_all(
        &anchors.iter().collect::<Vec<_>>(),
        &commit(&base),
        &commit(&head),
    );
    assert_eq!(answers[0].outcome, ReviewFollowOutcome::Unreadable);
    assert_eq!(old_place(&answers[1]), (FOUND, Some((10, 10))));
}
