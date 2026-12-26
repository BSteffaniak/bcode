//! Conversation tests: GitHub's answers read into the neutral model, the watch's comparison,
//! and reviews drafted from bundles (no network).

use super::*;
use bcode_code_review_models::{
    DraftAnchor, DraftComment, ReviewAnchorKind, ReviewTarget, ReviewThreadKind,
    ReviewThreadSeverity,
};
use std::path::PathBuf;

/// A pull request as the activity query answers it.
fn activity_node() -> Value {
    serde_json::from_str(
        r#"{
        "number": 7,
        "title": "Add the parser",
        "url": "https://github.com/o/r/pull/7",
        "state": "OPEN",
        "isDraft": false,
        "headRefOid": "abc",
        "body": "Adds it.",
        "updatedAt": "2026-11-12T19:47:04Z",
        "viewerDidAuthor": false,
        "author": { "__typename": "User", "login": "ana", "url": "https://github.com/ana" },
        "reviewDecision": "CHANGES_REQUESTED",
        "reviews": { "nodes": [
            { "id": "R1", "state": "APPROVED", "body": "", "submittedAt": "2026-11-10T00:00:00Z",
              "url": "u1", "author": { "__typename": "User", "login": "me" },
              "commit": { "oid": "old" } },
            { "id": "R2", "state": "CHANGES_REQUESTED", "body": "Please fix",
              "submittedAt": "2026-11-11T00:00:00Z", "url": "u2",
              "author": { "__typename": "Bot", "login": "lint-bot" }, "commit": { "oid": "abc" } },
            { "id": "R3", "state": "SOMETHING_NEW", "author": null }
        ] },
        "reviewRequests": { "nodes": [
            { "requestedReviewer": { "__typename": "User", "login": "raj", "url": "r" } },
            { "requestedReviewer": { "__typename": "Team", "name": "Core", "slug": "core",
              "url": "t" } },
            { "requestedReviewer": null }
        ] },
        "reviewThreads": { "nodes": [
            { "id": "T1", "isResolved": false, "isOutdated": false, "viewerCanReply": true,
              "viewerCanResolve": true, "viewerCanUnresolve": false, "path": "src/a.rs",
              "line": 12, "startLine": 10, "originalLine": 11, "originalStartLine": 9,
              "diffSide": "RIGHT", "startDiffSide": "RIGHT", "subjectType": "LINE",
              "opening": { "nodes": [ { "diffHunk": "@@ -8,3 +8,4 @@ fn parse()\n context\n-old\n+new" } ] },
              "comments": { "nodes": [
                  { "id": "C1", "body": "Why?", "createdAt": "2026-11-11T01:00:00Z",
                    "updatedAt": "2026-11-11T01:00:00Z", "url": "c1",
                    "author": { "__typename": "User", "login": "raj" },
                    "pullRequestReview": { "id": "R2" }, "originalCommit": { "oid": "first" } },
                  { "id": "C2", "body": "Because.", "createdAt": "2026-11-11T02:00:00Z",
                    "updatedAt": "2026-11-11T02:00:00Z", "url": "c2", "author": null,
                    "pullRequestReview": null, "originalCommit": { "oid": "abc" } }
              ] } },
            { "id": "T2", "isResolved": true, "isOutdated": true, "viewerCanReply": true,
              "viewerCanResolve": false, "viewerCanUnresolve": true, "path": "README.md",
              "line": null, "startLine": null, "originalLine": 3, "originalStartLine": null,
              "diffSide": "LEFT", "startDiffSide": null, "subjectType": "FILE",
              "comments": { "nodes": [] } }
        ] },
        "comments": { "nodes": [
            { "id": "I1", "body": "Looks good overall", "createdAt": "2026-11-12T00:00:00Z",
              "updatedAt": "2026-11-12T03:00:00Z", "url": "i1",
              "author": { "__typename": "User", "login": "me" } }
        ] },
        "commits": { "nodes": [ { "commit": { "oid": "abc", "statusCheckRollup": {
            "state": "FAILURE",
            "contexts": { "nodes": [
                { "__typename": "CheckRun", "name": "test", "conclusion": "SUCCESS",
                  "status": "COMPLETED", "detailsUrl": "d1" },
                { "__typename": "CheckRun", "name": "lint", "conclusion": "FAILURE",
                  "status": "COMPLETED", "detailsUrl": "d2" },
                { "__typename": "CheckRun", "name": "build", "conclusion": null,
                  "status": "IN_PROGRESS", "detailsUrl": "d3" },
                { "__typename": "StatusContext", "context": "deploy", "state": "PENDING",
                  "targetUrl": "d4" },
                { "__typename": "CheckRun", "name": "docs", "conclusion": "SKIPPED",
                  "status": "COMPLETED", "detailsUrl": null }
            ] } } } } ] }
    }"#,
    )
    .expect("fixture")
}

