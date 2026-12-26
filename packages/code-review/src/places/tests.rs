//! Current places and placed bundles through real Git histories.

use super::*;
use crate::document::DocAnchor;
use crate::testing::fixture::GitFixture;
use bcode_code_review_models::{
    DraftComment, ResolvedSourceMode, ReviewLineKind, ReviewTarget, ReviewThreadKind,
    ReviewThreadSeverity, RevisionRef,
};

fn commit(git: &GitFixture, path: &str, lines: &[&str]) -> String {
    std::fs::write(git.root().join(path), lines.join("\n") + "\n").expect("write");
    git.run(&["add", "-A"]);
    git.run(&["commit", "-q", "-m", "change"]);
    git.git(&["rev-parse", "HEAD"]).trim().to_owned()
}

fn repository() -> GitFixture {
    let git = GitFixture::empty();
    git.run(&["config", "user.name", "t"]);
    git.run(&["config", "user.email", "t@example.com"]);
    git
}

fn source(base: &str, head: &str) -> ResolvedSource {
    ResolvedSource {
        source_id: "s".into(),
        base: RevisionRef::commit(base),
        head: RevisionRef::commit(head),
        mode: ResolvedSourceMode::Diff,
        paths: Vec::new(),
        line_range: None,
        part: None,
        selection: None,
    }
}

fn on_line(git: &GitFixture, path: &str, commit: &str, line: u32) -> DraftAnchor {
    DraftAnchor {
        kind: ReviewAnchorKind::Range,
        file_path: path.into(),
        diff_row: u64::from(line),
        new_start: Some(line),
        new_end: Some(line),
        new_line: Some(line),
        line_kind: ReviewLineKind::Added,
        source_id: Some("s".into()),
        head_oid: Some(commit.into()),
        blob_oid: Some(
            git.git(&["rev-parse", &format!("{commit}:{path}")])
                .trim()
                .into(),
        ),
        ..DocAnchor::review().to_draft_anchor()
    }
}

fn bundle(git: &GitFixture, anchors: Vec<DraftAnchor>) -> ReviewBundle {
    ReviewBundle {
        head_oid: None,
        review_id: "r".into(),
        title: "t".into(),
        repo_root: git.root().display().to_string(),
        target: ReviewTarget::LastCommit,
        files: Vec::new(),
        surfaces: Vec::new(),
        threads: anchors
            .into_iter()
            .enumerate()
            .map(|(index, anchor)| {
                let id = format!("t{index}");
                bcode_code_review_models::ReviewBundleThread {
                    thread_id: id.clone(),
                    anchor: anchor.clone(),
                    comments: vec![DraftComment {
                        comment_id: format!("{id}-c"),
                        thread_id: id,
                        anchor,
                        body: "Why?".into(),
                        created_at_ms: 1,
                        updated_at_ms: 1,
                        session_id: None,
                        resolved_at_ms: None,
                        thread_kind: ReviewThreadKind::Note,
                        severity: ReviewThreadSeverity::Info,
                    }],
                    session_id: None,
                    resolved_at_ms: None,
                    selected_lines: Vec::new(),
                    selected_diff_lines: Vec::new(),
                    hunk_context: Vec::new(),
                    summary_only: false,
                    outdated: false,
                }
            })
            .collect(),
        generated_at_ms: 0,
        pull_request: None,
    }
}

#[test]
fn a_bundle_names_lines_of_the_version_it_is_published_for() {
    let git = repository();
    let base = commit(
        &git,
        "a.rs",
        &["fn one() {}", "fn two() {}", "fn three() {}"],
    );
    let made = commit(
        &git,
        "a.rs",
        &[
            "fn one() {}",
            "let kept = 1;",
            "let edited = 1;",
            "fn two() {}",
            "fn three() {}",
        ],
    );
    let head = commit(
        &git,
        "a.rs",
        &[
            "use std::io;",
            "use std::fs;",
            "fn one() {}",
            "let kept = 1;",
            "let edited = 2;",
            "fn two() {}",
            "fn three() {}",
        ],
    );
    let data = ReviewData::default();
    let resolved = [source(&base, &head)];
    let mut bundle = bundle(
        &git,
        vec![
            on_line(&git, "a.rs", &made, 2),
            on_line(&git, "a.rs", &made, 3),
        ],
    );
    let before: Vec<DraftAnchor> = bundle.threads.iter().map(|t| t.anchor.clone()).collect();
    let root = bundle.repo_root.clone();
    let place = |bundle: &mut ReviewBundle| {
        place_bundle(&data, &root, &resolved, |_| vec![0], bundle).expect("placed");
    };
    place(&mut bundle);

    let [moved, outdated] = bundle.threads.as_slice() else {
        panic!("two threads");
    };
    assert_eq!(moved.anchor.new_line, Some(4));
    assert_eq!(moved.selected_diff_lines, ["+let kept = 1;"]);
    assert_eq!(moved.selected_lines[0].new_line, Some(4));
    assert!(!moved.summary_only && !moved.outdated);
    assert!(outdated.summary_only && outdated.outdated);
    assert_eq!(outdated.anchor.new_line, None);
    assert_eq!(outdated.anchor.kind, ReviewAnchorKind::File);
    assert_eq!(outdated.selected_diff_lines, ["+let edited = 1;"]);
    // What is stored stays, so placing again gives the same.
    let stored: Vec<DraftAnchor> = bundle
        .threads
        .iter()
        .map(|thread| thread.comments[0].anchor.clone())
        .collect();
    assert_eq!(stored, before);
    let once = bundle.clone();
    place(&mut bundle);
    assert_eq!(bundle, once);
}

