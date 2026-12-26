//! Annotations follow their code through real Git histories, as the document shows them.

use super::super::{
    AnchorPlacement, Annotations, DocumentConfig, ItemKey, OutdatedReason, ReviewDocument,
    ReviewItem, SourceInput, ThreadItem, target_of,
};
use super::integration::{inputs, resolve, serve};
use super::support::items;
use crate::ReviewData;
use crate::testing::fixture::{GitFixture, HEAD_BRANCH};
use bcode_code_review_models::{
    DraftAnchor, DraftComment, ReviewLineSide, ReviewSource, ReviewSourceKind, ReviewThreadKind,
    ReviewThreadSeverity,
};

struct Repo {
    git: GitFixture,
    data: ReviewData,
}

fn text(count: usize) -> Vec<String> {
    (1..=count)
        .map(|line| format!("let value_{line} = {line};"))
        .collect()
}

impl Repo {
    /// A repository whose `base` branch has `a.rs`, with the head branch checked out.
    fn new() -> Self {
        let git = GitFixture::empty();
        git.run(&["config", "user.name", "t"]);
        git.run(&["config", "user.email", "t@example.com"]);
        let repo = Self {
            git,
            data: ReviewData::default(),
        };
        repo.commit("a.rs", &text(40));
        repo.git.run(&["branch", "base"]);
        repo
    }

    fn write(&self, path: &str, lines: &[String]) {
        std::fs::write(self.git.root().join(path), lines.join("\n") + "\n").expect("write");
    }

    fn commit(&self, path: &str, lines: &[String]) {
        self.write(path, lines);
        self.git.run(&["add", "-A"]);
        self.git.run(&["commit", "-q", "-m", "change"]);
    }

    fn input(&self, kind: ReviewSourceKind) -> SourceInput {
        let source = ReviewSource {
            id: "s".to_owned(),
            label: "s".to_owned(),
            kind,
            included: true,
        };
        let resolved = resolve(&self.data, self.git.root(), vec![source]);
        inputs(&self.data, self.git.root(), resolved).remove(0)
    }

    fn branch(&self) -> SourceInput {
        self.input(ReviewSourceKind::BranchCompare {
            base_branch: "base".to_owned(),
            head_branch: HEAD_BRANCH.to_owned(),
            merge_base: true,
        })
    }

    fn show(&self, input: SourceInput, anchors: &[(&str, DraftAnchor)]) -> ReviewDocument {
        let root = self.git.root().to_path_buf();
        let mut doc = ReviewDocument::new(root, vec![input], DocumentConfig::default());
        doc.set_annotations(&Annotations {
            drafts: anchors
                .iter()
                .map(|(id, anchor)| draft(id, anchor.clone()))
                .collect(),
            ..Annotations::default()
        });
        self.load(&mut doc);
        doc
    }

    fn load(&self, doc: &mut ReviewDocument) {
        doc.set_viewport(0, usize::MAX);
        serve(&self.data, doc);
    }
}

fn draft(id: &str, anchor: DraftAnchor) -> DraftComment {
    DraftComment {
        comment_id: id.to_owned(),
        thread_id: id.to_owned(),
        anchor,
        body: "body".to_owned(),
        created_at_ms: 1,
        updated_at_ms: 1,
        session_id: None,
        resolved_at_ms: None,
        thread_kind: ReviewThreadKind::Note,
        severity: ReviewThreadSeverity::Info,
    }
}

/// The anchor a comment on diff lines `from..=to` (by text) gets, as the composer makes it.
fn select(doc: &ReviewDocument, from: &str, to: &str) -> DraftAnchor {
    let key = |text: &str| {
        items(doc)
            .iter()
            .find(
                |item| matches!(item, ReviewItem::Line(line) if line.content.text() == Some(text)),
            )
            .unwrap_or_else(|| panic!("{text:?} is shown"))
            .key()
    };
    doc.draft_anchor(&doc.range_anchor(&key(from), &key(to)).expect("anchor"))
}

/// The thread `id` as shown, and the text of the line it is under.
fn thread(doc: &ReviewDocument, id: &str) -> (ThreadItem, Option<String>) {
    let all = items(doc);
    let at = all
        .iter()
        .position(|item| matches!(item, ReviewItem::Thread(thread) if thread.thread_id == id))
        .expect("thread is shown");
    let ReviewItem::Thread(thread) = &all[at] else {
        unreachable!("found by kind");
    };
    let line = all[..at].iter().rev().find_map(|item| match item {
        ReviewItem::Thread(_) => None,
        ReviewItem::Line(line) => Some(line.content.text().map(str::to_owned)),
        _ => Some(None),
    });
    (thread.clone(), line.flatten())
}