#[test]
fn reads_a_pull_requests_conversation() {
    let activity = parse_activity(&activity_node(), Some("me"), Some("WRITE")).expect("activity");
    assert_eq!(activity.number, 7);
    assert_eq!(activity.state, PullState::Open);
    assert_eq!(activity.decision, Some(ReviewDecision::ChangesRequested));
    assert_eq!(activity.description, "Adds it.");
    assert_eq!(activity.updated_at_ms, millis("2026-11-12T19:47:04Z"));
    assert_eq!(
        activity.viewer,
        ViewerAbilities {
            is_author: false,
            can_review: true,
            can_judge: true,
            can_comment: true,
        }
    );

    // Reviews: an unknown state is left out; the viewer and bots are recognized.
    let reviews: Vec<(&str, ReviewState, bool, ParticipantKind)> = activity
        .reviews
        .iter()
        .map(|review| {
            (
                review.id.as_str(),
                review.state,
                review.author.is_viewer,
                review.author.kind,
            )
        })
        .collect();
    assert_eq!(
        reviews,
        vec![
            ("R1", ReviewState::Approved, true, ParticipantKind::User),
            (
                "R2",
                ReviewState::ChangesRequested,
                false,
                ParticipantKind::Bot
            ),
        ]
    );
    assert_eq!(activity.reviews[0].commit_oid.as_deref(), Some("old"));

    // Requested reviewers: people and teams.
    let requested: Vec<(&str, ParticipantKind)> = activity
        .requested
        .iter()
        .map(|participant| (participant.login.as_str(), participant.kind))
        .collect();
    assert_eq!(
        requested,
        vec![
            ("raj", ParticipantKind::User),
            ("core", ParticipantKind::Team)
        ]
    );
    assert_eq!(activity.requested[1].name.as_deref(), Some("Core"));

    // Threads: anchors as GitHub placed them; resolving means unresolving once resolved.
    let open = &activity.threads[0];
    assert_eq!(
        open.anchor,
        RemoteAnchor {
            path: "src/a.rs".into(),
            side: DiffSide::New,
            line: Some(12),
            start_line: Some(10),
            start_side: Some(DiffSide::New),
            original_line: Some(11),
            original_start_line: Some(9),
            original_commit_oid: Some("first".into()),
            file_level: false,
            diff_hunk: Some("@@ -8,3 +8,4 @@ fn parse()\n context\n-old\n+new".into()),
        }
    );
    assert!(open.can_reply && open.can_resolve && !open.resolved && !open.outdated);
    assert_eq!(open.comments.len(), 2);
    assert_eq!(open.comments[0].review_id.as_deref(), Some("R2"));
    assert_eq!(open.comments[1].author.login, GHOST);
    let resolved = &activity.threads[1];
    assert!(resolved.resolved && resolved.outdated && resolved.can_resolve);
    assert!(resolved.anchor.file_level);
    assert_eq!(resolved.anchor.side, DiffSide::Old);
    assert_eq!(resolved.anchor.line, None);
    assert!(resolved.anchor.diff_hunk.is_none(), "no opening comment");

    // Conversation comments.
    assert_eq!(activity.comments.len(), 1);
    assert!(activity.comments[0].author.is_viewer);

    // Checks: failing first, then pending, neutral, passing.
    assert_eq!(activity.checks.state, Some(CheckState::Failing));
    let checks: Vec<(&str, CheckState)> = activity
        .checks
        .checks
        .iter()
        .map(|check| (check.name.as_str(), check.state))
        .collect();
    assert_eq!(
        checks,
        vec![
            ("lint", CheckState::Failing),
            ("build", CheckState::Pending),
            ("deploy", CheckState::Pending),
            ("docs", CheckState::Neutral),
            ("test", CheckState::Passing),
        ]
    );
}