#[test]
fn a_comment_goes_with_its_renamed_file_and_an_unknown_one_stays() {
    let git = repository();
    let lines: Vec<String> = (0..30)
        .map(|line| format!("let v{line} = {line};"))
        .collect();
    let mut lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let base = commit(&git, "old.rs", &["let v0 = 0;"]);
    let made = commit(&git, "old.rs", &lines);
    git.run(&["mv", "old.rs", "new.rs"]);
    lines.insert(0, "// moved");
    let head = commit(&git, "new.rs", &lines);
    let data = ReviewData::default();
    let anchor = on_line(&git, "old.rs", &made, 10);
    let legacy = DraftAnchor {
        head_oid: None,
        blob_oid: None,
        ..anchor.clone()
    };
    let elsewhere = DraftAnchor {
        file_path: "gone.rs".into(),
        ..legacy.clone()
    };
    let places = current_places(
        &data,
        &git.root().display().to_string(),
        &[source(&base, &head)],
        |_| vec![0],
        &[&anchor, &legacy, &elsewhere],
    );
    let place = places[0].as_ref().expect("followed");
    assert!(!place.outdated);
    assert_eq!(place.anchor.file_path, "new.rs");
    assert_eq!(place.anchor.new_line, Some(11));
    // The review lists `old.rs` as deleted. Without a version nothing says where it went.
    let place = places[1].as_ref().expect("listed");
    assert_eq!((&place.anchor, place.outdated), (&legacy, false));
    assert_eq!(places[2], None, "nothing says where its file went");
}

fn places_in(
    git: &GitFixture,
    source: ResolvedSource,
    anchors: &[&DraftAnchor],
) -> Vec<CurrentPlace> {
    current_places(
        &ReviewData::default(),
        &git.root().display().to_string(),
        &[source],
        |_| vec![0],
        anchors,
    )
    .into_iter()
    .map(|place| place.expect("place"))
    .collect()
}

/// Comments made before the other side's content was recorded are exact while nothing changed.
#[test]
fn a_selection_over_both_sides_without_the_other_content_is_not_outdated_by_itself() {
    let git = repository();
    let base = commit(&git, "a.rs", &["fn one() {}", "let a = 1;", "fn two() {}"]);
    let head = commit(&git, "a.rs", &["fn one() {}", "let a = 2;", "fn two() {}"]);
    let both = DraftAnchor {
        old_start: Some(1),
        old_end: Some(2),
        new_start: Some(1),
        ..on_line(&git, "a.rs", &head, 2)
    };
    assert_eq!(both.other_blob_oid, None);
    let place = &places_in(&git, source(&base, &head), &[&both])[0];
    assert_eq!((&place.anchor, place.outdated), (&both, false));
    let mut bundle = bundle(&git, vec![both]);
    place_bundle(
        &ReviewData::default(),
        &bundle.repo_root.clone(),
        &[source(&base, &head)],
        |_| vec![0],
        &mut bundle,
    )
    .expect("placed");
    let thread = &bundle.threads[0];
    assert!(!thread.outdated && !thread.summary_only);
    assert_eq!(
        thread.selected_diff_lines,
        [" fn one() {}", "-let a = 1;", "+let a = 2;"]
    );
}