fn key(id: &str) -> ItemKey {
    ItemKey::Thread {
        thread_id: id.to_owned(),
    }
}

#[test]
fn comments_on_both_sides_follow_their_lines_and_the_edited_one_shows_its_old_text() {
    let repo = Repo::new();
    let mut lines = text(40);
    lines[9] = "let mine = 1;".to_owned();
    lines[29] = "let other = 1;".to_owned();
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &[]);
    let anchors = [
        ("added", select(&doc, "let mine = 1;", "let mine = 1;")),
        (
            "removed",
            select(&doc, "let value_10 = 10;", "let value_10 = 10;"),
        ),
        ("both", select(&doc, "let value_9 = 9;", "let mine = 1;")),
        ("edited", select(&doc, "let other = 1;", "let other = 1;")),
    ];
    assert!(anchors[2].1.other_blob_oid.is_some());
    // While nothing changed, no place is derived.
    let doc = repo.show(repo.branch(), &anchors);
    assert_eq!(thread(&doc, "both").0.original, None);

    // A fix elsewhere in the file and an edit of one commented line.
    lines[29] = "let other = 2;".to_owned();
    lines.splice(0..0, ["top".to_owned(), "top two".to_owned()]);
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &anchors);

    let (added, line) = thread(&doc, "added");
    assert_eq!(added.placement, AnchorPlacement::Line);
    assert_eq!(added.lines, Some((ReviewLineSide::New, 12, 12)));
    assert_eq!(line.as_deref(), Some("let mine = 1;"));
    let original = added.original.expect("moved");
    assert_eq!(original.lines, Some((ReviewLineSide::New, 10, 10)));

    // The base did not change, so the removed line is where it was.
    let (removed, line) = thread(&doc, "removed");
    assert_eq!(removed.placement, AnchorPlacement::Line);
    assert_eq!(removed.original, None);
    assert_eq!(line.as_deref(), Some("let value_10 = 10;"));

    let (both, _) = thread(&doc, "both");
    assert_eq!(both.placement, AnchorPlacement::Line);
    let place = doc.place_of(&key("both")).expect("place");
    assert_eq!(
        (place.anchor.old_start, place.anchor.old_end),
        (Some(9), Some(10))
    );
    assert_eq!(
        (place.anchor.new_start, place.anchor.new_end),
        (Some(11), Some(12))
    );

    let (edited, _) = thread(&doc, "edited");
    assert_eq!(
        edited.placement,
        AnchorPlacement::Outdated(OutdatedReason::LineChanged)
    );
    assert_eq!(edited.lines, Some((ReviewLineSide::New, 30, 30)));
    assert_eq!(
        edited.original.expect("old text").text[0].text,
        "let other = 1;"
    );

    // The original anchors are as they were made, and undoing everything brings them back.
    repo.git.run(&["revert", "--no-edit", "HEAD"]);
    let doc = repo.show(repo.branch(), &anchors);
    for (id, anchor) in &anchors {
        let place = doc.place_of(&key(id)).expect("place");
        assert_eq!((&place.anchor, place.outdated), (anchor, None), "{id}");
    }
}

#[test]
fn a_comment_on_a_removed_line_is_outdated_once_the_line_is_back() {
    let repo = Repo::new();
    let mut lines = text(40);
    lines.remove(9);
    lines.push("let more = 1;".to_owned());
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &[]);
    let anchors = [(
        "removed",
        select(&doc, "let value_10 = 10;", "let value_10 = 10;"),
    )];
    lines.insert(9, "let value_10 = 10;".to_owned());
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &anchors);
    let (removed, _) = thread(&doc, "removed");
    assert_eq!(
        removed.placement,
        AnchorPlacement::Outdated(OutdatedReason::LineChanged)
    );
    assert_eq!(
        removed.original.expect("old text").text[0].text,
        "let value_10 = 10;"
    );
    // The panel, the filter and publishing read this place, and it says the same.
    let place = doc.place_of(&key("removed")).expect("place");
    assert_eq!(place.outdated, Some(OutdatedReason::LineChanged));
    assert!(place.into_current().outdated);
}