#[test]
fn the_author_cannot_judge_and_closed_pull_requests_take_no_reviews() {
    let mut node = activity_node();
    node["viewerDidAuthor"] = json!(true);
    let mine = parse_activity(&node, Some("ana"), Some("WRITE")).expect("activity");
    assert!(mine.viewer.is_author && mine.viewer.can_review && !mine.viewer.can_judge);

    node["state"] = json!("MERGED");
    let merged = parse_activity(&node, Some("ana"), Some("WRITE")).expect("activity");
    assert_eq!(merged.state, PullState::Merged);
    assert!(merged.viewer.can_comment && !merged.viewer.can_review);

    node["state"] = json!("OPEN");
    node["isDraft"] = json!(true);
    let draft = parse_activity(&node, None, None).expect("activity");
    assert_eq!(draft.state, PullState::Draft);
    assert_eq!(
        draft.viewer,
        ViewerAbilities {
            is_author: true,
            ..ViewerAbilities::default()
        }
    );
}

#[test]
fn an_unreadable_pull_request_is_left_out() {
    let mut node = activity_node();
    node["state"] = json!("UNKNOWN");
    assert!(parse_activity(&node, None, None).is_none());
}

#[test]
fn the_watch_reports_changed_pull_requests_only() {
    let print = |entries: &[(u64, &str)]| -> BTreeMap<u64, String> {
        entries
            .iter()
            .map(|(number, print)| (*number, (*print).to_owned()))
            .collect()
    };
    let before = print(&[(1, "a"), (2, "b"), (3, "c")]);
    // 2 changed, 3 is gone (closed or deleted), 4 is new to the watch.
    let now = print(&[(1, "a"), (2, "x"), (4, "d")]);
    assert_eq!(changed(&before, &now), vec![2, 3]);
    assert_eq!(changed(&before, &before), Vec::<u64>::new());

    let cursor = watch_response(vec![2], &now).cursor;
    let read: BTreeMap<u64, String> = serde_json::from_str(&cursor).expect("cursor");
    assert_eq!(read, now);
}

#[test]
fn fingerprints_are_stable_and_intervals_have_a_floor() {
    assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(interval(&Value::Null), DEFAULT_INTERVAL);
    assert_eq!(interval(&json!({ "interval_ms": 1 })), MIN_INTERVAL);
    assert_eq!(
        interval(&json!({ "interval_ms": 60_000 })),
        Duration::from_secs(60)
    );
}

#[test]
fn a_cancelled_watch_stops_waiting() {
    let cancel = bcode_code_review_provider::Cancel::default();
    cancel.cancel();
    let deadline = Instant::now() + Duration::from_secs(60);
    let result = bcode_code_review_provider::with_cancel(&cancel, || {
        sleep(Duration::from_secs(60), deadline)
    });
    assert!(matches!(result, Err(ReviewSourceError::Cancelled)));
}

fn diff_line(kind: ReviewLineKind, old: Option<u32>, new: Option<u32>) -> ReviewBundleLine {
    ReviewBundleLine {
        file_path: "src/a.rs".into(),
        kind,
        old_line: old,
        new_line: new,
        diff_row: 0,
        content: String::new(),
        surface_id: None,
        source_id: None,
    }
}

fn anchor() -> DraftAnchor {
    DraftAnchor {
        kind: ReviewAnchorKind::Range,
        file_path: "src/a.rs".into(),
        diff_row: 0,
        start_diff_row: None,
        end_diff_row: None,
        old_start: None,
        old_end: None,
        new_start: None,
        new_end: None,
        old_line: None,
        new_line: Some(4),
        line_kind: ReviewLineKind::Added,
        is_file_anchor: false,
        surface_id: None,
        source_id: None,
        group: None,
        head_oid: None,
        blob_oid: None,
        other_blob_oid: None,
        reply_to: None,
    }
}

fn thread(id: &str, lines: Vec<ReviewBundleLine>, body: &str) -> ReviewBundleThread {
    ReviewBundleThread {
        thread_id: id.into(),
        anchor: anchor(),
        comments: vec![DraftComment {
            comment_id: format!("{id}c"),
            thread_id: id.into(),
            anchor: anchor(),
            body: body.into(),
            created_at_ms: 0,
            updated_at_ms: 0,
            session_id: None,
            resolved_at_ms: None,
            thread_kind: ReviewThreadKind::Note,
            severity: ReviewThreadSeverity::Info,
        }],
        session_id: None,
        resolved_at_ms: None,
        selected_lines: lines,
        selected_diff_lines: Vec::new(),
        hunk_context: Vec::new(),
        summary_only: false,
        outdated: false,
    }
}

