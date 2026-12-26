//! Comments on uncommitted changes follow their code: saving one keeps the content it is on, a
//! later edit moves it or makes it outdated, and publishing names the current lines.

use super::app::{create, settled};
use super::interaction::added_line;
use super::publish::resume;
use crate::app::ReviewApp;
use crate::notes::NoteScope;
use crate::surface::Focus;
use crate::testing::backend::TestBackend;
use crate::testing::fixture::GitFixture;
use crate::testing::harness::Scenario;
use bcode_code_review::document::{ItemKey, ReviewItem};
use bcode_code_review_models::{
    DraftComment, ListDraftsRequest, ListDraftsResponse, ReviewSourceKind, ReviewWorkspace,
};
use std::sync::Arc;

fn drafts(backend: &TestBackend, workspace: &ReviewWorkspace) -> Vec<DraftComment> {
    let scope = NoteScope::for_workspace(workspace);
    let response: ListDraftsResponse = backend.call_now(ListDraftsRequest {
        repo_path: scope.repo_path.display().to_string(),
        target: scope.target,
        scope: scope.scope,
    });
    response.drafts
}

/// Move down to the first added line with `text` and comment `body` on it.
fn comment_on(scenario: &mut Scenario<ReviewApp>, text: &str, body: &str) {
    let key = {
        let doc = scenario.surface().review().expect("review");
        let doc = doc.document().expect("document");
        (0..doc.len())
            .filter_map(|index| doc.item(index))
            .find(|item| {
                added_line(item)
                    && matches!(item, ReviewItem::Line(line) if line.content.text() == Some(text))
            })
            .map(ReviewItem::key)
            .expect("the line is shown")
    };
    for _ in 0..40 {
        if scenario.surface().review().expect("review").cursor() == Some(&key) {
            break;
        }
        scenario.key("j");
        settled(scenario);
    }
    assert_eq!(
        scenario.surface().review().expect("review").cursor(),
        Some(&key)
    );
    scenario.key("c");
    scenario.paste(body);
    scenario.key("ctrl+s");
    settled(scenario);
}

#[test]
fn comments_on_uncommitted_changes_follow_and_publish_where_they_are_now() {
    let fixture = GitFixture::empty();
    fixture.run(&["config", "user.name", "t"]);
    fixture.run(&["config", "user.email", "t@example.com"]);
    let path = fixture.root().join("a.rs");
    std::fs::write(&path, "fn one() {}\nfn two() {}\n").expect("write");
    fixture.run(&["add", "-A"]);
    fixture.run(&["commit", "-q", "-m", "base"]);
    std::fs::write(
        &path,
        "fn one() {}\nlet kept = 1;\nlet edited = 1;\nfn two() {}\n",
    )
    .expect("write");
    let backend = Arc::new(TestBackend::default());
    let workspace = create(
        &backend,
        &fixture,
        "Uncommitted",
        vec![ReviewSourceKind::WorkingTreeUnstaged],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    comment_on(&mut scenario, "let kept = 1;", "about kept");
    comment_on(&mut scenario, "let edited = 1;", "about edited");
    let made = drafts(&backend, &workspace);
    assert_eq!(made.len(), 2);
    assert!(
        made.iter().all(|draft| draft.anchor.blob_oid.is_some()),
        "the content commented on is kept: {made:?}"
    );

    std::fs::write(
        &path,
        "use std::fs;\nfn one() {}\nlet kept = 1;\nlet edited = 2;\nfn two() {}\n",
    )
    .expect("write");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    let place = |scenario: &Scenario<ReviewApp>, body: &str| {
        let draft = made.iter().find(|draft| draft.body == body).expect("draft");
        let review = scenario.surface().review().expect("review");
        let place = review
            .document()
            .expect("document")
            .place_of(&ItemKey::Thread {
                thread_id: draft.thread_id.clone(),
            })
            .expect("place");
        assert!(!place.following);
        (place.anchor.new_line, place.outdated.is_some())
    };
    assert_eq!(place(&scenario, "about kept"), (Some(3), false));
    assert!(place(&scenario, "about edited").1);
    assert_eq!(drafts(&backend, &workspace), made, "nothing is rewritten");

    // The filter before "all" lists the outdated ones.
    scenario.key("shift+t");
    settled(&mut scenario);
    let all = scenario.frame().text();
    assert!(all.contains("a.rs:3 about kept"), "{all}");
    while scenario.surface().review().expect("review").focus() != Focus::Threads {
        scenario.key("tab");
    }
    scenario.key("left");
    settled(&mut scenario);
    let outdated = scenario.frame().text();
    assert!(!outdated.contains("a.rs:3 about kept"), "{outdated}");
    assert!(outdated.contains("outdated about edited"), "{outdated}");
    scenario.key("esc");

    scenario.key("shift+p");
    scenario.key("enter");
    settled(&mut scenario);
    scenario.key("enter");
    let output = fixture.root().join("export.md");
    scenario.paste(&output.display().to_string());
    scenario.key("enter");
    settled(&mut scenario);
    scenario.keys(&["enter", "enter"]);
    settled(&mut scenario);
    let written = std::fs::read_to_string(&output).expect("export written");
    assert!(written.contains("+let kept = 1;"), "{written}");
    assert!(written.contains("Outdated:"), "{written}");
    assert!(written.contains("+let edited = 1;"), "{written}");
    assert!(!written.contains("+let edited = 2;"), "{written}");
}

#[test]
fn a_comment_whose_content_cannot_be_read_is_not_called_outdated_and_holds_publishing_back() {
    let fixture = GitFixture::empty();
    fixture.run(&["config", "user.name", "t"]);
    fixture.run(&["config", "user.email", "t@example.com"]);
    let path = fixture.root().join("a.rs");
    std::fs::write(&path, "fn one() {}\n").expect("write");
    fixture.run(&["add", "-A"]);
    fixture.run(&["commit", "-q", "-m", "base"]);
    std::fs::write(&path, "let mine = 1;\nfn one() {}\n").expect("write");
    let backend = Arc::new(TestBackend::default());
    let workspace = create(
        &backend,
        &fixture,
        "Uncommitted",
        vec![ReviewSourceKind::WorkingTreeUnstaged],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    comment_on(&mut scenario, "let mine = 1;", "about mine");
    std::fs::write(&path, "use std::fs;\nlet mine = 1;\nfn one() {}\n").expect("write");
    backend.set_failing("review.comments.follow", true);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+t");
    let listed = settled(&mut scenario).text();
    assert!(listed.contains("place unknown"), "{listed}");
    assert!(!listed.contains("outdated"), "{listed}");
    scenario.key("shift+p");
    let refused = scenario.frame().text();
    assert!(refused.contains("trying again"), "{refused}");
    assert!(
        scenario
            .surface()
            .review()
            .expect("review")
            .modal()
            .is_none()
    );
    settled(&mut scenario);

    // Once it can be read, the next try finds it.
    backend.set_failing("review.comments.follow", false);
    scenario.key("shift+p");
    let found = settled(&mut scenario).text();
    assert!(!found.contains("place unknown"), "{found}");
    assert!(found.contains("a.rs:2"), "{found}");
    scenario.key("shift+p");
    assert!(
        scenario
            .surface()
            .review()
            .expect("review")
            .modal()
            .is_some()
    );
}
