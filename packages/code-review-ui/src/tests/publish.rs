//! Stacks, publishing, and importing in the app: the stack rail and
//! layer stepping with remembered positions, whole-stack publishing split per pull request
//! through a fake external publisher, layer and local publishing, and imported threads shown
//! read-only.

use super::app::{app, create, fixture, open, settled, stored};
use crate::app::{ReviewApp, RouteName};
use crate::entry::Entry;
use crate::notes::NoteScope;
use crate::publish::Step;
use crate::surface::Modal;
use crate::testing::backend::TestBackend;
use crate::testing::fake_provider::{FAKE_PROVIDER, FAKE_REPOSITORY, FakeProvider};
use crate::testing::fake_publisher::{FAKE_IMPORTER, FakePublisher};
use crate::testing::fixture::{FixtureSpec, GitFixture, HEAD_BRANCH, STACK_BRANCHES};
use crate::testing::harness::{Scenario, Screen};
use bcode_code_review::document::{ItemKey, ReviewItem};
use bcode_code_review_models::{
    DraftAnchor, ExternalAnchorMappingStatus, ExternalReviewAnchorMapping, ExternalReviewComment,
    ExternalReviewIdentity, ExternalReviewThread, ExternalReviewThreadState,
    ListExternalReviewImportsRequest, ListExternalReviewImportsResponse, ListPublishRecordsRequest,
    ListPublishRecordsResponse, ReviewAnchorKind, ReviewLineKind, ReviewSourceKind,
    ReviewWorkspace, SaveDraftRequest, SaveDraftResponse,
};
use std::sync::Arc;

pub(super) fn layer(number: u64) -> ReviewSourceKind {
    ReviewSourceKind::StackLayer {
        provider: FAKE_PROVIDER.to_owned(),
        repository: FAKE_REPOSITORY.to_owned(),
        number,
    }
}

fn line_anchor(source: &str, path: &str, line: u32, kind: ReviewLineKind) -> DraftAnchor {
    DraftAnchor {
        kind: ReviewAnchorKind::Range,
        file_path: path.to_owned(),
        diff_row: u64::from(line),
        start_diff_row: None,
        end_diff_row: None,
        old_start: None,
        old_end: None,
        new_start: Some(line),
        new_end: Some(line),
        old_line: None,
        new_line: Some(line),
        line_kind: kind,
        is_file_anchor: false,
        surface_id: None,
        source_id: Some(source.to_owned()),
        group: None,
        head_oid: None,
        blob_oid: None,
        other_blob_oid: None,
        reply_to: None,
    }
}

fn scoped_anchor(kind: ReviewAnchorKind, path: &str, source: Option<&str>) -> DraftAnchor {
    DraftAnchor {
        kind,
        line_kind: ReviewLineKind::Context,
        new_start: None,
        new_end: None,
        new_line: None,
        diff_row: 0,
        source_id: source.map(str::to_owned),
        ..line_anchor("x", path, 1, ReviewLineKind::Context)
    }
}

fn save_draft(backend: &TestBackend, workspace: &ReviewWorkspace, anchor: DraftAnchor, body: &str) {
    let scope = NoteScope::for_workspace(workspace);
    let _: SaveDraftResponse = backend.call_now(SaveDraftRequest {
        thread_id: None,
        repo_path: scope.repo_path.display().to_string(),
        target: scope.target,
        scope: scope.scope,
        anchor,
        body: body.to_owned(),
    });
}

pub(super) fn resume(
    fixture: &GitFixture,
    backend: &Arc<TestBackend>,
    id: &str,
) -> Scenario<ReviewApp> {
    let entry = Entry::Resume {
        workspace_id: Some(id.to_owned()),
    };
    let (scenario, _) = open(fixture, backend, entry, 160, 48);
    scenario
}

fn cursor(scenario: &Scenario<ReviewApp>) -> Option<ItemKey> {
    scenario.surface().review()?.cursor().cloned()
}

fn publish_step(scenario: &Scenario<ReviewApp>) -> Option<Step> {
    match scenario.surface().review()?.modal()? {
        Modal::Publish(flow) => Some(flow.step().clone()),
        Modal::Import(_)
        | Modal::History(_)
        | Modal::Compare(_)
        | Modal::Versions(_)
        | Modal::GuideVersions(_) => None,
    }
}