fn bundle(threads: Vec<ReviewBundleThread>) -> ReviewBundle {
    ReviewBundle {
        review_id: "r".into(),
        title: "t".into(),
        repo_root: "/repo".to_owned(),
        target: ReviewTarget::WorkingTreeUnstaged,
        files: Vec::new(),
        surfaces: Vec::new(),
        threads,
        generated_at_ms: 0,
        head_oid: Some("abc".to_owned()),
        pull_request: None,
    }
}

#[test]
fn drafts_sort_threads_into_inline_comments_and_body_lines() {
    let range = thread(
        "range",
        vec![
            diff_line(ReviewLineKind::Context, Some(1), Some(1)),
            diff_line(ReviewLineKind::Added, None, Some(2)),
            diff_line(ReviewLineKind::Added, None, Some(3)),
        ],
        "A range",
    );
    let removed = thread(
        "removed",
        vec![diff_line(ReviewLineKind::Removed, Some(9), None)],
        "Gone",
    );
    let nowhere = thread("nowhere", Vec::new(), "No lines");
    let mut file = thread("file", Vec::new(), "On the file");
    file.anchor.is_file_anchor = true;
    let mut whole = thread(
        "whole",
        vec![diff_line(ReviewLineKind::Added, None, Some(1))],
        "Stack",
    );
    whole.summary_only = true;
    let mut resolved = thread(
        "done",
        vec![diff_line(ReviewLineKind::Added, None, Some(1))],
        "x",
    );
    resolved.resolved_at_ms = Some(1);

    let draft = review_draft(&bundle(vec![
        range, removed, nowhere, file, whole, resolved,
    ]));
    assert_eq!(
        draft.inline,
        vec![
            InlineComment {
                path: "src/a.rs".into(),
                body: "A range".into(),
                line: 3,
                side: DiffSide::New,
                start_line: Some(1),
                start_side: Some(DiffSide::New),
            },
            InlineComment {
                path: "src/a.rs".into(),
                body: "Gone".into(),
                line: 9,
                side: DiffSide::Old,
                start_line: None,
                start_side: None,
            },
        ]
    );
    assert_eq!(
        draft.summarized,
        ["`src/a.rs:4`: On the file", "`src/a.rs:4`: Stack"].map(|text| SummarizedComment {
            text: text.to_owned(),
            old_lines: None,
        })
    );
    assert_eq!(draft.unplaced, vec!["`src/a.rs:4`: No lines"]);
    assert_eq!(draft.skipped_resolved, 1);

    assert_eq!(
        review_body("Summary", &draft, true).text,
        "Summary\n\n#### Comments outside the diff\n\n* `src/a.rs:4`: On the file\n\
         * `src/a.rs:4`: Stack\n* `src/a.rs:4`: No lines\n"
    );
    assert_eq!(review_body("", &ReviewDraft::default(), true).text, "");
    let threads = draft_threads(&draft);
    assert_eq!(
        threads[0],
        json!({ "path": "src/a.rs", "body": "A range", "line": 3, "side": "RIGHT",
                "startLine": 1, "startSide": "RIGHT" })
    );
    assert_eq!(
        threads[1],
        json!({ "path": "src/a.rs", "body": "Gone", "line": 9, "side": "LEFT" })
    );
}

fn submit_request(bundle: Option<ReviewBundle>, into_body: bool) -> ReviewSubmitRequest {
    ReviewSubmitRequest {
        pull: PullLocator {
            repo_path: (PathBuf::from("/nonexistent")).display().to_string(),
            repository: Some("o/r".into()),
            number: 7,
        },
        verdict: ReviewVerdict::RequestChanges,
        body: "Needs work".into(),
        head_oid: Some("abc".into()),
        bundle,
        replies: vec![HeldReply {
            thread_id: "T1".into(),
            body: "Agreed".into(),
        }],
        unplaced_into_body: into_body,
        moved_head_accepted: false,
    }
}

#[test]
fn the_preview_is_local_and_says_what_would_be_sent() {
    let request = submit_request(
        Some(bundle(vec![
            thread(
                "a",
                vec![diff_line(ReviewLineKind::Added, None, Some(2))],
                "Inline",
            ),
            thread("b", Vec::new(), "Lost"),
        ])),
        true,
    );
    let preview = preview_review(&request).expect("preview");
    assert_eq!(preview.unplaced, 1);
    assert!(preview.preview.starts_with("# Request changes on o/r#7\n"));
    assert!(preview.preview.contains("* Inline comments: 1"));
    assert!(preview.preview.contains("* Replies to threads: 1"));
    assert!(
        preview
            .preview
            .contains("* Not on the diff: 1 (in the body)")
    );
    assert!(preview.preview.contains("Needs work"));
    assert!(preview.preview.contains("`src/a.rs` line 2 (new)"));
    assert!(preview.preview.contains("* Agreed"));
}