/// The document decides the same (`a_comment_on_a_removed_line_is_outdated_once_the_line_is_back`).
#[test]
fn a_removed_line_that_is_back_is_outdated_for_publishing_too() {
    let git = repository();
    let base = commit(&git, "a.rs", &["fn one() {}", "let a = 1;", "fn two() {}"]);
    let made = commit(&git, "a.rs", &["fn one() {}", "fn two() {}"]);
    let head = commit(
        &git,
        "a.rs",
        &["fn one() {}", "let a = 1;", "fn two() {}", "fn three() {}"],
    );
    let blob = git.git(&["rev-parse", &format!("{base}:a.rs")]);
    let removed = DraftAnchor {
        old_start: Some(2),
        old_end: Some(2),
        old_line: Some(2),
        new_start: None,
        new_end: None,
        new_line: None,
        line_kind: ReviewLineKind::Removed,
        blob_oid: Some(blob.trim().into()),
        ..on_line(&git, "a.rs", &made, 2)
    };
    // Also a comment of an older build, which names no version.
    let legacy = DraftAnchor {
        head_oid: None,
        blob_oid: None,
        ..removed.clone()
    };
    for place in places_in(&git, source(&base, &made), &[&removed, &legacy]) {
        assert!(!place.outdated && !place.unknown);
        assert_eq!(place.anchor.old_line, Some(2));
    }
    for place in places_in(&git, source(&base, &head), &[&removed, &legacy]) {
        assert!(place.outdated);
    }
}

#[test]
fn content_that_cannot_be_read_makes_only_its_own_comments_unknown() {
    let git = repository();
    let base = commit(&git, "a.rs", &["fn one() {}"]);
    let filler: Vec<String> = (0..900)
        .map(|line| format!("let v{line} = {line};"))
        .collect();
    let mut long = vec!["fn one() {}", "let a = 1;"];
    long.extend(filler.iter().map(String::as_str));
    commit(&git, "a.rs", &long);
    let made = commit(&git, "b.rs", &["fn two() {}", "let b = 1;"]);
    long.insert(0, "// top");
    commit(&git, "a.rs", &long);
    let head = commit(&git, "b.rs", &["// top", "fn two() {}", "let b = 1;"]);
    let (a, b) = (
        on_line(&git, "a.rs", &made, 2),
        on_line(&git, "b.rs", &made, 2),
    );
    git.damage_object(a.blob_oid.as_deref().expect("blob"));
    let places = places_in(&git, source(&base, &head), &[&a, &b]);
    assert!(places[0].unknown && !places[0].outdated);
    assert_eq!(places[0].anchor, a);
    assert_eq!(places[1].anchor.new_line, Some(3));
    assert!(!places[1].unknown);

    // It is not published on a guess, and once it is resolved it does not keep the rest back.
    let mut bundle = bundle(&git, vec![a, b]);
    let place = |bundle: &mut ReviewBundle| {
        place_bundle(
            &ReviewData::default(),
            &bundle.repo_root.clone(),
            &[source(&base, &head)],
            |_| vec![0],
            bundle,
        )
    };
    let before = bundle.clone();
    let refused = place(&mut bundle).expect_err("unknown");
    assert_eq!((refused.count, refused.path.as_str()), (1, "a.rs"));
    assert_eq!(bundle, before);
    bundle.threads[0].resolved_at_ms = Some(1);
    place(&mut bundle).expect("placed");
    assert_eq!(bundle.threads[0], {
        let mut thread = before.threads[0].clone();
        thread.resolved_at_ms = Some(1);
        thread
    });
    assert_eq!(bundle.threads[1].anchor.new_line, Some(3));
}

/// Git prunes an unreachable object after some weeks.
#[test]
fn a_comment_on_an_unchanged_uncommitted_file_survives_the_loss_of_its_kept_content() {
    let git = repository();
    let base = commit(&git, "a.rs", &["fn one() {}"]);
    let write = |text: &str| std::fs::write(git.root().join("a.rs"), text).expect("write");
    write("fn one() {}\nlet a = 1;\n");
    let anchor = DraftAnchor {
        // The id of the content, which is not in the repository.
        blob_oid: Some(git.git(&["hash-object", "a.rs"]).trim().into()),
        head_oid: None,
        ..on_line(&git, "a.rs", &base, 2)
    };
    let uncommitted = ResolvedSource {
        head: RevisionRef::WorkingTree,
        ..source(&base, &base)
    };
    let place = &places_in(&git, uncommitted.clone(), &[&anchor])[0];
    assert!(!place.outdated && !place.unknown);
    assert_eq!(place.anchor.new_line, Some(2));
    write("fn one() {}\nlet a = 1;\nlet b = 1;\n");
    let place = &places_in(&git, uncommitted, &[&anchor])[0];
    assert!(place.outdated, "nothing says what it was made on any more");
}