#[test]
fn questions_on_the_second_stack_layer_keep_its_source_identity() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(
        &backend,
        &fixture,
        "#101 Layer 101 +2",
        vec![layer(101), layer(102), layer(103)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    scenario.key(".");
    settled(&mut scenario);
    let screen = scenario.frame();
    let at = screen
        .find(" Ask Bcode ")
        .unwrap_or_else(|| panic!("no file Ask:\n{}", screen.text()));
    scenario.click(at.x + 1, at.y);
    settled(&mut scenario);
    scenario.paste("Summarize this PR and file");
    scenario.key("enter");
    settled(&mut scenario);

    let messages = backend.messages();
    assert_eq!(messages.len(), 1, "{messages:?}");
    let prompt = &messages[0].1;
    assert!(prompt.contains("Review: #101 Layer 101 +2"), "{prompt}");
    assert!(
        prompt.contains("Selected source/layer: Stack layer"),
        "{prompt}"
    );
    assert!(prompt.contains("#102\nSource id: source-2\n"), "{prompt}");
    assert!(
        prompt.contains(&format!("File: {}", GitFixture::stack_layer_path(2))),
        "{prompt}"
    );
}

#[test]
fn stack_rail_steps_between_layers_keeping_each_layers_position() {
    let fixture = fixture();
    let provider = FakeProvider::new(fixture.root());
    provider.close(100);
    let backend = Arc::new(TestBackend::default().with_provider(provider));
    let workspace = create(
        &backend,
        &fixture,
        "Step through",
        vec![layer(101), layer(102), layer(103)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    let review = scenario.surface().review().expect("review");
    let (labels, current) = review.rail();
    // One tab per layer, then the whole stack's.
    assert_eq!(labels.len(), 4, "{labels:?}");
    assert!(labels[0].starts_with("#101 Layer 101 1/3"), "{labels:?}");
    assert!(labels[2].starts_with("#103 Layer 103 3/3"), "{labels:?}");
    assert!(labels[3].starts_with("Whole stack #101–#103"), "{labels:?}");
    assert_eq!(current, Some(0));
    let screen = scenario.frame();
    assert!(
        screen.row_text(1).contains("#101 Layer 101"),
        "{}",
        screen.text()
    );

    // Next layer lands on its header; moving inside it is remembered when stepping away.
    scenario.key(".");
    settled(&mut scenario);
    assert_eq!(scenario.surface().review().unwrap().rail().1, Some(1));
    assert!(matches!(
        cursor(&scenario),
        Some(ItemKey::SourceHeader { ref source_id, .. }) if source_id == "source-2"
    ));
    scenario.keys(&["j", "j", "j"]);
    settled(&mut scenario);
    let inside = cursor(&scenario).expect("cursor");
    assert_eq!(
        inside.file().map(|file| file.source_id.as_str()),
        Some("source-2")
    );
    scenario.key(".");
    settled(&mut scenario);
    assert_eq!(scenario.surface().review().unwrap().rail().1, Some(2));
    scenario.key(",");
    settled(&mut scenario);
    assert_eq!(cursor(&scenario), Some(inside.clone()));
    // Stepping wraps; a click on a tab enters that layer.
    scenario.key(",");
    scenario.key(",");
    settled(&mut scenario);
    assert_eq!(scenario.surface().review().unwrap().rail().1, Some(2));
    let screen = scenario.frame();
    let x = screen.column_of(1, "#101").expect("first tab");
    scenario.click(x, 1);
    settled(&mut scenario);
    assert_eq!(scenario.surface().review().unwrap().rail().1, Some(0));

    // Narrow screens keep every layer by shortening the labels.
    scenario.resize(44, 30);
    let screen = settled(&mut scenario);
    let rail = screen.row_text(1);
    assert!(rail.contains("#101") && rail.contains("#103"), "{rail}");
    assert!(!rail.contains("Layer 101"), "{rail}");

    // Positions persist with the workspace.
    scenario.key("q");
    settled(&mut scenario);
    let saved = stored(&backend, &fixture, &workspace.id);
    let positions = saved.presentation.expect("presentation").layer_positions;
    assert_eq!(positions.get("source-2"), inside.to_persisted().as_ref());
}

#[test]
fn opening_shows_the_first_layer_before_the_rest_with_the_others_loading() {
    use crate::loader::{Inbox, Message, OpenOptions, open};
    use bcode_code_review_models::ReviewSource;
    let fixture = fixture();
    let backend = TestBackend::default().with_provider(FakeProvider::new(fixture.root()));
    let sources: Vec<ReviewSource> = [100, 101, 102, 103]
        .into_iter()
        .map(|number| ReviewSource {
            id: format!("layer-{number}"),
            kind: layer(number),
            label: format!("#{number}"),
            included: true,
        })
        .collect();
    let inbox = Inbox::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let streamed = runtime
        .block_on(open(
            backend.services(),
            fixture.root().to_path_buf(),
            sources,
            inbox.clone(),
            OpenOptions {
                first: Some("layer-102".into()),
                stream: true,
                ..OpenOptions::default()
            },
        ))
        .expect("open");
    // Streamed: the review comes through the inbox, not as the answer.
    assert!(streamed.is_none());
    let messages = inbox.drain();
    // First an incomplete review: #102 listed, every other layer a loading group, in order.
    let partial = messages
        .iter()
        .find_map(|message| match message {
            Message::Opened(opened) => Some(opened),
            _ => None,
        })
        .expect("an early review");
    assert!(!partial.complete);
    let states: Vec<(&str, bool, usize)> = partial
        .inputs
        .iter()
        .map(|input| {
            (
                input.source.source_id.as_str(),
                input.loading,
                input.entries.len(),
            )
        })
        .collect();
    assert_eq!(states.len(), 4);
    assert!(
        states[2].0 == "layer-102" && !states[2].1 && states[2].2 > 0,
        "{states:?}"
    );
    for (index, (_, loading, entries)) in states.iter().enumerate() {
        assert!(index == 2 || (*loading && *entries == 0), "{states:?}");
    }
    // Then every other layer as it is listed, with what is still loading, and the end.
    let mut arrived: Vec<&str> = messages
        .iter()
        .filter_map(|message| match message {
            Message::Arrived(arrived) if !arrived.input.loading => {
                assert_ne!(arrived.input.entries.len(), 0);
                Some(arrived.input.source.source_id.as_str())
            }
            _ => None,
        })
        .collect();
    arrived.sort_unstable();
    assert_eq!(arrived, ["layer-100", "layer-101", "layer-103"]);
    assert!(
        messages.iter().any(
            |message| matches!(message, Message::Filling(Some(stage)) if stage.contains("of 3"))
        ),
        "{messages:?}"
    );
    assert!(
        matches!(messages.last(), Some(Message::Filled { .. })),
        "{messages:?}"
    );
}

#[test]
fn a_refresh_answers_the_whole_review_at_once() {
    use crate::loader::{Inbox, OpenOptions, open};
    use bcode_code_review_models::ReviewSource;
    let fixture = fixture();
    let backend = TestBackend::default().with_provider(FakeProvider::new(fixture.root()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    // Without streaming, nothing is pushed: the whole review is the answer.
    let refreshed = runtime
        .block_on(open(
            backend.services(),
            fixture.root().to_path_buf(),
            [100, 101, 102, 103]
                .into_iter()
                .map(|number| ReviewSource {
                    id: format!("layer-{number}"),
                    kind: layer(number),
                    label: format!("#{number}"),
                    included: true,
                })
                .collect(),
            Inbox::default(),
            OpenOptions::default(),
        ))
        .expect("open")
        .expect("the whole review");
    assert!(refreshed.complete);
    assert!(
        refreshed
            .inputs
            .iter()
            .all(|input| !input.loading && !input.entries.is_empty())
    );
}

#[test]
fn step_through_reviews_show_one_pull_request_at_a_time_or_every_one() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(
        &backend,
        &fixture,
        "Step through",
        vec![layer(101), layer(102), layer(103)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    let focus = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .and_then(|review| review.document())
            .and_then(|doc| doc.focus().map(str::to_owned))
    };
    let sources_shown = |scenario: &Scenario<ReviewApp>| {
        let review = scenario.surface().review().expect("review");
        let doc = review.document().expect("document");
        (0..doc.len())
            .filter_map(|index| match doc.item(index)? {
                ReviewItem::SourceHeader(header) => Some(header.source_id.clone()),
                item => item.file().map(|file| file.source_id.clone()),
            })
            .collect::<std::collections::BTreeSet<String>>()
    };
    // By default one pull request at a time: its banner (its position in the whole stack, which
    // starts at #100), its branches, and only its files.
    assert_eq!(focus(&scenario).as_deref(), Some("source-1"));
    assert_eq!(sources_shown(&scenario), ["source-1".to_owned()].into());
    let screen = settled(&mut scenario);
    assert!(screen.contains("PR 2 of 4"), "{}", screen.text());
    assert!(
        screen.contains(&format!("{HEAD_BRANCH} ← {}", STACK_BRANCHES[0])),
        "{}",
        screen.text()
    );
    // The next pull request replaces it.
    scenario.key(".");
    settled(&mut scenario);
    assert_eq!(focus(&scenario).as_deref(), Some("source-2"));
    assert_eq!(sources_shown(&scenario), ["source-2".to_owned()].into());

    // shift+o shows every pull request, each under its banner, with a strip naming the current
    // one under the rail.
    scenario.key("shift+o");
    let screen = settled(&mut scenario);
    assert_eq!(focus(&scenario), None);
    assert_eq!(sources_shown(&scenario).len(), 4);
    assert!(
        screen.row_text(2).contains("PR 3 of 4"),
        "{}",
        screen.text()
    );
    assert!(screen.row_text(2).contains("#102"), "{}", screen.text());
    // The strip says how current the stack is, and the review keeps the stack it opened with.
    assert!(
        screen.row_text(2).contains("stack confirmed just now"),
        "{}",
        screen.text()
    );
    let snapshots = &scenario
        .surface()
        .review()
        .and_then(|review| review.workspace())
        .expect("workspace")
        .stack_snapshots;
    assert_eq!(snapshots.len(), 1, "{snapshots:?}");
    assert_eq!(snapshots[0].stack.layers.len(), 4);
    // The file panel groups files by pull request, only the current one open.
    assert!(screen.contains("▸ #101 Layer 101"), "{}", screen.text());
    assert!(screen.contains("▾ #102 Layer 102"), "{}", screen.text());
    // Then the whole stack as one diff, labeled by layer, in the same review.
    scenario.key("shift+o");
    settled(&mut scenario);
    let whole = scenario
        .surface()
        .review()
        .and_then(|review| review.workspace())
        .expect("workspace")
        .sources
        .iter()
        .find(|source| matches!(source.kind, ReviewSourceKind::Stack { .. }))
        .map(|source| source.id.clone())
        .expect("the whole stack");
    assert_eq!(focus(&scenario).as_deref(), Some(whole.as_str()));
    assert_eq!(sources_shown(&scenario), [whole].into());
    let (rail, selected) = scenario.surface().review().unwrap().rail();
    assert!(
        selected.is_some_and(|index| rail[index].starts_with("Whole stack")),
        "{rail:?}"
    );
    // And back to the pull request it left.
    scenario.key("shift+o");
    settled(&mut scenario);
    assert_eq!(focus(&scenario).as_deref(), Some("source-2"));
    scenario.key("shift+o");
    settled(&mut scenario);

    // The choice persists with the review, and reopening keeps it.
    scenario.key("q");
    settled(&mut scenario);
    let saved = stored(&backend, &fixture, &workspace.id);
    assert!(saved.presentation.expect("presentation").all_stack_layers);
    let scenario = resume(&fixture, &backend, &workspace.id);
    assert_eq!(focus(&scenario), None);
}

#[test]
fn finishing_a_pull_requests_files_points_to_the_next_one() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(
        &backend,
        &fixture,
        "Step through",
        vec![layer(101), layer(102)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    scenario.key("j");
    settled(&mut scenario);
    let mut status = String::new();
    for _ in 0..30 {
        scenario.key("v");
        settled(&mut scenario);
        status = scenario
            .surface()
            .review()
            .and_then(|review| review.status().map(str::to_owned))
            .unwrap_or_default();
        if status.contains("every file of this pull request is viewed") {
            break;
        }
    }
    assert!(status.contains(". for the next"), "{status}");
}

/// A whole-stack review of the fake stack with comments on lines of layers #102 and #103, a
/// file comment, and a review comment.
fn whole_stack_review() -> (GitFixture, Arc<TestBackend>, ReviewWorkspace) {
    let fixture = fixture();
    let backend = Arc::new(
        TestBackend::default()
            .with_provider(FakeProvider::new(fixture.root()))
            .with_publisher(FakePublisher::default()),
    );
    let workspace = create(
        &backend,
        &fixture,
        "Whole stack",
        vec![ReviewSourceKind::Stack {
            provider: FAKE_PROVIDER.to_owned(),
            repository: FAKE_REPOSITORY.to_owned(),
            top: 103,
        }],
    );
    let drafts = [
        (
            line_anchor(
                "source-1",
                &GitFixture::stack_layer_path(2),
                3,
                ReviewLineKind::Added,
            ),
            "layer two",
        ),
        (
            line_anchor(
                "source-1",
                &GitFixture::stack_layer_path(3),
                5,
                ReviewLineKind::Added,
            ),
            "layer three",
        ),
        (
            scoped_anchor(
                ReviewAnchorKind::File,
                &GitFixture::modified_path(0),
                Some("source-1"),
            ),
            "about this file",
        ),
        (
            scoped_anchor(
                ReviewAnchorKind::Review,
                bcode_code_review::document::REVIEW_LEVEL_PATH,
                None,
            ),
            "overall",
        ),
    ];
    for (anchor, body) in drafts {
        save_draft(&backend, &workspace, anchor, body);
    }
    (fixture, backend, workspace)
}

#[test]
fn whole_stack_publishes_one_review_per_layer_with_summary_fallback() {
    let (fixture, backend, workspace) = whole_stack_review();
    let layer_2 = GitFixture::stack_layer_path(2);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    // Whole-stack files and hunks carry the layer that introduced them.
    let screen = settled(&mut scenario);
    // It shows the whole stack, with its layers to switch to.
    let (rail, selected) = scenario.surface().review().unwrap().rail();
    assert!(
        selected.is_some_and(|index| rail[index].starts_with("Whole stack #100–#103")),
        "{rail:?}\n{}",
        screen.text()
    );

    scenario.key("shift+p");
    assert_eq!(publish_step(&scenario), Some(Step::Checklist));
    let Some(Modal::Publish(flow)) = scenario.surface().review().unwrap().modal() else {
        panic!("publish flow");
    };
    let labels = flow.menu_labels();
    assert!(
        labels
            .iter()
            .any(|label| label.contains("[x]") && label.contains("layer two")),
        "{labels:?}"
    );
    scenario.key("enter");
    settled(&mut scenario);
    assert_eq!(publish_step(&scenario), Some(Step::Publishers));
    // The publisher of the review's provider is preselected.
    scenario.key("enter");
    assert_eq!(publish_step(&scenario), Some(Step::Options));
    let screen = scenario.frame();
    assert!(
        screen.contains("octo/fixture#100, octo/fixture#101"),
        "{}",
        screen.text()
    );
    scenario.key("enter");
    settled(&mut scenario);
    assert_eq!(publish_step(&scenario), Some(Step::Preview));
    let Some(Modal::Publish(flow)) = scenario.surface().review().unwrap().modal() else {
        panic!("publish flow");
    };
    let bundles: Vec<(&str, usize)> = flow
        .prepared()
        .iter()
        .map(|bundle| (bundle.label.as_str(), bundle.bundle.threads.len()))
        .collect();
    assert_eq!(bundles, [("#102 Layer 102", 1), ("#103 Layer 103", 3)]);
    let screen = scenario.frame();
    assert!(
        screen.contains("Fake review of octo/fixture#102"),
        "{}",
        screen.text()
    );
    scenario.key("enter");
    assert_eq!(publish_step(&scenario), Some(Step::Confirm));
    scenario.key("enter");
    settled(&mut scenario);
    assert!(scenario.surface().review().unwrap().modal().is_none());

    let submitted = backend.publisher().unwrap().submitted();
    let targets: Vec<u64> = submitted
        .iter()
        .map(|bundle| bundle.pull_request.as_ref().unwrap().number)
        .collect();
    assert_eq!(targets, [102, 103]);
    // The layer comment reads in the layer's own diff, with its selected line.
    let two = &submitted[0].threads[0];
    assert_eq!(
        (two.anchor.file_path.as_str(), two.anchor.new_line),
        (layer_2.as_str(), Some(3))
    );
    assert!(!two.summary_only);
    // Each review is of its own layer's commit, not of the stack's top.
    for (bundle, branch) in submitted.iter().zip(&STACK_BRANCHES[1..]) {
        let head = fixture.git(&["rev-parse", branch]);
        assert_eq!(bundle.head_oid.as_deref(), Some(head.trim()), "{branch}");
    }
    assert_eq!(two.selected_lines.len(), 1);
    assert_eq!(two.selected_lines[0].kind, ReviewLineKind::Added);
    let summaries: Vec<(&str, bool)> = submitted[1]
        .threads
        .iter()
        .map(|thread| (thread.comments[0].body.as_str(), thread.summary_only))
        .collect();
    assert_eq!(
        summaries,
        [
            ("layer three", false),
            ("about this file", true),
            ("overall", true)
        ]
    );
    assert_recorded(&mut scenario, &fixture, &backend, workspace.id);
}

#[test]
fn a_failed_pull_request_returns_to_the_preview_and_retry_skips_published_ones() {
    let fixture = fixture();
    let backend = Arc::new(
        TestBackend::default()
            .with_provider(FakeProvider::new(fixture.root()))
            .with_publisher(FakePublisher::default().failing_submit_of(102)),
    );
    let workspace = create(&backend, &fixture, "Layers", vec![layer(101), layer(102)]);
    save_draft(
        &backend,
        &workspace,
        line_anchor(
            "source-1",
            &GitFixture::stack_layer_path(1),
            2,
            ReviewLineKind::Added,
        ),
        "one",
    );
    save_draft(
        &backend,
        &workspace,
        line_anchor(
            "source-2",
            &GitFixture::stack_layer_path(2),
            2,
            ReviewLineKind::Added,
        ),
        "two",
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    scenario.key("shift+p");
    scenario.key("enter");
    settled(&mut scenario);
    scenario.keys(&["enter", "enter"]);
    settled(&mut scenario);
    scenario.keys(&["enter", "enter"]);
    settled(&mut scenario);
    // #101 published, #102 failed: back at the preview with the error.
    assert_eq!(publish_step(&scenario), Some(Step::Preview));
    let Some(Modal::Publish(flow)) = scenario.surface().review().unwrap().modal() else {
        panic!("publish flow");
    };
    assert!(flow.error().is_some_and(|error| error.contains("#102")));
    assert_eq!(backend.publisher().unwrap().submitted().len(), 1);
    // Retrying submits only #102 (it fails again; #101 is not published twice).
    scenario.keys(&["enter", "enter"]);
    settled(&mut scenario);
    assert_eq!(backend.publisher().unwrap().submitted().len(), 1);
    assert!(
        scenario
            .surface()
            .review()
            .unwrap()
            .toasts()
            .contains(&"Publishing failed")
    );
}

#[test]
fn local_reviews_publish_one_bundle_with_built_in_publishers() {
    let fixture = GitFixture::generate(FixtureSpec::small());
    let backend = Arc::new(TestBackend::default());
    let workspace = create(
        &backend,
        &fixture,
        "Local",
        vec![ReviewSourceKind::LastCommit],
    );
    save_draft(
        &backend,
        &workspace,
        scoped_anchor(
            ReviewAnchorKind::Review,
            bcode_code_review::document::REVIEW_LEVEL_PATH,
            None,
        ),
        "looks good",
    );
    // A file has the resolved threads too.
    let done = scoped_anchor(
        ReviewAnchorKind::File,
        &GitFixture::modified_path(0),
        Some("source-1"),
    );
    save_draft(&backend, &workspace, done.clone(), "done");
    resolve(&backend, &workspace, done);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    scenario.key("shift+p");
    scenario.key("enter");
    settled(&mut scenario);
    let Some(Modal::Publish(flow)) = scenario.surface().review().unwrap().modal() else {
        panic!("publish flow");
    };
    // Built-in publishers only; markdown_file is preselected.
    let labels = flow.menu_labels();
    assert!(
        labels
            .iter()
            .any(|label| label.starts_with("Markdown file")),
        "{labels:?}"
    );
    scenario.key("enter");
    let output = fixture.root().join("review-export.md");
    // Options: the output path field is typed (any letter, `j`/`k` included).
    scenario.paste(&output.display().to_string());
    scenario.key("enter");
    settled(&mut scenario);
    let screen = scenario.frame();
    assert!(screen.contains("looks good"), "{}", screen.text());
    scenario.keys(&["enter", "enter"]);
    settled(&mut scenario);
    let written = std::fs::read_to_string(&output).expect("export written");
    assert!(written.contains("looks good"));
    assert!(scenario.surface().review().unwrap().modal().is_none());
    // A file nobody else reads yet: the thread is still to be published.
    let threads = checklist(&mut scenario);
    assert_eq!(threads.len(), 2, "{threads:?}");
    for thread in &threads {
        assert!(
            thread.starts_with("[x]") && thread.contains("(exported)"),
            "{threads:?}"
        );
    }
}

/// The threads of the publish flow's checklist, opened now.
fn checklist(scenario: &mut Scenario<ReviewApp>) -> Vec<String> {
    settled(scenario);
    scenario.key("shift+p");
    settled(scenario);
    let Some(Modal::Publish(flow)) = scenario.surface().review().unwrap().modal() else {
        panic!("publish flow");
    };
    flow.menu_labels()
        .into_iter()
        .filter(|label| label.starts_with('['))
        .collect()
}

/// From the checklist, publish with the defaults of the provider's own reviews.
fn publish_from_checklist(scenario: &mut Scenario<ReviewApp>) -> Screen {
    for step in ["enter", "enter", "enter", "enter", "enter"] {
        scenario.key(step);
        settled(scenario);
    }
    settled(scenario)
}

/// A provider that takes reviews of its pull requests.
fn reviewing_provider(fixture: &GitFixture) -> FakeProvider {
    use bcode_code_review_models::{ConversationCapabilities, VerdictSupport};
    FakeProvider::new(fixture.root()).with_conversation(ConversationCapabilities {
        activity: true,
        review_preview: true,
        verdicts: VerdictSupport {
            comment: true,
            approve: true,
            request_changes: true,
        },
        ..ConversationCapabilities::default()
    })
}

/// A comment on a line of layer #101 and one on a line of #102.
fn comment_on_two_layers(backend: &TestBackend, workspace: &ReviewWorkspace) {
    for (number, index, body) in [(101, 1, "one"), (102, 2, "two")] {
        let source = workspace
            .sources
            .iter()
            .find(|source| source.kind == layer(number))
            .expect("the layer's source");
        let path = GitFixture::stack_layer_path(index);
        let anchor = line_anchor(&source.id, &path, 2, ReviewLineKind::Added);
        save_draft(backend, workspace, anchor, body);
    }
}

/// A review of layers #101 and #102 that is not saved, as the app opens it.
fn unsaved_review(fixture: &GitFixture, backend: &Arc<TestBackend>) -> ReviewWorkspace {
    let entry = Entry::Sources {
        title: None,
        sources: vec![layer(101), layer(102)],
    };
    let (scenario, _) = open(fixture, backend, entry, 160, 48);
    let review = scenario.surface().review().expect("review");
    review.workspace().cloned().expect("workspace")
}

fn reviewed_pulls(backend: &TestBackend) -> Vec<u64> {
    let submitted = backend.provider().expect("provider").submitted();
    submitted.iter().map(|review| review.pull.number).collect()
}

#[test]
fn nothing_is_sent_while_any_of_the_pull_requests_moved() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(reviewing_provider(&fixture)));
    let workspace = create(&backend, &fixture, "Layers", vec![layer(101), layer(102)]);
    comment_on_two_layers(&backend, &workspace);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    let pushed = "f".repeat(40);
    backend.provider().unwrap().move_head(102, &pushed);
    checklist(&mut scenario);
    let screen = publish_from_checklist(&mut scenario);
    // The second one moved, and the first was not sent either.
    assert_eq!(publish_step(&scenario), Some(Step::Moved(1)));
    assert_eq!(reviewed_pulls(&backend), [0; 0]);
    let text = screen.text();
    assert!(
        text.contains("Nothing was published yet") && text.contains(&pushed[..12]),
        "{text}"
    );
    scenario.key("enter");
    settled(&mut scenario);
    let submitted = backend.provider().unwrap().submitted();
    assert_eq!(reviewed_pulls(&backend), [101, 102]);
    // The consent is for the one that moved.
    assert!(!submitted[0].moved_head_accepted && submitted[1].moved_head_accepted);
}

/// #102 moves while #101 is published. What went out is named, and is not published again: not in
/// the flow, not after going back, and not once the review is opened again.
fn a_review_stopped_halfway(saved: bool) {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(reviewing_provider(&fixture)));
    let workspace = if saved {
        create(&backend, &fixture, "Layers", vec![layer(101), layer(102)])
    } else {
        unsaved_review(&fixture, &backend)
    };
    comment_on_two_layers(&backend, &workspace);
    let entry = || Entry::Workspace {
        workspace: Box::new(workspace.clone()),
    };
    let (mut scenario, _) = open(&fixture, &backend, entry(), 160, 48);
    let provider = backend.provider().unwrap();
    provider.move_head_after_a_review(102, &"f".repeat(40));
    let threads = checklist(&mut scenario);
    assert_eq!(threads.len(), 2, "{threads:?}");
    assert!(
        threads.iter().all(|label| label.starts_with("[x]")),
        "{threads:?}"
    );
    let screen = publish_from_checklist(&mut scenario);
    assert_eq!(publish_step(&scenario), Some(Step::Moved(1)));
    assert_eq!(reviewed_pulls(&backend), [101]);
    assert!(
        screen.contains("Published already: #101 Layer 101"),
        "{}",
        screen.text()
    );
    // Back to the preview, and out: some are published.
    scenario.keys(&["esc", "esc"]);
    settled(&mut scenario);
    assert_eq!(publish_step(&scenario), None);

    let left = |threads: &[String]| {
        assert_eq!(threads.len(), 2, "{threads:?}");
        for label in threads {
            let sent = label.contains("one");
            assert_eq!(label.starts_with("[ ]"), sent, "{threads:?}");
            assert_eq!(label.contains("(published)"), sent, "{threads:?}");
        }
    };
    left(&checklist(&mut scenario));
    // The records outlive the app, also those of a review that is not saved.
    let (mut scenario, _) = open(&fixture, &backend, entry(), 160, 48);
    left(&checklist(&mut scenario));
    scenario.keys(&["enter"]);
    settled(&mut scenario);
    scenario.keys(&["enter"]);
    let screen = settled(&mut scenario);
    assert!(
        screen.contains("1 thread published before is left out"),
        "{}",
        screen.text()
    );
    for step in ["enter", "enter", "enter", "enter"] {
        scenario.key(step);
        settled(&mut scenario);
    }
    assert_eq!(reviewed_pulls(&backend), [101, 102]);
}

#[test]
fn what_was_published_before_a_pull_request_moved_is_not_published_twice() {
    a_review_stopped_halfway(true);
}

#[test]
fn a_review_that_is_not_saved_remembers_what_it_published() {
    a_review_stopped_halfway(false);
}

#[test]
fn another_thread_where_one_was_published_is_still_to_publish() {
    use crate::notes::{LoadedNotes, ReviewNotes};
    use bcode_code_review_models::{DraftComment, ReviewPublishRecord};
    let anchor = line_anchor("source-1", "a.rs", 2, ReviewLineKind::Added);
    let draft = |id: &str, at: u64| DraftComment {
        comment_id: id.to_owned(),
        thread_id: format!("thread-{id}"),
        anchor: anchor.clone(),
        body: id.to_owned(),
        created_at_ms: at,
        updated_at_ms: at,
        session_id: None,
        resolved_at_ms: None,
        thread_kind: bcode_code_review_models::ReviewThreadKind::default(),
        severity: bcode_code_review_models::ReviewThreadSeverity::default(),
    };
    let record = ReviewPublishRecord {
        id: "r".to_owned(),
        workspace_id: None,
        review_id: "review".to_owned(),
        publisher_id: "review_source:fake".to_owned(),
        submitted: true,
        published_thread_anchors: vec![anchor.clone()],
        published_thread_ids: Vec::new(),
        output: None,
        message: String::new(),
        created_at_ms: 20,
    };
    let load = |record: ReviewPublishRecord| {
        let mut notes = ReviewNotes::default();
        notes.load(LoadedNotes {
            drafts: vec![
                draft("before", 10),
                draft("left-out", 15),
                draft("after", 30),
            ],
            published: vec![record],
            ..LoadedNotes::default()
        });
        notes
    };
    // A record without ids knows its threads by place only.
    let notes = load(record.clone());
    assert!(notes.is_sent("thread-before") && notes.is_sent("thread-left-out"));
    assert!(!notes.is_sent("thread-after") && !notes.is_published("thread-after"));
    // One with ids tells the threads on a line apart.
    let mut notes = load(ReviewPublishRecord {
        published_thread_ids: vec!["thread-before".to_owned()],
        ..record
    });
    assert!(notes.is_sent("thread-before") && notes.is_published("thread-before"));
    for other in ["thread-left-out", "thread-after"] {
        assert!(
            !notes.is_sent(other) && !notes.is_published(other),
            "{other}"
        );
    }
    // Sent just now, before a record is read; a thread started later can have the same id.
    notes.note_sent(["thread-left-out", "thread-after"].map(str::to_owned), 20);
    assert!(notes.is_sent("thread-left-out") && !notes.is_sent("thread-after"));
}

/// Resolve the thread at `anchor`.
fn resolve(backend: &TestBackend, workspace: &ReviewWorkspace, anchor: DraftAnchor) {
    let scope = NoteScope::for_workspace(workspace);
    let _: bcode_code_review_models::ResolveThreadResponse =
        backend.call_now(bcode_code_review_models::ResolveThreadRequest {
            repo_path: scope.repo_path.display().to_string(),
            target: scope.target,
            scope: scope.scope,
            anchor,
            thread_id: None,
            resolved: true,
        });
}

#[test]
fn a_resolved_thread_that_the_review_leaves_out_is_not_recorded_as_published() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(reviewing_provider(&fixture)));
    let workspace = create(&backend, &fixture, "Layers", vec![layer(101), layer(102)]);
    comment_on_two_layers(&backend, &workspace);
    let source = workspace
        .sources
        .iter()
        .find(|source| source.kind == layer(101))
        .expect("the layer's source");
    let settled_line = line_anchor(
        &source.id,
        &GitFixture::stack_layer_path(1),
        1,
        ReviewLineKind::Added,
    );
    save_draft(&backend, &workspace, settled_line.clone(), "settled");
    resolve(&backend, &workspace, settled_line);
    let marks = |threads: &[String]| {
        assert_eq!(threads.len(), 3, "{threads:?}");
        for label in threads {
            let resolved = label.contains("settled");
            assert_eq!(label.contains("(resolved)"), resolved, "{threads:?}");
            assert_eq!(label.starts_with("[x]"), resolved, "{threads:?}");
            assert_eq!(label.contains("(published)"), !resolved, "{threads:?}");
            assert!(!label.contains("(exported)"), "{threads:?}");
        }
    };
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    checklist(&mut scenario);
    publish_from_checklist(&mut scenario);
    assert_eq!(reviewed_pulls(&backend), [101, 102]);
    marks(&checklist(&mut scenario));
    // Nor by the records, which name the threads that went out.
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    marks(&checklist(&mut scenario));
    let records: ListPublishRecordsResponse = backend.call_now(ListPublishRecordsRequest {
        repo_path: fixture.root().display().to_string(),
        workspace_id: workspace.id,
    });
    for record in &records.records {
        assert_eq!(record.published_thread_ids.len(), 1, "{record:?}");
        assert_eq!(record.published_thread_anchors.len(), 1, "{record:?}");
    }
}

#[test]
fn a_plugin_publisher_is_told_that_the_reviewer_accepted_a_moved_pull_request() {
    let fixture = fixture();
    let backend = Arc::new(
        TestBackend::default()
            .with_provider(FakeProvider::new(fixture.root()))
            .with_publisher(FakePublisher::default()),
    );
    let workspace = create(&backend, &fixture, "Layers", vec![layer(101), layer(102)]);
    comment_on_two_layers(&backend, &workspace);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    backend.provider().unwrap().move_head(102, &"f".repeat(40));
    checklist(&mut scenario);
    publish_from_checklist(&mut scenario);
    assert_eq!(publish_step(&scenario), Some(Step::Moved(1)));
    assert_eq!(backend.publisher().unwrap().requests(), []);
    scenario.key("enter");
    settled(&mut scenario);
    let accepted: Vec<(u64, bool)> = backend
        .publisher()
        .unwrap()
        .requests()
        .iter()
        .map(|request| {
            let target = request.bundle.pull_request.as_ref().expect("target");
            (target.number, request.moved_head_accepted)
        })
        .collect();
    assert_eq!(accepted, [(101, false), (102, true)]);
}

#[test]
fn a_review_saved_after_publishing_remembers_what_it_published() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(reviewing_provider(&fixture)));
    let workspace = unsaved_review(&fixture, &backend);
    comment_on_two_layers(&backend, &workspace);
    let entry = Entry::Workspace {
        workspace: Box::new(workspace),
    };
    let (mut scenario, _) = open(&fixture, &backend, entry, 160, 48);
    checklist(&mut scenario);
    publish_from_checklist(&mut scenario);
    assert_eq!(reviewed_pulls(&backend), [101, 102]);
    scenario.key("ctrl+s");
    settled(&mut scenario);
    let saved = scenario
        .surface()
        .review()
        .and_then(|review| review.workspace())
        .expect("workspace")
        .id
        .clone();
    let mut scenario = resume(&fixture, &backend, &saved);
    let threads = checklist(&mut scenario);
    assert_eq!(threads.len(), 2, "{threads:?}");
    assert!(
        threads.iter().all(|label| label.starts_with("[ ]")),
        "{threads:?}"
    );
}