#[test]
fn comments_that_cannot_be_placed_fail_a_submission_that_keeps_them_out_of_the_body() {
    let request = submit_request(Some(bundle(vec![thread("b", Vec::new(), "Lost")])), false);
    let error = checked_draft(&request).expect_err("unplaced");
    assert_eq!(
        error.code(),
        bcode_code_review_models::REVIEW_SOURCE_ERROR_UNPLACED
    );
    assert!(error.to_string().contains("Lost"));
    assert!(checked_draft(&submit_request(None, false)).is_ok());
}

#[test]
fn verdicts_map_to_github_events() {
    assert_eq!(event(ReviewVerdict::Comment), "COMMENT");
    assert_eq!(event(ReviewVerdict::Approve), "APPROVE");
    assert_eq!(event(ReviewVerdict::RequestChanges), "REQUEST_CHANGES");
}

/// The pull request `BCODE_REVIEW_LIVE_PULL` names (`owner/name#number`), read live with
/// read-only requests; skipped when it is unset.
fn live_pull() -> Option<(String, u64)> {
    let named = std::env::var("BCODE_REVIEW_LIVE_PULL").ok()?;
    let (repository, number) = named.split_once('#')?;
    Some((repository.to_owned(), number.parse().ok()?))
}

#[test]
#[ignore = "reads GitHub; set BCODE_REVIEW_LIVE_PULL=owner/name#number"]
fn live_activity_and_an_unchanged_watch() {
    let Some((repository, number)) = live_pull() else {
        return;
    };
    let repo_path = std::env::current_dir().expect("cwd");
    let activity = get_activity(&ReviewSourcePullsActivityRequest {
        repo_path: repo_path.display().to_string(),
        repository: Some(repository.clone()),
        numbers: vec![number],
    })
    .expect("activity");
    let pull = &activity.activities[0];
    eprintln!(
        "#{} {:?} {:?}: {} reviews, {} threads, {} comments, {} checks, viewer {:?}",
        pull.number,
        pull.state,
        pull.decision,
        pull.reviews.len(),
        pull.threads.len(),
        pull.comments.len(),
        pull.checks.checks.len(),
        pull.viewer
    );
    let request = |cursor: Option<String>| ReviewSourcePullsWatchRequest {
        repo_path: repo_path.display().to_string(),
        repository: Some(repository.clone()),
        numbers: vec![number],
        cursor,
        wait_ms: 0,
        settings: Value::Null,
    };
    let first = watch_pulls(&request(None)).expect("baseline");
    assert_eq!(first.changed, [] as [u64; 0]);
    let second = watch_pulls(&request(Some(first.cursor.clone()))).expect("check");
    assert_eq!(second.changed, [] as [u64; 0], "nothing changed in between");
    assert_eq!(second.cursor, first.cursor);
}

/// A long hunk keeps its end (where the comment is), within the line and byte bounds, and says
/// what it left out.
#[test]
fn diff_hunks_keep_their_end_within_bounds() {
    let hunk: Vec<String> = (0..100).map(|line| format!("+line {line}")).collect();
    let mut node = activity_node();
    node["reviewThreads"]["nodes"][0]["opening"]["nodes"][0]["diffHunk"] =
        Value::String(hunk.join("\n"));
    let thread = parse_thread(&node["reviewThreads"]["nodes"][0], None).expect("thread");
    let kept = thread.anchor.diff_hunk.expect("hunk");
    let lines: Vec<&str> = kept.lines().collect();
    assert_eq!(lines[0], "… 60 earlier lines of the hunk left out");
    assert_eq!(lines[1], "+line 60");
    assert_eq!(lines.last(), Some(&"+line 99"));

    let wide: Vec<String> = (0..10)
        .map(|line| format!("+{line} {}", "x".repeat(1_000)))
        .collect();
    node["reviewThreads"]["nodes"][0]["opening"]["nodes"][0]["diffHunk"] =
        Value::String(wide.join("\n"));
    let thread = parse_thread(&node["reviewThreads"]["nodes"][0], None).expect("thread");
    let kept = thread.anchor.diff_hunk.expect("hunk");
    assert!(kept.len() <= 4 * 1024 + 64);
    assert!(kept.starts_with("… 6 earlier lines"));
    assert!(kept.ends_with(&format!("+9 {}", "x".repeat(1_000))));
}