/// What the document shows and what publishing and the tools say come from one rule.
#[test]
fn the_document_and_the_places_of_the_store_agree() {
    let repo = Repo::new();
    let mut lines = text(40);
    lines[9] = "let mine = 1;".to_owned();
    lines.remove(29);
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &[]);
    let one = |line: &str| select(&doc, line, line);
    let without = |anchor: &DraftAnchor| DraftAnchor {
        blob_oid: None,
        head_oid: None,
        other_blob_oid: None,
        ..anchor.clone()
    };
    let both = select(&doc, "let value_9 = 9;", "let mine = 1;");
    let anchors = vec![
        ("added", one("let mine = 1;")),
        ("removed", one("let value_30 = 30;")),
        ("legacy", without(&one("let value_30 = 30;"))),
        ("one side", {
            DraftAnchor {
                other_blob_oid: None,
                ..both.clone()
            }
        }),
        ("both", both),
    ];
    let compare = |outdated: &[&str]| {
        let input = repo.branch();
        let resolved = [input.source.clone()];
        let doc = repo.show(input, &anchors);
        let made: Vec<&DraftAnchor> = anchors.iter().map(|(_, anchor)| anchor).collect();
        let places = crate::places::current_places(
            &repo.data,
            &repo.git.root().display().to_string(),
            &resolved,
            |_| vec![0],
            &made,
        );
        for ((id, _), place) in anchors.iter().zip(places) {
            let shown = doc.place_of(&key(id)).expect("place").into_current();
            let place = place.expect("place");
            assert_eq!(shown.outdated, outdated.contains(id), "{id}");
            assert_eq!(
                (shown.outdated, shown.unknown),
                (place.outdated, false),
                "{id}"
            );
            assert_eq!(target_of(&shown.anchor), target_of(&place.anchor), "{id}");
            let (card, _) = thread(&doc, id);
            assert_eq!(card.placement.is_outdated(), shown.outdated, "{id}");
        }
    };
    compare(&[]);
    // The removed line comes back and the rest moves.
    lines.insert(29, "let value_30 = 30;".to_owned());
    lines.insert(0, "top".to_owned());
    repo.commit("a.rs", &lines);
    // Nothing says what the old side of "one side" was made on, now that its file changed.
    compare(&["removed", "legacy", "one side"]);
}

#[test]
fn a_place_that_cannot_be_read_is_unknown_and_can_be_asked_for_again() {
    let repo = Repo::new();
    let mut lines = text(40);
    lines[9] = "let mine = 1;".to_owned();
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &[]);
    let anchor = select(&doc, "let mine = 1;", "let mine = 1;");
    lines.insert(0, "top".to_owned());
    repo.commit("a.rs", &lines);
    let mut doc = ReviewDocument::new(
        repo.git.root().to_path_buf(),
        vec![repo.branch()],
        DocumentConfig::default(),
    );
    doc.set_annotations(&Annotations {
        drafts: vec![draft("t", anchor)],
        ..Annotations::default()
    });
    let mut asked = 0;
    while let Some((ticket, _)) = doc.take_follow() {
        assert_eq!(doc.follow_failures(), 0);
        doc.fail_follow(ticket);
        asked += 1;
    }
    assert_eq!(asked, 3);
    assert_eq!(doc.follow_failures(), 1);
    let place = doc.place_of(&key("t")).expect("place");
    assert!(place.unknown && place.outdated.is_none() && !place.following);
    assert_eq!(thread(&doc, "t").0.placement, AnchorPlacement::Unknown);

    doc.retry_follow();
    assert!(doc.place_of(&key("t")).expect("place").following);
    repo.load(&mut doc);
    assert_eq!(
        thread(&doc, "t").0.lines,
        Some((ReviewLineSide::New, 11, 11))
    );
}