/// Two imported threads: one mapped exactly onto line 2 of `added`, one not mappable.
fn imported_threads(added: &str) -> Vec<ExternalReviewThread> {
    let identity = |id: &str| ExternalReviewIdentity {
        provider_id: "fake".to_owned(),
        external_id: id.to_owned(),
        url: None,
    };
    let comment = |id: &str, author: &str, body: &str| ExternalReviewComment {
        identity: identity(id),
        author: None,
        author_label: Some(author.to_owned()),
        body: body.to_owned(),
        created_at_ms: None,
        updated_at_ms: None,
    };
    vec![
        ExternalReviewThread {
            identity: identity("t1"),
            state: ExternalReviewThreadState::Open,
            mapping: ExternalReviewAnchorMapping {
                status: ExternalAnchorMappingStatus::Exact,
                anchor: Some(line_anchor("source-1", added, 2, ReviewLineKind::Added)),
                message: None,
            },
            comments: vec![
                comment("c1", "octocat", "Why this line?"),
                comment("c2", "hubot", "Because."),
            ],
        },
        ExternalReviewThread {
            identity: identity("t2"),
            state: ExternalReviewThreadState::Outdated,
            mapping: ExternalReviewAnchorMapping {
                status: ExternalAnchorMappingStatus::Unmappable,
                anchor: None,
                message: Some("file is not present in the current review".to_owned()),
            },
            comments: vec![comment("c3", "octocat", "Old remark")],
        },
    ]
}