/// Run the calling test, `name`, again in a process that finds the stand-in for `gh` and no
/// token: every request goes to the stand-in, none to GitHub. Returns whether this is that
/// process.
fn with_stand_in_gh(name: &str) -> bool {
    const MARK: &str = "BCODE_TEST_STAND_IN_GH";
    if std::env::var_os(MARK).is_some() {
        return true;
    }
    let bin = concat!(env!("CARGO_MANIFEST_DIR"), "/../forge/tests/fixtures/bin");
    let path = std::env::var("PATH").unwrap_or_default();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("conversation::tests::{name}"),
            "--exact",
            "--nocapture",
        ])
        .env(MARK, "1")
        .env("PATH", format!("{bin}:{path}"))
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// Run `change` on a pull request where the stand-in for `gh` prints or fails with `answers`; the
/// outcome, and how many requests were sent.
fn with_answers<T>(
    answers: &[Result<Value, &str>],
    change: impl FnOnce(PullLocator) -> Result<T, ReviewSourceError>,
) -> (Result<T, ReviewSourceError>, usize) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("answers")).unwrap();
    for (index, answer) in answers.iter().enumerate() {
        let (kind, text) = match answer {
            Ok(value) => ("out", value.to_string()),
            Err(error) => ("err", (*error).to_owned()),
        };
        let file = dir.path().join(format!("answers/{}.{kind}", index + 1));
        std::fs::write(file, text).unwrap();
    }
    let outcome = change(PullLocator {
        repo_path: dir.path().display().to_string(),
        repository: Some("octo/hello".to_owned()),
        number: 7,
    });
    let calls = std::fs::read_dir(dir.path().join("calls")).map_or(0, Iterator::count);
    (outcome, calls)
}

/// Submit a review with one held reply, [`with_answers`].
fn submit_with_reply(
    answers: &[Result<Value, &str>],
) -> (Result<ReviewSubmitResponse, ReviewSourceError>, usize) {
    with_answers(answers, |pull| {
        super::submit_review(&ReviewSubmitRequest {
            pull,
            replies: vec![HeldReply {
                thread_id: "T1".to_owned(),
                body: "Because.".to_owned(),
            }],
            ..submit_request(None, false)
        })
    })
}

#[test]
fn a_change_github_did_not_return_has_an_unknown_result() {
    if !with_stand_in_gh("a_change_github_did_not_return_has_an_unknown_result") {
        return;
    }
    let pull = || {
        Ok(json!({ "data": { "repository": { "pullRequest":
            { "id": "PR7", "headRefOid": "abc" } } } }))
    };
    let unknown = |error: Option<ReviewSourceError>| {
        assert!(
            matches!(error, Some(ReviewSourceError::OutcomeUnknown(_))),
            "{error:?}"
        );
    };
    let (outcome, calls) = with_answers(
        &[Ok(
            json!({ "data": { "addPullRequestReviewThreadReply": { "comment": null } } }),
        )],
        |pull| {
            reply_to_thread(&ThreadReplyRequest {
                pull,
                thread_id: "T1".to_owned(),
                body: "Because.".to_owned(),
            })
        },
    );
    unknown(outcome.err());
    assert_eq!(calls, 1);
    let (outcome, calls) = with_answers(
        &[pull(), Ok(json!({ "data": { "addComment": null } }))],
        |pull| {
            post_comment(&CommentPostRequest {
                pull,
                body: "Hello.".to_owned(),
            })
        },
    );
    unknown(outcome.err());
    assert_eq!(calls, 2);
    let (outcome, calls) = with_answers(
        &[
            pull(),
            Ok(json!({ "data": { "addPullRequestReview": { "pullRequestReview": null } } })),
        ],
        |pull| {
            super::submit_review(&ReviewSubmitRequest {
                pull,
                ..submit_request(None, false)
            })
        },
    );
    unknown(outcome.err());
    assert_eq!(calls, 2);
}