#[test]
fn comments_stay_with_a_file_renamed_later_and_new_in_the_review() {
    let repo = Repo::new();
    // `new.rs` is new in the review: the base cannot say it was renamed, only the history of
    // the review can. `a.rs` is renamed relative to the base.
    let other: Vec<String> = (1..30)
        .map(|line| format!("fn item_{line}() {{}}"))
        .collect();
    let mut lines = text(40);
    lines[9] = "let mine = 1;".to_owned();
    repo.write("new.rs", &other);
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &[]);
    let anchors = [
        ("base", select(&doc, "let mine = 1;", "let mine = 1;")),
        ("new", select(&doc, "fn item_5() {}", "fn item_6() {}")),
    ];
    repo.git.run(&["mv", "a.rs", "b.rs"]);
    repo.git.run(&["mv", "new.rs", "newer.rs"]);
    let mut other = other;
    other.insert(0, "use item;".to_owned());
    repo.commit("newer.rs", &other);
    let doc = repo.show(repo.branch(), &anchors);

    let (base, line) = thread(&doc, "base");
    assert_eq!(base.placement, AnchorPlacement::Line);
    assert_eq!(line.as_deref(), Some("let mine = 1;"));
    assert_eq!(base.original.expect("renamed").path, "a.rs");
    let (new, line) = thread(&doc, "new");
    assert_eq!(new.placement, AnchorPlacement::Line);
    assert_eq!(new.lines, Some((ReviewLineSide::New, 6, 7)));
    assert_eq!(line.as_deref(), Some("fn item_6() {}"));
    let place = doc.place_of(&key("new")).expect("place");
    assert_eq!(place.anchor.file_path, "newer.rs");

    // The file leaves the review: the comment stays readable with its old text.
    repo.git.run(&["rm", "-q", "newer.rs"]);
    repo.git.run(&["commit", "-q", "-m", "drop"]);
    let doc = repo.show(repo.branch(), &anchors);
    let (gone, _) = thread(&doc, "new");
    assert_eq!(
        gone.placement,
        AnchorPlacement::Outdated(OutdatedReason::FileMissing)
    );
    assert_eq!(gone.original.expect("old text").text.len(), 2);
}

#[test]
fn a_file_renamed_and_rewritten_since_the_base_keeps_its_comments() {
    let repo = Repo::new();
    // Nothing of the base's file is left, so the review lists `a.rs` as deleted once it is
    // renamed; only the version commented on says where it went.
    let lines: Vec<String> = (1..30)
        .map(|line| format!("fn item_{line}() {{}}"))
        .collect();
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &[]);
    let anchors = [("t", select(&doc, "fn item_5() {}", "fn item_5() {}"))];
    repo.git.run(&["mv", "a.rs", "b.rs"]);
    repo.git.run(&["commit", "-q", "-m", "rename"]);
    let doc = repo.show(repo.branch(), &anchors);
    let (shown, line) = thread(&doc, "t");
    assert_eq!(shown.placement, AnchorPlacement::Line);
    assert_eq!(line.as_deref(), Some("fn item_5() {}"));
    assert_eq!(shown.original.expect("renamed").path, "a.rs");
}

#[test]
fn a_rebased_layer_keeps_its_comments_and_repeated_lines_are_not_guessed() {
    let repo = Repo::new();
    let mut lines = text(40);
    let block = ["if ready {", "    go();", "}"].map(str::to_owned);
    lines.splice(20..20, block.clone());
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &[]);
    let anchors = [("go", select(&doc, "    go();", "    go();"))];
    // The base moves on and the layer is rebased onto it.
    repo.git.run(&["checkout", "-q", "base"]);
    let mut base = text(40);
    base.insert(0, "top".to_owned());
    repo.commit("a.rs", &base);
    repo.git.run(&["checkout", "-q", HEAD_BRANCH]);
    repo.git.run(&["rebase", "-q", "base"]);
    let doc = repo.show(repo.branch(), &anchors);
    let (go, line) = thread(&doc, "go");
    assert_eq!(go.lines, Some((ReviewLineSide::New, 23, 23)));
    assert_eq!(line.as_deref(), Some("    go();"));

    // The block doubled in place: either copy could be the commented one.
    lines.splice(20..20, block);
    lines.insert(0, "top".to_owned());
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &anchors);
    let (go, _) = thread(&doc, "go");
    assert_eq!(
        go.placement,
        AnchorPlacement::Outdated(OutdatedReason::PlaceUnclear)
    );
    assert_eq!(go.original.expect("old text").text[0].text, "    go();");
}

#[test]
fn a_new_version_of_a_group_asks_again_and_shows_no_stale_place_meanwhile() {
    let repo = Repo::new();
    let mut lines = text(40);
    lines[9] = "let mine = 1;".to_owned();
    repo.commit("a.rs", &lines);
    let doc = repo.show(repo.branch(), &[]);
    let anchors = [("t", select(&doc, "let mine = 1;", "let mine = 1;"))];
    let mut doc = repo.show(repo.branch(), &anchors);
    for expected in [11, 12] {
        lines.insert(0, format!("top {expected}"));
        repo.commit("a.rs", &lines);
        doc.upsert_group(repo.branch(), 0);
        let place = doc.place_of(&key("t")).expect("place");
        assert!(place.following);
        repo.load(&mut doc);
        let (shown, line) = thread(&doc, "t");
        assert_eq!(shown.lines, Some((ReviewLineSide::New, expected, expected)));
        assert_eq!(line.as_deref(), Some("let mine = 1;"));
        assert!(doc.take_follow().is_none());
    }
}