#[test]
fn imported_threads_show_read_only_inline_and_in_the_threads_panel() {
    let fixture = GitFixture::generate(FixtureSpec::small());
    let added = GitFixture::added_path(0);
    let threads = imported_threads(&added);
    let backend = Arc::new(
        TestBackend::default().with_publisher(FakePublisher::default().with_threads(threads)),
    );
    let workspace = create(
        &backend,
        &fixture,
        "Imported",
        vec![ReviewSourceKind::BranchCompare {
            base_branch: crate::testing::fixture::BASE_BRANCH.to_owned(),
            head_branch: crate::testing::fixture::HEAD_BRANCH.to_owned(),
            merge_base: true,
        }],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    scenario.key("shift+i");
    settled(&mut scenario);
    scenario.key("enter");
    scenario.key("enter");
    settled(&mut scenario);
    let review = scenario.surface().review().unwrap();
    assert!(review.modal().is_none());
    assert!(
        review
            .toasts()
            .contains(&"Imported 2 external review threads")
    );
    assert_eq!(review.notes().external_count(), 2);
    let request = &backend.publisher().unwrap().imports()[0];
    assert!(
        request
            .files
            .iter()
            .any(|file| file.new_path.as_deref() == Some(added.as_str()))
    );
    // The unmappable thread is review-level; the mapped one sits under its line.
    let doc = review.document().unwrap();
    let threads: Vec<&str> = (0..doc.len())
        .filter_map(|index| match doc.item(index)? {
            ReviewItem::Thread(thread) => Some(thread.thread_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(threads.len(), 2, "{threads:?}");
    assert!(threads.iter().all(|id| id.starts_with("external:")));
    // Read-only: editing an imported thread is refused.
    scenario.key(")");
    settled(&mut scenario);
    assert!(matches!(cursor(&scenario), Some(ItemKey::Thread { .. })));
    scenario.key("i");
    assert!(
        scenario
            .surface()
            .review()
            .unwrap()
            .status()
            .is_some_and(|status| status.contains("read-only"))
    );
    let screen = scenario.frame();
    assert!(screen.contains("imported"), "{}", screen.text());
    assert!(screen.contains("not in this review"), "{}", screen.text());
    // The threads panel lists them.
    scenario.key("shift+t");
    let screen = settled(&mut scenario);
    assert!(screen.contains("imported fake"), "{}", screen.text());
    // The snapshot is saved and shows again on reopen.
    let imports: ListExternalReviewImportsResponse =
        backend.call_now(ListExternalReviewImportsRequest {
            repo_path: fixture.root().display().to_string(),
            workspace_id: workspace.id.clone(),
        });
    assert_eq!(imports.records.len(), 1);
    assert_eq!(imports.records[0].importer_id, FAKE_IMPORTER);
    let mut scenario = Scenario::new(
        app(
            &fixture,
            &backend,
            Entry::Resume {
                workspace_id: Some(workspace.id),
            },
        ),
        160,
        48,
    );
    settled(&mut scenario);
    assert_eq!(
        scenario
            .surface()
            .review()
            .unwrap()
            .notes()
            .external_count(),
        2
    );
}

/// One publish record per pull request; publishing completes the pass and marks the threads.
fn assert_recorded(
    scenario: &mut Scenario<ReviewApp>,
    fixture: &GitFixture,
    backend: &TestBackend,
    workspace_id: String,
) {
    // One record per pull request; publishing completes the pass.
    let records: ListPublishRecordsResponse = backend.call_now(ListPublishRecordsRequest {
        repo_path: fixture.root().display().to_string(),
        workspace_id,
    });
    assert_eq!(records.records.len(), 2);
    assert_eq!(records.records[1].published_thread_anchors.len(), 3);
    let review = scenario.surface().review().unwrap();
    assert!(review.toasts().contains(&"Review published"));
    assert!(
        review
            .workspace()
            .unwrap()
            .reviewed_revisions
            .contains_key("source-1")
    );
    let screen = settled(scenario);
    assert!(screen.contains("published"), "{}", screen.text());
}

#[test]
fn excluded_threads_stay_out_and_option_fields_take_every_letter() {
    let fixture = GitFixture::generate(FixtureSpec::small());
    let backend = Arc::new(TestBackend::default());
    let workspace = create(
        &backend,
        &fixture,
        "Local",
        vec![ReviewSourceKind::LastCommit],
    );
    // Two threads: one about the review, one about a file.
    save_draft(
        &backend,
        &workspace,
        scoped_anchor(
            ReviewAnchorKind::Review,
            bcode_code_review::document::REVIEW_LEVEL_PATH,
            None,
        ),
        "keep this",
    );
    save_draft(
        &backend,
        &workspace,
        scoped_anchor(ReviewAnchorKind::File, &GitFixture::modified_path(0), None),
        "drop this",
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    scenario.key("shift+p");
    settled(&mut scenario);
    assert_eq!(publish_step(&scenario), Some(Step::Checklist));
    let toggled = |scenario: &Scenario<ReviewApp>| {
        let Some(Modal::Publish(flow)) = scenario.surface().review().unwrap().modal() else {
            panic!("publish flow");
        };
        flow.menu_labels()
            .into_iter()
            .filter(|label| label.starts_with("[ ]"))
            .collect::<Vec<_>>()
    };
    // `space` toggles the focused thread; move down until "drop this" is excluded.
    for _ in 0..4 {
        scenario.key("space");
        if toggled(&scenario)
            .iter()
            .any(|label| label.contains("drop this"))
        {
            break;
        }
        scenario.key("space");
        scenario.key("down");
    }
    let excluded = toggled(&scenario);
    assert_eq!(excluded.len(), 1, "{excluded:?}");
    assert!(excluded[0].contains("drop this"), "{excluded:?}");
    scenario.key("enter");
    settled(&mut scenario);
    assert_eq!(publish_step(&scenario), Some(Step::Publishers));
    scenario.key("enter");
    assert_eq!(publish_step(&scenario), Some(Step::Options));
    // Letters that move selections elsewhere (`j`, `k`, `q`) type into the path field.
    scenario.paste(&format!("{}/", fixture.root().display()));
    scenario.keys(&["j", "k", "q", ".", "m", "d"]);
    scenario.key("enter");
    settled(&mut scenario);
    assert_eq!(publish_step(&scenario), Some(Step::Preview));
    scenario.keys(&["enter", "enter"]);
    settled(&mut scenario);
    let written = std::fs::read_to_string(fixture.root().join("jkq.md")).expect("export written");
    assert!(written.contains("keep this"), "{written}");
    assert!(!written.contains("drop this"), "{written}");
}

/// Add a commit adding `path` to `branch` of `fixture`, dated now (the fixture dates its own
/// commits in the past), through a temporary worktree.
pub(super) fn push_to(fixture: &GitFixture, branch: &str, path: &str) {
    let worktree = tempfile::tempdir().expect("worktree dir");
    let checkout = worktree.path().join("checkout");
    let now = format!(
        "@{} +0000",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs()
    );
    let git = |dir: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_AUTHOR_DATE", &now)
            .env("GIT_COMMITTER_DATE", &now)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(
        fixture.root(),
        &[
            "worktree",
            "add",
            "-q",
            checkout.to_str().expect("path"),
            branch,
        ],
    );
    std::fs::write(checkout.join(path), "pushed later\n").expect("write");
    git(&checkout, &["add", path]);
    git(&checkout, &["commit", "-q", "-m", "pushed later"]);
    git(
        fixture.root(),
        &[
            "worktree",
            "remove",
            "--force",
            checkout.to_str().expect("path"),
        ],
    );
}

#[test]
fn the_stack_history_shows_a_push_and_compares_what_it_changed_in_place() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(
        &backend,
        &fixture,
        "History",
        vec![layer(101), layer(102), layer(103)],
    );
    // Opening the review records each layer's version; then the top layer is pushed again.
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    push_to(&fixture, STACK_BRANCHES[2], "pushed-later.txt");

    scenario.key("shift+b");
    let screen = settled(&mut scenario);
    assert!(screen.contains("Stack history"), "{}", screen.text());
    // One push since the stack was first seen: it changed the top layer only.
    assert!(screen.contains("#103 changed"), "{}", screen.text());

    // The top layer (the stack's fourth, #100 to #103), from before the push to now: compared
    // in this review, which stays open.
    for _ in 0..3 {
        scenario.key("down");
    }
    scenario.key("enter");
    let screen = settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Review);
    let review = scenario.surface().review().expect("the same review");
    assert!(!review.is_transient());
    assert_eq!(
        review.workspace().map(|workspace| workspace.id.clone()),
        Some(workspace.id)
    );
    assert!(
        review
            .comparing()
            .picks()
            .keys()
            .any(|pull| pull.number == 103)
    );
    // The push added one file to #103: its tab says so.
    let (rail, _) = scenario.surface().review().unwrap().rail();
    assert!(
        rail.iter()
            .any(|tab| tab.starts_with("#103 Layer 103") && tab.contains("● +1")),
        "{rail:?}"
    );
    assert!(!screen.contains("Stack history"), "{}", screen.text());

    // Closing goes home, not to another review.
    scenario.key("q");
    settled(&mut scenario);
    assert!(scenario.surface().review().is_none());
}

#[test]
fn files_several_layers_change_are_listed_and_each_jumps_to_its_layer() {
    use crate::testing::fixture::STACK_SHARED_FILE;
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(
        &backend,
        &fixture,
        "Overlaps",
        vec![layer(101), layer(102), layer(103)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let run = |scenario: &mut Scenario<ReviewApp>, command: &str| {
        scenario.key(":");
        scenario.paste(command);
        scenario.key("enter");
        settled(scenario)
    };
    let screen = run(&mut scenario, "files several layers");
    assert!(
        screen.contains("Files several layers change"),
        "{}",
        screen.text()
    );
    assert!(
        screen.contains(&format!("{STACK_SHARED_FILE}: ")),
        "{}",
        screen.text()
    );
    // The first layer listed for the shared file: entering it shows that layer, at that file.
    scenario.key("enter");
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    let file = review
        .cursor()
        .and_then(|key| key.file())
        .expect("a file at the cursor");
    assert_eq!(file.path, STACK_SHARED_FILE);

    // The same file through the stack lists every layer that changes it.
    let screen = run(&mut scenario, "this file through the stack");
    assert!(
        screen.contains("This file through the stack"),
        "{}",
        screen.text()
    );
    assert!(
        screen.contains(&format!("{STACK_SHARED_FILE}: changed by")),
        "{}",
        screen.text()
    );
}

#[test]
fn refresh_follows_remote_stack_growth_without_local_git_changes() {
    let fixture = fixture();
    let provider = FakeProvider::new(fixture.root());
    provider.close(103);
    let backend = Arc::new(TestBackend::default().with_provider(provider));
    let workspace = create(&backend, &fixture, "Follow stack", vec![layer(102)]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let before = stored(&backend, &fixture, &workspace.id);
    // Three layers and the whole stack.
    assert_eq!(before.sources.len(), 4);
    let kept = before
        .sources
        .iter()
        .find(|source| source.kind == layer(102))
        .unwrap()
        .clone();
    let head = fixture.git(&["rev-parse", "HEAD"]);
    backend.provider().unwrap().reopen(103);
    scenario.key("r");
    settled(&mut scenario);
    let after = stored(&backend, &fixture, &workspace.id);
    let numbers: Vec<_> = after
        .sources
        .iter()
        .filter_map(|source| match source.kind {
            ReviewSourceKind::StackLayer { number, .. } => Some(number),
            _ => None,
        })
        .collect();
    assert_eq!(numbers, [100, 101, 102, 103]);
    assert!(after.sources.contains(&kept));
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(
        scenario
            .surface()
            .review()
            .unwrap()
            .document()
            .unwrap()
            .groups()
            .count(),
        5
    );
}

#[test]
fn a_step_through_review_follows_its_stack_when_layers_were_closed() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    // Saved before a restack: #999 has since been closed; the stack is now #100 to #103.
    let workspace = create(
        &backend,
        &fixture,
        "Step through",
        vec![layer(101), layer(999), layer(102)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    // The notice comes once the stack is known and the review opened again with its layers.
    let mut screen = settled(&mut scenario);
    for _ in 0..3 {
        if screen.contains("The stack changed") {
            break;
        }
        screen = settled(&mut scenario);
    }
    // One notice of what changed, no failure.
    assert!(screen.contains("The stack changed"), "{}", screen.text());
    assert!(
        screen.contains("#999 closed or merged"),
        "{}",
        screen.text()
    );
    assert!(!screen.contains("could not be opened"), "{}", screen.text());
    assert!(!screen.contains("source-"), "{}", screen.text());
    // The review now has the stack's layers, in its order, and keeps the ones it had.
    let numbers: Vec<u64> = stored(&backend, &fixture, &workspace.id)
        .sources
        .iter()
        .filter_map(|source| match source.kind {
            ReviewSourceKind::StackLayer { number, .. } => Some(number),
            _ => None,
        })
        .collect();
    assert_eq!(numbers, [100, 101, 102, 103]);
    let kept = stored(&backend, &fixture, &workspace.id);
    assert_eq!(kept.sources[1].id, "source-1");
}

/// Saving an unsaved stack review keeps its whole record: the stack it confirmed and what the
/// reviewer marked while the save ran, on screen and in the store.
#[test]
fn saving_an_unsaved_stack_review_keeps_its_stack_and_marks_made_while_saving() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let entry = Entry::Sources {
        title: None,
        sources: vec![layer(101), layer(102)],
    };
    let (mut scenario, _) = open(&fixture, &backend, entry, 140, 40);
    let workspace = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .and_then(|review| review.workspace())
            .cloned()
            .expect("workspace")
    };
    assert_eq!(
        workspace(&scenario).id,
        crate::entry::TRANSIENT_WORKSPACE_ID
    );
    assert_eq!(workspace(&scenario).stack_snapshots.len(), 1);
    assert_eq!(workspace(&scenario).viewed_files, Vec::<String>::new());
    // Save, and mark the file under the cursor viewed before the save has run.
    scenario.key("n");
    settled(&mut scenario);
    scenario.key("ctrl+s");
    scenario.key("v");
    settled(&mut scenario);
    let review = workspace(&scenario);
    assert_ne!(review.id, crate::entry::TRANSIENT_WORKSPACE_ID);
    assert_eq!(review.stack_snapshots.len(), 1, "{review:?}");
    assert_eq!(review.viewed_files.len(), 1, "{review:?}");
    let saved = stored(&backend, &fixture, &review.id);
    assert_eq!(saved.stack_snapshots, review.stack_snapshots);
    assert_eq!(saved.viewed_files, review.viewed_files);
}