#[test]
fn a_lost_answer_never_sends_a_review_twice() {
    const LOST: Result<Value, &str> = Err("Post \"https://api.github.com/graphql\": EOF");

    if !with_stand_in_gh("a_lost_answer_never_sends_a_review_twice") {
        return;
    }
    let pull = || {
        Ok(json!({ "data": { "repository": { "pullRequest":
            { "id": "PR7", "headRefOid": "abc" } } } }))
    };
    let review = |field: &str| {
        Ok(json!({ "data": { field: { "pullRequestReview": { "id": "R1", "url": "u" } } } }))
    };
    let reply = || {
        Ok(json!({ "data": { "addPullRequestReviewThreadReply": { "comment": { "id": "C1" } } } }))
    };

    let (outcome, calls) = submit_with_reply(&[pull(), LOST]);
    assert!(
        matches!(outcome, Err(ReviewSourceError::OutcomeUnknown(_))),
        "{outcome:?}"
    );
    assert_eq!(calls, 2);

    // Deleting the unfinished review settles it: nothing was published.
    let (outcome, calls) = submit_with_reply(&[
        pull(),
        review("addPullRequestReview"),
        LOST,
        review("deletePullRequestReview"),
    ]);
    assert!(
        matches!(outcome, Err(ReviewSourceError::Unavailable(_))),
        "{outcome:?}"
    );
    assert_eq!(calls, 4);

    // The review was submitted after all, so it cannot be deleted, and nobody knows.
    let (outcome, calls) = submit_with_reply(&[
        pull(),
        review("addPullRequestReview"),
        reply(),
        LOST,
        Err("gh: Can not delete a non-pending pull request review"),
    ]);
    assert!(
        matches!(outcome, Err(ReviewSourceError::OutcomeUnknown(_))),
        "{outcome:?}"
    );
    assert_eq!(calls, 5);
}

#[test]
fn a_range_stays_within_one_hunk() {
    // Lines 5 and 6 are in one hunk, 20 and 21 in another: GitHub refuses a range over both.
    let across = thread(
        "across",
        [5, 6, 20, 21]
            .into_iter()
            .map(|line| diff_line(ReviewLineKind::Added, None, Some(line)))
            .collect(),
        "Both",
    );
    let draft = review_draft(&bundle(vec![across]));
    assert_eq!(draft.inline[0].start_line, Some(20));
    assert_eq!(draft.inline[0].line, 21);
}

#[test]
fn an_outdated_comment_goes_into_the_body_with_its_old_lines() {
    let mut outdated = thread("old", Vec::new(), "Why?");
    outdated.anchor.kind = ReviewAnchorKind::File;
    outdated.anchor.new_line = None;
    outdated.summary_only = true;
    outdated.outdated = true;
    outdated.selected_diff_lines = vec!["+/// ```".into(), "+let a = 1;".into()];
    let draft = review_draft(&bundle(vec![outdated]));
    assert_eq!(draft.inline, []);
    assert_eq!(
        review_body("", &draft, false).text,
        "#### Comments outside the diff\n\n* `src/a.rs` (outdated): Why?\n  \n  ````diff\n  \
         +/// ```\n  +let a = 1;\n  ````\n"
    );
}

#[test]
fn a_range_ending_on_a_removed_line_runs_over_unchanged_lines() {
    let lines = vec![
        diff_line(ReviewLineKind::Removed, Some(5), None),
        diff_line(ReviewLineKind::Context, Some(6), Some(5)),
        diff_line(ReviewLineKind::Added, None, Some(6)),
        diff_line(ReviewLineKind::Removed, Some(7), None),
    ];
    let draft = review_draft(&bundle(vec![thread("removed", lines, "Why?")]));
    let comment = &draft.inline[0];
    assert_eq!((comment.side, comment.line), (DiffSide::Old, 7));
    assert_eq!(comment.start_line, Some(5));
    assert_eq!(comment.start_side, Some(DiffSide::Old));
}

/// A bundle of `count` outdated comments, each saying `text` on `old` characters of old lines.
fn outdated_bundle(count: usize, text: &str, old: usize) -> ReviewBundle {
    let threads = (0..count).map(|index| {
        let mut outdated = thread(
            &format!("t{index}"),
            Vec::new(),
            &format!("{text} #{index}"),
        );
        outdated.summary_only = true;
        outdated.outdated = true;
        outdated.selected_diff_lines = vec![format!("+{}", "é".repeat(old))];
        outdated
    });
    bundle(threads.collect())
}

#[test]
fn a_body_too_long_for_github_loses_old_lines_first_and_never_a_comment() {
    let long = outdated_bundle(40, "Why?", 2_000);
    let body = review_body("", &review_draft(&long), false);
    assert!(body.text.len() <= MAX_REVIEW_BODY, "{}", body.text.len());
    let kept = body.text.matches("```diff").count();
    assert!(kept > 10, "{kept}");
    assert_eq!(kept + body.without_old_lines, 40);
    for index in 0..40 {
        assert!(body.text.contains(&format!("Why? #{index}\n")), "{index}");
    }
    let said = format!("The old lines of {} outdated", body.without_old_lines);
    assert!(body.text.contains(&said));
    let mut request = submit_request(Some(long), false);
    request.replies = Vec::new();
    let preview = preview_review(&request).expect("preview").preview;
    assert!(preview.contains(&said), "{preview}");
    assert!(!preview.contains("Submitting will fail"));

    // Short ones keep everything and nothing is said.
    let body = review_body("", &review_draft(&outdated_bundle(3, "Why?", 20)), false);
    assert_eq!(body.without_old_lines, 0);
    assert_eq!(body.text.matches("```diff").count(), 3);
    assert!(!body.text.contains("left out"));
}

#[test]
fn comments_too_long_for_github_are_refused_before_anything_is_sent() {
    let text = "x".repeat(MAX_REVIEW_BODY / 2);
    let request = submit_request(Some(outdated_bundle(3, &text, 10)), false);
    let body = review_body(
        "",
        &review_draft(request.bundle.as_ref().expect("bundle")),
        false,
    );
    assert_eq!(body.without_old_lines, 3);
    assert_eq!(body.text.matches(&text).count(), 3, "no comment is cut");
    let preview = preview_review(&request).expect("preview").preview;
    assert!(preview.contains("Submitting will fail"), "it says so");
    let refused = submit_review(&request).expect_err("too long");
    assert!(
        matches!(&refused, ReviewSourceError::InvalidRequest(reason) if reason.contains("65536")),
        "{refused:?}"
    );
}

#[test]
fn a_review_of_a_moved_pull_request_needs_consent_and_stays_on_its_commit() {
    if !with_stand_in_gh("a_review_of_a_moved_pull_request_needs_consent_and_stays_on_its_commit") {
        return;
    }
    // The review is of `abc`; somebody pushed `def` since.
    let answers = [
        Ok(json!({ "data": { "repository": { "pullRequest":
            { "id": "PR7", "headRefOid": "def" } } } })),
        Ok(
            json!({ "data": { "addPullRequestReview": { "pullRequestReview":
            { "id": "R1", "url": "u" } } } }),
        ),
    ];
    let commented = |moved_head_accepted: bool, head_oid: Option<&str>| {
        let lines = vec![diff_line(ReviewLineKind::Added, None, Some(2))];
        let mut request = ReviewSubmitRequest {
            head_oid: head_oid.map(str::to_owned),
            moved_head_accepted,
            replies: Vec::new(),
            ..submit_request(Some(bundle(vec![thread("a", lines, "Inline")])), true)
        };
        let mut sent = Value::Null;
        let (outcome, calls) = with_answers(&answers, |pull| {
            let input = std::path::Path::new(&pull.repo_path).join("calls/2/input");
            request.pull = pull;
            let outcome = super::submit_review(&request);
            if let Ok(input) = std::fs::read(input) {
                sent = serde_json::from_slice(&input).unwrap();
            }
            outcome
        });
        (outcome, calls, sent)
    };
    // The request's own commit, or the one of its bundle.
    for head in [Some("abc"), None] {
        let (outcome, calls, _) = commented(false, head);
        let Err(ReviewSourceError::Stale(message)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(
            message.contains("abc") && message.contains("def"),
            "{message}"
        );
        assert_eq!(calls, 1, "only the pull request was read");

        let (outcome, calls, sent) = commented(true, head);
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(calls, 2);
        let input = &sent["variables"]["input"];
        assert_eq!(input["commitOID"], "abc", "{sent}");
        assert_eq!(input["threads"][0]["line"], 2, "{sent}");
    }
}

#[test]
fn comments_on_an_unknown_commit_never_go_on_lines() {
    let request = |into_body| {
        let lines = vec![diff_line(ReviewLineKind::Added, None, Some(2))];
        let mut bundle = bundle(vec![thread("a", lines, "Inline")]);
        bundle.head_oid = None;
        ReviewSubmitRequest {
            head_oid: None,
            ..submit_request(Some(bundle), into_body)
        }
    };
    let error = checked_draft(&request(false)).expect_err("no commit");
    assert!(error.to_string().contains("not known"), "{error}");
    let draft = checked_draft(&request(true)).expect("into the body");
    assert_eq!(draft.inline, []);
    assert_eq!(draft.unplaced.len(), 1);
}
