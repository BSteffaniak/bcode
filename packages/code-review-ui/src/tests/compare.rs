//! Comparisons in the app: a stack review reopened after a push compares each layer with what
//! the reviewer last looked at, in place, and switches between the full change and only what
//! changed; looks are recorded as the reviewer works.

use super::app::{create, fixture, settled};
use super::publish::{layer, push_to, resume};
use crate::app::ReviewApp;
use crate::testing::backend::TestBackend;
use crate::testing::fake_provider::{FAKE_PROVIDER, FAKE_REPOSITORY, FakeProvider};
use crate::testing::fixture::{GitFixture, STACK_BRANCHES};
use crate::testing::harness::Scenario;
use crate::testing::harness::Screen;
use bcode_code_review::document::{CompareView, FileKey, ReviewDocument};
use bcode_code_review_models::{
    DeltaKind, FileSince, LayerLook, ListLayerLooksRequest, ListLayerLooksResponse, LookKind,
};
use bmux_tui::event::{MouseButton, MouseEventKind};
use std::sync::Arc;

fn document(scenario: &Scenario<ReviewApp>) -> &ReviewDocument {
    scenario
        .surface()
        .review()
        .and_then(|review| review.document())
        .expect("a document")
}

/// The source id of the group reviewing layer `number`.
fn source_of(doc: &ReviewDocument, number: u64) -> String {
    doc.groups()
        .find(|group| {
            group
                .stack
                .and_then(|stack| stack.stack.layers.last())
                .is_some_and(|layer| layer.number == number)
        })
        .map(|group| group.source.source_id.clone())
        .expect("a layer source")
}

fn kind_of(doc: &ReviewDocument, number: u64) -> Option<DeltaKind> {
    doc.comparison(&source_of(doc, number))
        .and_then(|comparison| comparison.delta.as_ref())
        .map(|delta| delta.kind)
}

fn looks(backend: &TestBackend, fixture: &GitFixture) -> Vec<LayerLook> {
    let listed: ListLayerLooksResponse = backend.call_now(ListLayerLooksRequest {
        repo_path: fixture.root().to_path_buf(),
        provider: FAKE_PROVIDER.to_owned(),
        repository: FAKE_REPOSITORY.to_owned(),
        numbers: vec![101, 102, 103],
    });
    listed.looks
}

#[test]
fn a_reopened_stack_compares_each_layer_with_what_was_looked_at_in_place() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(
        &backend,
        &fixture,
        "Compare",
        vec![layer(101), layer(102), layer(103)],
    );
    // First visit: nothing looked at yet, so nothing is compared; completing the pass records
    // a look at every layer.
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    assert!(!scenario.surface().review().unwrap().comparing().active());
    scenario.key("shift+m");
    scenario.key("q");
    settled(&mut scenario);
    let passes = looks(&backend, &fixture);
    assert_eq!(
        passes
            .iter()
            .filter(|look| look.kind == LookKind::Pass)
            .count(),
        3,
        "{passes:?}"
    );

    // The top layer is pushed again; the others stay.
    push_to(&fixture, STACK_BRANCHES[2], "pushed-later.txt");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let doc = document(&scenario);
    assert_eq!(kind_of(doc, 101), Some(DeltaKind::Unchanged));
    assert_eq!(kind_of(doc, 102), Some(DeltaKind::Unchanged));
    assert_eq!(kind_of(doc, 103), Some(DeltaKind::Changed));
    let top = source_of(doc, 103);
    let pushed = FileKey::new(top.clone(), None, "pushed-later.txt");
    assert!(matches!(
        doc.file_since(&pushed),
        Some(FileSince::New { .. })
    ));
    let progress = doc.viewed_progress();
    let files: Vec<_> = doc.file_keys().cloned().collect();

    // shift+l shows only what changed, in the same document, and back.
    scenario.key("shift+l");
    settled(&mut scenario);
    let doc = document(&scenario);
    assert_eq!(
        doc.comparison(&top).map(|comparison| comparison.view),
        Some(CompareView::Changes)
    );
    assert!(doc.file_shows_changes(&pushed));
    assert_eq!(doc.file_keys().cloned().collect::<Vec<_>>(), files);
    assert_eq!(doc.viewed_progress(), progress);
    scenario.key("shift+l");
    settled(&mut scenario);
    let doc = document(&scenario);
    assert!(!doc.file_shows_changes(&pushed));
    assert_eq!(doc.viewed_progress(), progress);
}

#[test]
fn marking_a_file_viewed_records_a_look_and_a_reopen_shows_nothing_new() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(&backend, &fixture, "Looks", vec![layer(101)]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("n");
    scenario.key("v");
    scenario.key("q");
    settled(&mut scenario);
    let recorded = looks(&backend, &fixture);
    assert!(
        recorded
            .iter()
            .any(|look| look.number == 101 && look.kind == LookKind::Viewed),
        "{recorded:?}"
    );
    // The layer did not move since: reopened, it is unchanged since the reviewer looked.
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    assert_eq!(
        kind_of(document(&scenario), 101),
        Some(DeltaKind::Unchanged)
    );
}

/// Edit the bottom layer (#101) and restack the two above it onto it, as a stack tool does:
/// #101 changes, #102 and #103 are only rebased.
fn restack(fixture: &GitFixture) {
    let worktree = tempfile::tempdir().expect("worktree dir");
    let checkout = worktree.path().join("checkout");
    let now = format!(
        "@{} +0000",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs()
    );
    let git = |dir: &std::path::Path, args: &[&str]| -> String {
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
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    let old: Vec<String> = STACK_BRANCHES
        .iter()
        .map(|branch| git(fixture.root(), &["rev-parse", branch]))
        .collect();
    let path = checkout.to_str().expect("path");
    git(
        fixture.root(),
        &["worktree", "add", "-q", path, STACK_BRANCHES[0]],
    );
    std::fs::write(
        checkout.join("restacked.txt"),
        "edited in the bottom layer\n",
    )
    .expect("write");
    git(&checkout, &["add", "restacked.txt"]);
    git(&checkout, &["commit", "-q", "-m", "edit the bottom layer"]);
    for index in 1..STACK_BRANCHES.len() {
        git(
            &checkout,
            &[
                "rebase",
                "-q",
                "--onto",
                STACK_BRANCHES[index - 1],
                &old[index - 1],
                STACK_BRANCHES[index],
            ],
        );
    }
    git(fixture.root(), &["worktree", "remove", "--force", path]);
}

/// A three-layer review looked at (a completed pass), then restacked, reopened.
pub(super) fn reopened_after_a_restack(
    backend: TestBackend,
) -> (GitFixture, Arc<TestBackend>, String, Scenario<ReviewApp>) {
    let fixture = fixture();
    // This scenario exercises a three-layer stack after the trunk-facing PR merged.
    let provider = FakeProvider::new(fixture.root());
    provider.close(100);
    let backend = Arc::new(backend.with_provider(provider));
    let workspace = create(
        &backend,
        &fixture,
        "Restacked",
        vec![layer(101), layer(102), layer(103)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+m");
    scenario.key("q");
    settled(&mut scenario);
    restack(&fixture);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    (fixture, backend, workspace.id, scenario)
}

fn run(scenario: &mut Scenario<ReviewApp>, command: &str) -> Screen {
    scenario.key(":");
    scenario.paste(command);
    scenario.key("enter");
    settled(scenario)
}

#[test]
fn a_restacked_stack_reopens_with_the_banner_its_badges_and_rebased_layers_collapsed() {
    let (_fixture, _backend, id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let screen = settled(&mut scenario);
    let doc = document(&scenario);
    assert_eq!(kind_of(doc, 101), Some(DeltaKind::Changed));
    assert_eq!(kind_of(doc, 102), Some(DeltaKind::RebasedOnly));
    assert_eq!(kind_of(doc, 103), Some(DeltaKind::RebasedOnly));
    let review = scenario.surface().review().expect("review");
    assert!(review.comparing().banner_shown());
    assert_eq!(review.comparing().view(), CompareView::Full);
    // The comparison row, the banner, and the badges, in the same review.
    assert!(
        screen.contains("Changes since: [you last looked"),
        "{}",
        screen.text()
    );
    assert!(
        screen.contains("1 of 3 PRs changed · 2 rebased only"),
        "{}",
        screen.text()
    );
    assert!(
        screen.contains("Changed since you looked"),
        "{}",
        screen.text()
    );
    // Rebased-only layers say so on their tabs.
    let (rail, _) = scenario.surface().review().unwrap().rail();
    assert!(
        rail.iter().filter(|tab| tab.contains("○ rebased")).count() == 2,
        "{rail:?}"
    );
    // The new file of the edited layer is new since the baseline.
    let bottom = source_of(doc, 101);
    let edited = FileKey::new(bottom.clone(), None, "restacked.txt");
    assert!(matches!(
        doc.file_since(&edited),
        Some(FileSince::New { .. })
    ));
    // A rebased-only layer shows no files until asked.
    let rebased = source_of(doc, 102);
    assert!(!doc.compare_files_shown(&rebased));
    assert_eq!(
        review.workspace().map(|workspace| workspace.id.clone()),
        Some(id)
    );

    // The edited layer's file headers say in which pushes each file changed.
    let edited_versions = (0..doc.len()).find_map(|index| match doc.item(index) {
        Some(bcode_code_review::document::ReviewItem::FileHeader(header))
            if header.file.path == "restacked.txt" =>
        {
            Some(header.versions)
        }
        _ => None,
    });
    assert!(
        matches!(edited_versions, Some(Some(versions)) if versions.changed_in == 1),
        "{edited_versions:?}"
    );
    // Only what changed, and back: the same files, the same viewed progress.
    let files: Vec<_> = doc.file_keys().cloned().collect();
    let progress = doc.viewed_progress();
    scenario.key("shift+l");
    settled(&mut scenario);
    let doc = document(&scenario);
    assert!(doc.file_shows_changes(&edited) || doc.file_since(&edited).is_some());
    assert_eq!(
        doc.comparison(&bottom).map(|c| c.view),
        Some(CompareView::Changes)
    );
    assert_eq!(doc.file_keys().cloned().collect::<Vec<_>>(), files);
    assert_eq!(doc.viewed_progress(), progress);
    scenario.key("shift+l");
    settled(&mut scenario);
    assert_eq!(document(&scenario).viewed_progress(), progress);
}

#[test]
fn the_baseline_control_compares_with_other_baselines_in_place() {
    use bcode_code_review_models::ReviewCompareBaseline;
    let (_fixture, _backend, id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    // `b` opens the control's menu.
    scenario.key("b");
    let screen = settled(&mut scenario);
    assert!(screen.contains("Show changes since"), "{}", screen.text());
    assert!(screen.contains("◉ you last looked"), "{}", screen.text());
    scenario.key("escape");
    settled(&mut scenario);
    // Full change: nothing compared, no banner, the same review.
    let screen = run(&mut scenario, "Compare: full change");
    let review = scenario.surface().review().expect("review");
    assert!(!review.comparing().active());
    assert_eq!(review.comparing().baseline(), ReviewCompareBaseline::Off);
    assert!(
        screen.contains("Changes since: [full change"),
        "{}",
        screen.text()
    );
    assert_eq!(
        review.workspace().map(|workspace| workspace.id.clone()),
        Some(id)
    );
    // Back to what was last looked at.
    run(&mut scenario, "Compare: with what you last looked at");
    let doc = document(&scenario);
    assert_eq!(kind_of(doc, 101), Some(DeltaKind::Changed));

    // The previous push, from the menu: each layer before the restack.
    scenario.key("b");
    settled(&mut scenario);
    let menu = settled(&mut scenario);
    assert!(menu.contains("○ the previous push"), "{}", menu.text());
    scenario.key("escape");
    {
        let screen = run(&mut scenario, "Compare pushes of the stack");
        assert!(screen.contains("pushes:"), "{}", screen.text());
        scenario.key("enter");
        let screen = settled(&mut scenario);
        let review = scenario.surface().review().expect("review");
        assert!(
            matches!(
                review.comparing().baseline(),
                ReviewCompareBaseline::Between { .. }
            ),
            "{:?}",
            review.comparing().baseline()
        );
        assert!(screen.contains(" now"), "{}", screen.text());
        assert_eq!(kind_of(document(&scenario), 101), Some(DeltaKind::Changed));
    }
    // The choice is kept for the next open.
    scenario.key("q");
    settled(&mut scenario);
}

#[test]
fn a_version_of_one_pull_request_is_compared_in_place_and_an_older_one_is_read_only() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(&backend, &fixture, "Versions", vec![layer(101), layer(102)]);
    // Three versions of #101, each seen by an open.
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("q");
    settled(&mut scenario);
    for path in ["second.txt", "third.txt"] {
        push_to(&fixture, STACK_BRANCHES[0], path);
        let mut scenario = resume(&fixture, &backend, &workspace.id);
        settled(&mut scenario);
        scenario.key("q");
        settled(&mut scenario);
    }
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let screen = run(&mut scenario, "Compare versions of this pull request");
    assert!(screen.contains("Versions of #101"), "{}", screen.text());
    let Some(crate::surface::Modal::Versions(picker)) = scenario
        .surface()
        .review()
        .and_then(|review| review.modal())
    else {
        panic!("the version picker: {}", screen.text());
    };
    let versions = picker.layer().versions.len();
    assert!(versions >= 3, "{:?}", picker.rows());
    // From the version before the newest to now.
    scenario.key("down");
    scenario.key("enter");
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(picked(review, 101));
    let doc = document(&scenario);
    assert_eq!(kind_of(doc, 101), Some(DeltaKind::Changed));
    let top = source_of(doc, 101);
    let third = FileKey::new(top.clone(), None, "third.txt");
    assert!(matches!(
        doc.file_since(&third),
        Some(FileSince::New { .. })
    ));
    assert!(!doc.file_is_historical(&third));
    assert_eq!(
        review.workspace().map(|workspace| workspace.id.clone()),
        Some(workspace.id)
    );

    // The pull request's file headers say in which pushes each file changed.
    let doc = document(&scenario);
    let headers: Vec<_> = (0..doc.len())
        .filter_map(|index| match doc.item(index) {
            Some(bcode_code_review::document::ReviewItem::FileHeader(header)) => {
                Some((header.file.path.clone(), header.versions))
            }
            _ => None,
        })
        .collect();
    let third_versions = headers
        .iter()
        .find(|(path, _)| path == "third.txt")
        .and_then(|(_, versions)| *versions);
    assert!(
        third_versions.is_some_and(|versions| versions.changed_in == 1 && versions.steps >= 2),
        "{headers:?}"
    );
    let screen = settled(&mut scenario);
    assert!(screen.contains("changed in 1 of"), "{}", screen.text());

    // Two older versions: read-only, only what changed.
    run(&mut scenario, "Compare versions of this pull request");
    // The newest is `to`; move to the one before it and make it `to`, then pick from below.
    scenario.key("down");
    scenario.key("t");
    scenario.key("down");
    scenario.key("enter");
    settled(&mut scenario);
    let doc = document(&scenario);
    let second = FileKey::new(top, None, "second.txt");
    assert!(
        doc.file_is_historical(&second),
        "{:?}",
        doc.file_since(&second)
    );
    // A line of an older version takes no comment.
    let before = looks(&backend, &fixture).len();
    let screen = settled(&mut scenario);
    let row = (0..screen.height())
        .find(|y| screen.row_text(*y).contains("pushed later"))
        .expect("the older version's line shows");
    let x = screen.column_of(row, "pushed later").expect("column");
    scenario.click(x, row);
    scenario.key("c");
    let screen = settled(&mut scenario);
    assert!(screen.contains("older version"), "{}", screen.text());
    // Nothing about the older version is recorded as looked at.
    scenario.key("q");
    settled(&mut scenario);
    let after = looks(&backend, &fixture);
    assert!(
        !after
            .iter()
            .skip(before)
            .any(|look| look.number == 101 && look.kind == LookKind::Commented),
        "{after:?}"
    );
}

#[test]
fn the_history_matrix_compares_in_place_without_opening_another_review() {
    let (_fixture, _backend, id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    scenario.key("shift+b");
    let screen = settled(&mut scenario);
    assert!(screen.contains("Stack history"), "{}", screen.text());
    // The bottom open pull request (#101 is the matrix's first row), from the push before to now.
    scenario.key("enter");
    let screen = settled(&mut scenario);
    assert!(!screen.contains("Stack history"), "{}", screen.text());
    let review = scenario.surface().review().expect("the same review");
    assert!(!review.is_transient());
    assert_eq!(
        review.workspace().map(|workspace| workspace.id.clone()),
        Some(id)
    );
    assert!(
        review
            .comparing()
            .picks()
            .keys()
            .any(|pull| pull.number == 101),
        "{:?}",
        review.comparing().picks()
    );
    assert_eq!(kind_of(document(&scenario), 101), Some(DeltaKind::Changed));
}

#[test]
fn only_real_changes_hides_rebased_layers_from_the_rail_and_from_stepping() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    run(
        &mut scenario,
        "Compare: only pull requests with real changes",
    );
    let review = scenario.surface().review().expect("review");
    assert!(review.comparing().only_changed());
    // `.` stays on the one layer with real changes; the rail folds the others into one tab.
    let current = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .and_then(|review| review.cursor().cloned())
            .and_then(|key| match key {
                bcode_code_review::document::ItemKey::SourceHeader { source_id, .. }
                | bcode_code_review::document::ItemKey::SourceIntro { source_id } => {
                    Some(source_id)
                }
                key => key.file().map(|file| file.source_id.clone()),
            })
    };
    scenario.key(".");
    let screen = settled(&mut scenario);
    let doc = document(&scenario);
    let bottom = source_of(doc, 101);
    assert_eq!(current(&scenario), Some(bottom));
    assert!(screen.contains("+2 ○"), "{}", screen.text());
    // Every layer again.
    run(
        &mut scenario,
        "Compare: only pull requests with real changes",
    );
    assert!(
        !scenario
            .surface()
            .review()
            .unwrap()
            .comparing()
            .only_changed()
    );
}

#[test]
fn staying_on_a_layer_records_an_opened_look() {
    let config = crate::config::compare::CompareConfig {
        dwell_seconds: 0,
        ..crate::config::compare::CompareConfig::default()
    };
    let (fixture, backend, _id, mut scenario) =
        reopened_after_a_restack(TestBackend::default().with_compare_config(config));
    settled(&mut scenario);
    scenario.key("q");
    settled(&mut scenario);
    assert!(
        looks(&backend, &fixture)
            .iter()
            .any(|look| look.kind == LookKind::Opened),
        "{:?}",
        looks(&backend, &fixture)
    );
}

#[test]
fn clicking_a_summary_rows_view_button_switches_the_whole_screen() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let screen = settled(&mut scenario);
    let row = (0..screen.height())
        .find(|y| screen.row_text(*y).contains("[only what changed]"))
        .unwrap_or_else(|| panic!("a summary row: {}", screen.text()));
    let x = screen
        .column_of(row, "[only what changed]")
        .expect("column");
    scenario.click(x + 1, row);
    let screen = settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert_eq!(review.comparing().view(), CompareView::Changes);
    let doc = document(&scenario);
    assert_eq!(
        doc.comparison(&source_of(doc, 101)).map(|c| c.view),
        Some(CompareView::Changes)
    );
    assert!(screen.contains("[full change]"), "{}", screen.text());
    // One key press goes back.
    scenario.key("shift+l");
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert_eq!(review.comparing().view(), CompareView::Full);
    let doc = document(&scenario);
    assert_eq!(
        doc.comparison(&source_of(doc, 101)).map(|c| c.view),
        Some(CompareView::Full)
    );
}

/// Refresh the review the way a change in the checkout does (a file staged, named after
/// `tag`), so its sources are resolved again with what the provider says now.
fn refresh(fixture: &GitFixture, scenario: &mut Scenario<ReviewApp>, tag: &str) {
    let path = format!("refresh-{tag}.txt");
    std::fs::write(fixture.root().join(&path), "staged\n").expect("write");
    fixture.run(&["add", &path]);
    scenario.key("r");
    settled(scenario);
}

/// The file headers' versions of `path`, when shown.
fn versions_of(
    doc: &ReviewDocument,
    path: &str,
) -> Option<bcode_code_review::document::FileVersionsItem> {
    (0..doc.len()).find_map(|index| match doc.item(index) {
        Some(bcode_code_review::document::ReviewItem::FileHeader(header))
            if header.file.path == path =>
        {
            header.versions
        }
        _ => None,
    })
}

#[test]
fn a_layer_pushed_while_open_is_compared_from_what_was_engaged_with_this_session() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(&backend, &fixture, "Moving", vec![layer(101)]);
    // A completed pass at the first version.
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+m");
    scenario.key("q");
    settled(&mut scenario);
    // Pushed once: reopened, the push is new since the pass.
    push_to(&fixture, STACK_BRANCHES[0], "first-push.txt");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let doc = document(&scenario);
    let source = source_of(doc, 101);
    let first = FileKey::new(source.clone(), None, "first-push.txt");
    assert!(matches!(
        doc.file_since(&first),
        Some(FileSince::New { .. })
    ));
    // The reviewer marks a file viewed (engaging with this version), then the author pushes
    // again and the review is refreshed.
    scenario.key("n");
    scenario.key("v");
    settled(&mut scenario);
    push_to(&fixture, STACK_BRANCHES[0], "second-push.txt");
    refresh(&fixture, &mut scenario, "second");
    let doc = document(&scenario);
    let second = FileKey::new(source.clone(), None, "second-push.txt");
    // Compared from the version engaged with: only the second push is new.
    assert!(
        matches!(doc.file_since(&second), Some(FileSince::New { .. })),
        "{:?} {:?} {:?}",
        doc.file_since(&second),
        doc.file_keys().collect::<Vec<_>>(),
        doc.comparison(&source)
    );
    assert!(
        !matches!(doc.file_since(&first), Some(FileSince::New { .. })),
        "{:?}",
        doc.file_since(&first)
    );
    // The file headers know the newest push (the history read again after the refresh).
    let versions = versions_of(doc, "second-push.txt");
    assert!(
        versions.is_some_and(
            |versions| versions.changed_in == 1 && versions.version == versions.steps + 1
        ),
        "{versions:?}"
    );
}

#[test]
fn a_saved_full_change_yields_to_what_is_new_when_the_stack_moved() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(
        &backend,
        &fixture,
        "Saved choice",
        vec![layer(101), layer(102), layer(103)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+m");
    run(&mut scenario, "Compare: full change");
    scenario.key("q");
    settled(&mut scenario);
    // Nothing moved: the choice is kept.
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert_eq!(
        review.comparing().baseline(),
        bcode_code_review_models::ReviewCompareBaseline::Off
    );
    scenario.key("q");
    settled(&mut scenario);
    // Restacked: the reopened review shows what is new since the reviewer looked.
    restack(&fixture);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert_eq!(
        review.comparing().baseline(),
        bcode_code_review_models::ReviewCompareBaseline::LastLooked
    );
    assert!(review.comparing().banner_shown());
    assert_eq!(kind_of(document(&scenario), 101), Some(DeltaKind::Changed));
}

#[test]
fn looks_seeded_from_a_pass_keep_their_heads_with_refs() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(&backend, &fixture, "Seeded", vec![layer(101)]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+m");
    scenario.key("q");
    settled(&mut scenario);
    let refs = |fixture: &GitFixture| {
        let output = std::process::Command::new("git")
            .args([
                "for-each-ref",
                "--format=%(refname)",
                "refs/bcode-review/looked",
            ])
            .current_dir(fixture.root())
            .output()
            .expect("git");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    let kept = refs(&fixture);
    assert_ne!(kept, "");
    // Refs lost (as before looks kept them): reopening seeds the pass again and keeps it.
    for name in kept.lines() {
        fixture.run(&["update-ref", "-d", name]);
    }
    assert_eq!(refs(&fixture), "");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    assert_eq!(refs(&fixture), kept);
}

#[test]
fn looks_that_cannot_be_read_do_not_hold_up_the_review() {
    use bcode_code_review_models::OP_REVIEW_LOOKS_LIST;
    let (fixture, backend, id, scenario) = reopened_after_a_restack(TestBackend::default());
    drop(scenario);
    backend.set_failing(OP_REVIEW_LOOKS_LIST, true);
    let mut scenario = resume(&fixture, &backend, &id);
    let screen = settled(&mut scenario);
    assert!(
        screen.contains("could not read what you looked at before"),
        "{}",
        screen.text()
    );
    let review = scenario.surface().review().expect("review");
    assert!(!review.comparing().active());
    assert!(!review.comparing().banner_shown());
    // Readable again: a refresh asks again and compares.
    backend.set_failing(OP_REVIEW_LOOKS_LIST, false);
    refresh(&fixture, &mut scenario, "again");
    settled(&mut scenario);
    assert_eq!(kind_of(document(&scenario), 101), Some(DeltaKind::Changed));
}

#[test]
fn a_single_pull_request_is_compared_with_what_was_looked_at() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let pull = bcode_code_review_models::ReviewSourceKind::PullRequest {
        provider: FAKE_PROVIDER.to_owned(),
        repository: FAKE_REPOSITORY.to_owned(),
        number: 101,
    };
    let workspace = create(&backend, &fixture, "One pull request", vec![pull]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("n");
    scenario.key("v");
    scenario.key("q");
    settled(&mut scenario);
    push_to(&fixture, STACK_BRANCHES[0], "pushed-later.txt");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    let screen = settled(&mut scenario);
    let doc = document(&scenario);
    let source = doc
        .groups()
        .next()
        .map(|group| group.source.source_id.clone())
        .expect("a source");
    let delta = doc
        .comparison(&source)
        .and_then(|comparison| comparison.delta.as_ref());
    assert_eq!(delta.map(|delta| delta.kind), Some(DeltaKind::Changed));
    let pushed = FileKey::new(source, None, "pushed-later.txt");
    assert!(matches!(
        doc.file_since(&pushed),
        Some(FileSince::New { .. })
    ));
    assert!(
        scenario
            .surface()
            .review()
            .unwrap()
            .comparing()
            .banner_shown()
    );
    assert!(
        screen.contains("Changes since: [you last looked"),
        "{}",
        screen.text()
    );
}

#[test]
fn a_branch_is_compared_with_the_last_completed_pass() {
    use crate::testing::fixture::HEAD_BRANCH;
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let branch = bcode_code_review_models::ReviewSourceKind::BranchCompare {
        base_branch: HEAD_BRANCH.to_owned(),
        head_branch: STACK_BRANCHES[0].to_owned(),
        merge_base: true,
    };
    let workspace = create(&backend, &fixture, "Branch", vec![branch]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    assert!(!scenario.surface().review().unwrap().comparing().active());
    scenario.key("shift+m");
    scenario.key("q");
    settled(&mut scenario);
    push_to(&fixture, STACK_BRANCHES[0], "pushed-later.txt");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    let screen = settled(&mut scenario);
    let doc = document(&scenario);
    let source = doc
        .groups()
        .next()
        .map(|group| group.source.source_id.clone())
        .expect("a source");
    let pushed = FileKey::new(source.clone(), None, "pushed-later.txt");
    assert!(
        matches!(doc.file_since(&pushed), Some(FileSince::New { .. })),
        "{:?}",
        doc.comparison(&source)
    );
    assert!(
        screen.contains("1 of 1 source changed"),
        "{}",
        screen.text()
    );
    // The banner names sources, and the control says when the pass was.
    assert!(screen.contains(": 1 source changed."), "{}", screen.text());
    assert!(!screen.contains("[you last looked ▾]"), "{}", screen.text());
    // Only what changed, in place.
    scenario.key("shift+l");
    settled(&mut scenario);
    assert!(document(&scenario).file_shows_changes(&pushed));
}

#[test]
fn a_compared_branch_tells_the_assistant_its_result() {
    use crate::testing::fixture::HEAD_BRANCH;
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let branch = bcode_code_review_models::ReviewSourceKind::BranchCompare {
        base_branch: HEAD_BRANCH.to_owned(),
        head_branch: STACK_BRANCHES[0].to_owned(),
        merge_base: true,
    };
    let workspace = create(&backend, &fixture, "Branch", vec![branch]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+m");
    scenario.key("q");
    settled(&mut scenario);
    push_to(&fixture, STACK_BRANCHES[0], "pushed-later.txt");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let context = scenario.surface().view_context();
    let comparison = context
        .review
        .as_ref()
        .and_then(|review| review.comparison.clone())
        .expect("a comparison");
    assert!(comparison.layers.is_empty(), "no pull request layers");
    let result = comparison.sources.first().expect("the branch's result");
    assert_eq!(result.state, "changed", "{result:?}");
    assert!(result.from.is_some(), "compared with the pass: {result:?}");
    assert!(
        result
            .files
            .iter()
            .any(|file| file.path == "pushed-later.txt" && file.since == "new"),
        "{result:?}"
    );
    let view = context.view_text();
    assert!(view.contains("source_results:"), "{view}");
    assert!(context.detail_text().contains("source_deltas:"));
}

#[test]
fn a_files_versions_step_with_alt_comma_and_alt_period() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(&backend, &fixture, "Step keys", vec![layer(101)]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+m");
    scenario.key("q");
    settled(&mut scenario);
    for path in ["second.txt", "third.txt"] {
        push_to(&fixture, STACK_BRANCHES[0], path);
        let mut scenario = resume(&fixture, &backend, &workspace.id);
        settled(&mut scenario);
        scenario.key("q");
        settled(&mut scenario);
    }
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let doc = document(&scenario);
    let second = FileKey::new(source_of(doc, 101), None, "second.txt");
    let index = doc
        .index_of(&bcode_code_review::document::ItemKey::FileHeader(Arc::new(
            second.clone(),
        )))
        .expect("the file's header");
    // Put the cursor on the file's header by clicking it.
    let screen = settled(&mut scenario);
    let row = (0..screen.height())
        .find(|y| screen.row_text(*y).contains("second.txt"))
        .unwrap_or_else(|| panic!("the header shows ({index}): {}", screen.text()));
    let x = screen.column_of(row, "second.txt").expect("column");
    scenario.click(x, row);
    settled(&mut scenario);
    scenario.key("alt+,");
    settled(&mut scenario);
    assert!(document(&scenario).file_override(&second).is_some());
    scenario.key("alt+.");
    settled(&mut scenario);
    assert!(document(&scenario).file_override(&second).is_none());
}

/// The trailing text of the file panel's row for `path`.
fn tree_row(scenario: &Scenario<ReviewApp>, path: &str) -> (String, Vec<String>) {
    let tree = scenario
        .surface()
        .review()
        .and_then(|review| review.file_tree())
        .expect("the file tree");
    let item = tree
        .items()
        .iter()
        .find(|item| item.label.contains(path))
        .unwrap_or_else(|| panic!("no row {path}: {:?}", tree.items()));
    (
        item.label.clone(),
        item.trailing
            .iter()
            .map(bmux_tui::text::Line::plain_text)
            .collect(),
    )
}

#[test]
fn stepping_a_files_version_updates_its_row_in_the_file_panel() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(&backend, &fixture, "Step panel", vec![layer(101)]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+m");
    scenario.key("q");
    settled(&mut scenario);
    // `early.txt` is pushed and looked at (a completed pass); `late.txt` is pushed after.
    for path in ["early.txt", "late.txt"] {
        push_to(&fixture, STACK_BRANCHES[0], path);
        let mut scenario = resume(&fixture, &backend, &workspace.id);
        settled(&mut scenario);
        if path == "early.txt" {
            scenario.key("shift+m");
        }
        scenario.key("q");
        settled(&mut scenario);
    }
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let doc = document(&scenario);
    let early = FileKey::new(source_of(doc, 101), None, "early.txt");
    assert_eq!(doc.file_since(&early), Some(FileSince::Unchanged));
    // Only what changed, with the unchanged files shown again (dimmed, hideable).
    scenario.key("shift+l");
    settled(&mut scenario);
    scenario.key(":");
    scenario.paste("Compare: show or hide the files the comparison hides");
    scenario.key("enter");
    let screen = settled(&mut scenario);
    let hideable = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .and_then(|review| review.file_tree())
            .map(crate::files::FileTree::hideable_shown)
    };
    let before = hideable(&scenario).expect("the tree");
    assert!(before > 0, "{}", screen.text());
    let (label, _) = tree_row(&scenario, "early.txt");
    assert!(label.starts_with("A "), "{label}");
    let row = (0..screen.height())
        .find(|y| {
            let text = screen.row_text(*y);
            text.contains("early.txt") && !text.contains("A early.txt")
        })
        .unwrap_or_else(|| panic!("the header shows: {}", screen.text()));
    let x = screen.column_of(row, "early.txt").expect("column");
    scenario.click(x, row);
    settled(&mut scenario);
    // The push that added it: the panel's row and its counts follow the document at once.
    scenario.key("alt+,");
    let doc = document(&scenario);
    assert!(doc.file_override(&early).is_some());
    assert!(matches!(
        doc.file_since(&early),
        Some(FileSince::New { .. })
    ));
    let (label, trailing) = tree_row(&scenario, "early.txt");
    assert!(label.starts_with("+ "), "{label}");
    assert!(trailing.contains(&"new +1".to_owned()), "{trailing:?}");
    assert_eq!(hideable(&scenario), Some(before - 1));
}

#[test]
fn a_failed_comparison_leaves_no_row_saying_it_is_still_comparing() {
    let (fixture, backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    settled(&mut scenario);
    scenario.key("shift+o");
    settled(&mut scenario);
    // The bottom layer moves and the review is refreshed; comparing it again fails.
    backend.set_failing("review.compare.layers", true);
    push_to(&fixture, STACK_BRANCHES[0], "pushed-while-open.txt");
    refresh(&fixture, &mut scenario, "failing");
    let doc = document(&scenario);
    assert!(doc.comparison(&source_of(doc, 101)).is_none());
    let labels = tree_labels(&scenario);
    assert!(
        !labels.iter().any(|label| label.contains("comparing")),
        "{labels:?}"
    );
    scenario.key("b");
    let screen = settled(&mut scenario);
    let Some(crate::surface::Modal::Compare(menu)) = scenario
        .surface()
        .review()
        .and_then(|review| review.modal())
    else {
        panic!("the menu: {}", screen.text());
    };
    assert!(menu.state().progress.is_none(), "{:?}", menu.state());
}

#[test]
fn the_history_marks_versions_the_reviewer_viewed_without_a_completed_pass() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let workspace = create(&backend, &fixture, "Marks", vec![layer(101), layer(102)]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    let viewed_head = document(&scenario)
        .groups()
        .find_map(|group| {
            let layer = group.stack?.stack.layers.last()?;
            (layer.number == 101).then(|| layer.head_oid.clone())
        })
        .expect("#101's head");
    // A file of #101 viewed; no pass completed.
    scenario.key("n");
    scenario.key("v");
    scenario.key("q");
    settled(&mut scenario);
    push_to(&fixture, STACK_BRANCHES[0], "pushed-later.txt");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("shift+b");
    settled(&mut scenario);
    let Some(crate::surface::Modal::History(panel)) = scenario
        .surface()
        .review()
        .and_then(|review| review.modal())
    else {
        panic!("the history matrix");
    };
    let timeline = panel.timeline().expect("a timeline");
    let versions = &timeline
        .layers
        .iter()
        .find(|layer| layer.number == 101)
        .expect("#101")
        .versions;
    let viewed = versions
        .iter()
        .find(|version| version.version.head_oid == viewed_head)
        .expect("the viewed version");
    assert!(viewed.reviewed, "{versions:?}");
    assert!(!versions.last().expect("newest").reviewed, "{versions:?}");
}

/// The row the open comparison menu's cursor is on.
fn menu_focus(scenario: &Scenario<ReviewApp>) -> Option<crate::compare_menu::MenuChoice> {
    match scenario
        .surface()
        .review()
        .and_then(|review| review.modal())
    {
        Some(crate::surface::Modal::Compare(menu)) => menu.focused(),
        _ => None,
    }
}

/// Move the open menu's cursor to `choice`.
fn menu_to(scenario: &mut Scenario<ReviewApp>, choice: crate::compare_menu::MenuChoice) {
    scenario.key("home");
    for _ in 0..40 {
        if menu_focus(scenario) == Some(choice) {
            return;
        }
        scenario.key("down");
    }
    panic!("no menu row {choice:?}");
}

#[test]
fn the_menu_previews_picks_live_keeps_them_on_enter_and_puts_them_back_on_escape() {
    use crate::compare_menu::MenuChoice;
    use bcode_code_review_models::ReviewCompareBaseline;
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let saved = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .expect("review")
            .presentation()
            .compare
    };
    let before = saved(&scenario);
    scenario.key("b");
    let screen = settled(&mut scenario);
    // The menu opens on the baseline in effect, marked, with what it resolves to.
    assert_eq!(menu_focus(&scenario), Some(MenuChoice::LastLooked));
    assert!(
        screen.contains("◉ you last looked · just now"),
        "{}",
        screen.text()
    );
    assert!(
        screen.contains("[ ] Only what changed"),
        "{}",
        screen.text()
    );

    // Space flips a view option in place: the review behind switches, the menu stays open.
    menu_to(&mut scenario, MenuChoice::View);
    scenario.key("space");
    let screen = settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_some(), "{}", screen.text());
    assert_eq!(review.comparing().view(), CompareView::Changes);
    let doc = document(&scenario);
    assert_eq!(
        doc.comparison(&source_of(doc, 101)).map(|c| c.view),
        Some(CompareView::Changes)
    );
    assert!(
        screen.contains("[x] Only what changed"),
        "{}",
        screen.text()
    );
    assert_eq!(menu_focus(&scenario), Some(MenuChoice::View));

    // Space on a baseline compares with it at once; the mark moves, the menu stays.
    menu_to(&mut scenario, MenuChoice::Off);
    scenario.key("space");
    let screen = settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_some());
    assert_eq!(review.comparing().baseline(), ReviewCompareBaseline::Off);
    assert!(!review.comparing().active());
    assert!(
        screen.contains("◉ nothing: show the full change"),
        "{}",
        screen.text()
    );
    assert!(screen.contains("○ you last looked"), "{}", screen.text());
    // Nothing is saved while previewing.
    assert_eq!(saved(&scenario), before);

    // Esc puts back exactly what the menu opened on, at once (the deltas are kept).
    scenario.key("escape");
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_none());
    assert_eq!(
        review.comparing().baseline(),
        ReviewCompareBaseline::LastLooked
    );
    assert_eq!(review.comparing().view(), CompareView::Full);
    assert_eq!(kind_of(document(&scenario), 101), Some(DeltaKind::Changed));
    assert_eq!(
        kind_of(document(&scenario), 102),
        Some(DeltaKind::RebasedOnly)
    );
    assert_eq!(saved(&scenario), before);

    // Enter keeps what was picked, and saves it.
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::OnlyChanged);
    scenario.key("space");
    settled(&mut scenario);
    assert!(scenario.surface().review().unwrap().modal().is_some());
    scenario.key("enter");
    let screen = settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_none());
    assert!(review.comparing().only_changed());
    assert!(saved(&scenario).only_changed);
    // The option stays visible outside the menu.
    assert!(
        screen.contains("[only PRs with real changes]"),
        "{}",
        screen.text()
    );
}

#[test]
fn a_time_picked_in_the_menu_reopens_marked_as_that_time() {
    use crate::compare_menu::{AGO_PRESETS, MenuChoice};
    use bcode_code_review_models::ReviewCompareBaseline;
    let (fixture, backend, id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let (day, _) = AGO_PRESETS[1];
    // Looked at as it is now (a completed pass), so the saved choice is kept on reopen.
    scenario.key("shift+m");
    settled(&mut scenario);
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::Ago(day));
    scenario.key("space");
    settled(&mut scenario);
    scenario.key("enter");
    settled(&mut scenario);
    let saved = scenario
        .surface()
        .review()
        .expect("review")
        .presentation()
        .compare;
    assert_eq!(saved.ago_ms, Some(day));
    scenario.key("q");
    settled(&mut scenario);

    let mut scenario = resume(&fixture, &backend, &id);
    settled(&mut scenario);
    let comparing = scenario.surface().review().expect("review").comparing();
    assert_eq!(
        comparing.ago(),
        Some(day),
        "{:?} {:?}",
        comparing.baseline(),
        scenario
            .surface()
            .review()
            .expect("review")
            .presentation()
            .compare
    );
    assert!(matches!(
        comparing.baseline(),
        ReviewCompareBaseline::Between { to_ms: None, .. }
    ));
    scenario.key("b");
    let screen = settled(&mut scenario);
    assert_eq!(menu_focus(&scenario), Some(MenuChoice::Ago(day)));
    assert!(screen.contains("◉ yesterday"), "{}", screen.text());
}

#[test]
fn previewing_away_and_back_keeps_the_banner_and_saves_nothing() {
    use crate::compare_menu::MenuChoice;
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let review = scenario.surface().review().expect("review");
    assert!(review.comparing().banner_shown());
    let before = review.presentation().compare;
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::PreviousPush);
    scenario.key("space");
    settled(&mut scenario);
    assert!(
        !scenario
            .surface()
            .review()
            .unwrap()
            .comparing()
            .banner_shown()
    );
    menu_to(&mut scenario, MenuChoice::LastLooked);
    scenario.key("space");
    settled(&mut scenario);
    scenario.key("enter");
    let screen = settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_none());
    assert!(review.comparing().banner_shown());
    assert!(
        screen.contains("Changed since you looked"),
        "{}",
        screen.text()
    );
    assert_eq!(review.presentation().compare, before);
}

#[test]
fn only_what_changed_toggles_in_the_menu_while_nothing_is_compared() {
    use crate::compare_menu::MenuChoice;
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::Off);
    scenario.key("space");
    settled(&mut scenario);
    assert!(!scenario.surface().review().unwrap().comparing().active());
    // The box flips in place while nothing is compared, and the menu stays open.
    menu_to(&mut scenario, MenuChoice::View);
    scenario.key("space");
    let screen = settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_some());
    assert_eq!(review.comparing().view(), CompareView::Changes);
    assert!(
        screen.contains("[x] Only what changed"),
        "{}",
        screen.text()
    );
    // Back to a baseline: the option applies to the comparison at once.
    menu_to(&mut scenario, MenuChoice::LastLooked);
    scenario.key("space");
    scenario.key("enter");
    let screen = settled(&mut scenario);
    let doc = document(&scenario);
    assert_eq!(
        doc.comparison(&source_of(doc, 101)).map(|c| c.view),
        Some(CompareView::Changes)
    );
    // The option shows outside the menu as it does inside.
    assert!(screen.contains("[only what changed]"), "{}", screen.text());
}

#[test]
fn escape_puts_back_which_layers_show_their_hidden_files() {
    use crate::compare_menu::MenuChoice;
    use crate::config::compare::{CompareConfig, RebasedLayers};
    let config = CompareConfig {
        rebased_layers: RebasedLayers::Show,
        ..CompareConfig::default()
    };
    let (_fixture, _backend, _id, mut scenario) =
        reopened_after_a_restack(TestBackend::default().with_compare_config(config));
    let rebased = source_of(document(&scenario), 102);
    assert!(document(&scenario).compare_files_shown(&rebased));
    // The reviewer hides the rebased layer's files again.
    scenario.key(".");
    settled(&mut scenario);
    run(
        &mut scenario,
        "Compare: show or hide the files the comparison hides",
    );
    assert!(!document(&scenario).compare_files_shown(&rebased));
    // A preview lays the comparison again; esc puts back what the menu opened on.
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::Off);
    scenario.key("space");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::LastLooked);
    scenario.key("space");
    settled(&mut scenario);
    scenario.key("escape");
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_none());
    assert_eq!(
        kind_of(document(&scenario), 102),
        Some(DeltaKind::RebasedOnly)
    );
    assert!(!document(&scenario).compare_files_shown(&rebased));
}

#[test]
fn cancelling_a_picker_opened_from_the_menu_puts_back_its_previews() {
    use crate::compare_menu::MenuChoice;
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let saved = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .expect("review")
            .presentation()
            .compare
    };
    let before = saved(&scenario);
    let only_changed = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .expect("review")
            .comparing()
            .only_changed()
    };
    // The push timeline, left with esc: the preview before it is put back, nothing saved.
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::OnlyChanged);
    scenario.key("space");
    settled(&mut scenario);
    assert!(only_changed(&scenario));
    menu_to(&mut scenario, MenuChoice::Push);
    scenario.key("space");
    settled(&mut scenario);
    assert!(scenario.surface().review().unwrap().modal().is_none());
    scenario.key("escape");
    settled(&mut scenario);
    assert!(!only_changed(&scenario));
    assert_eq!(saved(&scenario), before);

    // The version picker, closed with esc: the same.
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::OnlyChanged);
    scenario.key("space");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::Version);
    scenario.key("space");
    settled(&mut scenario);
    assert!(matches!(
        scenario.surface().review().unwrap().modal(),
        Some(crate::surface::Modal::Versions(_))
    ));
    scenario.key("escape");
    settled(&mut scenario);
    assert!(scenario.surface().review().unwrap().modal().is_none());
    assert!(!only_changed(&scenario));
    assert_eq!(saved(&scenario), before);

    // The push timeline, compared with enter: the preview is kept and saved.
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::OnlyChanged);
    scenario.key("space");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::Push);
    scenario.key("space");
    settled(&mut scenario);
    scenario.key("enter");
    settled(&mut scenario);
    assert!(only_changed(&scenario));
    assert!(saved(&scenario).only_changed);
}

#[test]
fn the_stack_as_it_was_stays_in_the_menu_while_other_choices_preview() {
    use crate::compare_menu::MenuChoice;
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    scenario.key("shift+b");
    settled(&mut scenario);
    scenario.key("a");
    settled(&mut scenario);
    let at = scenario
        .surface()
        .review()
        .unwrap()
        .comparing()
        .stack_at()
        .expect("the stack as it was");
    scenario.key("b");
    let screen = settled(&mut scenario);
    assert_eq!(menu_focus(&scenario), Some(MenuChoice::StackAt));
    assert!(
        screen.contains("◉ the whole stack as it was"),
        "{}",
        screen.text()
    );
    // Another choice previews; the row stays, and picking it again brings it back.
    menu_to(&mut scenario, MenuChoice::LastLooked);
    scenario.key("space");
    let screen = settled(&mut scenario);
    assert!(
        scenario
            .surface()
            .review()
            .unwrap()
            .comparing()
            .stack_at()
            .is_none()
    );
    assert!(
        screen.contains("○ the whole stack as it was"),
        "{}",
        screen.text()
    );
    menu_to(&mut scenario, MenuChoice::StackAt);
    scenario.key("space");
    settled(&mut scenario);
    scenario.key("enter");
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_none());
    assert_eq!(review.comparing().stack_at(), Some(at));
}

#[test]
fn the_documents_summaries_name_the_baseline_in_effect() {
    use crate::compare_menu::MenuChoice;
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let screen = settled(&mut scenario);
    assert!(
        screen.contains("Changed since you looked:"),
        "{}",
        screen.text()
    );
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::PreviousPush);
    scenario.key("space");
    scenario.key("enter");
    let screen = settled(&mut scenario);
    assert!(
        screen.contains("Changed since the previous push:"),
        "{}",
        screen.text()
    );
    assert!(
        !screen.contains("Changed since you looked:"),
        "{}",
        screen.text()
    );
}

#[test]
fn clicking_menu_rows_picks_them_in_place() {
    use crate::compare_menu::MenuChoice;
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    scenario.key("b");
    let screen = settled(&mut scenario);
    let row = (0..screen.height())
        .find(|y| screen.row_text(*y).contains("[ ] Only what changed"))
        .unwrap_or_else(|| panic!("the option row: {}", screen.text()));
    let x = screen.column_of(row, "[ ] Only").expect("column");
    scenario.click(x + 1, row);
    let screen = settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_some(), "{}", screen.text());
    assert_eq!(review.comparing().view(), CompareView::Changes);
    assert!(
        screen.contains("[x] Only what changed"),
        "{}",
        screen.text()
    );
    assert_eq!(menu_focus(&scenario), Some(MenuChoice::View));
    // A click outside the menu keeps the state and closes it.
    scenario.click(0, screen.height() - 1);
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(review.modal().is_none());
    assert_eq!(review.comparing().view(), CompareView::Changes);
}

/// The file panel's text: its rows, inside its border.
fn panel_text(scenario: &Scenario<ReviewApp>, screen: &Screen) -> Vec<String> {
    let area = scenario
        .surface()
        .review()
        .and_then(|review| review.body_area(crate::surface::FILES_PANE_ID))
        .expect("the file panel");
    (area.y..area.y + area.height)
        .map(|y| {
            screen
                .row_text(y)
                .chars()
                .skip(usize::from(area.x))
                .take(usize::from(area.width))
                .collect()
        })
        .collect()
}

/// Click the first cell of `needle` inside the file panel.
fn click_in_panel(scenario: &mut Scenario<ReviewApp>, screen: &Screen, needle: &str) {
    let area = scenario
        .surface()
        .review()
        .and_then(|review| review.body_area(crate::surface::FILES_PANE_ID))
        .expect("the file panel");
    let (x, y) = (area.y..area.y + area.height)
        .find_map(|y| {
            let x = screen.column_of(y, needle)?;
            (x >= area.x && x < area.right()).then_some((x, y))
        })
        .unwrap_or_else(|| panic!("no {needle} in the panel: {}", screen.text()));
    scenario.click(x, y);
}

fn tree_labels(scenario: &Scenario<ReviewApp>) -> Vec<String> {
    scenario
        .surface()
        .review()
        .and_then(|review| review.file_tree())
        .map_or_default(|tree| tree.items().iter().map(|item| item.label.clone()).collect())
}

#[test]
fn the_file_panel_says_what_changed_since_the_baseline_one_layer_at_a_time() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let screen = settled(&mut scenario);
    let panel = panel_text(&scenario, &screen).join("\n");
    // The legend names the comparison and what it found for the layer shown.
    assert!(panel.contains("Changes since you last looked"), "{panel}");
    assert!(panel.contains("1 of 3 files changed since you"), "{panel}");
    // The new file is marked; the unchanged ones are listed (the full view).
    let labels = tree_labels(&scenario);
    assert!(
        labels.iter().any(|label| label == "+ A restacked.txt"),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "A layer_1.rs"),
        "{labels:?}"
    );

    // Only what changed: the unchanged files leave the panel as they leave the document.
    scenario.key("shift+l");
    let screen = settled(&mut scenario);
    let labels = tree_labels(&scenario);
    assert!(
        !labels.iter().any(|label| label.contains("layer_1.rs")),
        "{labels:?}"
    );
    let doc = document(&scenario);
    let bottom = source_of(doc, 101);
    assert!(doc.file_compare_hidden(&FileKey::new(bottom.clone(), None, "stack/layer_1.rs")));
    let panel = panel_text(&scenario, &screen).join("\n");
    assert!(panel.contains("2 files hidden: unchanged"), "{panel}");
    assert!(panel.contains("only what changed"), "{panel}");
    // A click on the legend shows them, dimmed, in both.
    click_in_panel(&mut scenario, &screen, "[show]");
    let screen = settled(&mut scenario);
    let labels = tree_labels(&scenario);
    assert!(
        labels.iter().any(|label| label.contains("layer_1.rs")),
        "{labels:?}"
    );
    assert!(document(&scenario).compare_files_shown(&bottom));
    let panel = panel_text(&scenario, &screen).join("\n");
    assert!(panel.contains("[hide]"), "{panel}");
    click_in_panel(&mut scenario, &screen, "[hide]");
    settled(&mut scenario);
    assert!(!document(&scenario).compare_files_shown(&bottom));
    scenario.key("shift+l");
    settled(&mut scenario);

    // A layer only rebased: the panel says plainly that nothing changed.
    scenario.key(".");
    let screen = settled(&mut scenario);
    let panel = panel_text(&scenario, &screen).join("\n");
    assert!(
        panel.contains("No changes since you last looked") && panel.contains("only rebased"),
        "{panel}"
    );
    assert!(panel.contains("2 files hidden"), "{panel}");
    let tree = scenario.surface().review().unwrap().file_tree().unwrap();
    assert_eq!(tree.file_count(), 0);
    assert_eq!(tree.hidden_files(), 2);
}

#[test]
fn the_file_panel_says_what_changed_with_every_layer_shown() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    settled(&mut scenario);
    scenario.key("shift+o");
    let screen = settled(&mut scenario);
    let panel = panel_text(&scenario, &screen).join("\n");
    assert!(
        panel.contains("1 of 3 PRs changed · 2 rebased only"),
        "{panel}"
    );
    assert!(panel.contains("4 files hidden"), "{panel}");
    // Each group says what its comparison found; the rebased ones keep their row.
    let labels = tree_labels(&scenario);
    assert!(
        labels
            .iter()
            .any(|label| label.starts_with("#101") && label.contains("● +1 −0 · 1 file")),
        "{labels:?}"
    );
    assert!(
        labels
            .iter()
            .any(|label| label.starts_with("#102") && label.contains("○ rebased only · 2 hidden")),
        "{labels:?}"
    );
    // Only pull requests with real changes: the panel says what that hides, and shows it again.
    run(
        &mut scenario,
        "Compare: only pull requests with real changes",
    );
    let screen = settled(&mut scenario);
    let panel = panel_text(&scenario, &screen).join("\n");
    assert!(panel.contains("2 pull requests hidden"), "{panel}");
    assert!(
        !tree_labels(&scenario)
            .iter()
            .any(|label| label.starts_with("#102"))
    );
    click_in_panel(&mut scenario, &screen, "[show all]");
    settled(&mut scenario);
    assert!(
        !scenario
            .surface()
            .review()
            .unwrap()
            .comparing()
            .only_changed()
    );
    assert!(
        tree_labels(&scenario)
            .iter()
            .any(|label| label.starts_with("#102"))
    );

    // Narrow and short: the legend wraps inside the panel and its rows still take clicks.
    for (width, height) in [(64_u16, 18_u16), (100, 12), (70, 40)] {
        scenario.resize(width, height);
        let screen = settled(&mut scenario);
        if let Some(area) = scenario
            .surface()
            .review()
            .and_then(|review| review.body_area(crate::surface::FILES_PANE_ID))
        {
            assert!(area.right() <= width && area.bottom() <= height, "{area:?}");
            for index in 0..4 {
                if let Some(row) = scenario
                    .surface()
                    .review()
                    .and_then(|review| review.body_area(&format!("review.files.legend.{index}")))
                {
                    assert!(
                        row.x >= area.x && row.right() <= area.right(),
                        "{width}x{height}: {row:?} {area:?}\n{}",
                        screen.text()
                    );
                }
            }
        }
    }
}

/// The file panel's laid-out parts: the content, the filter row, the legend rows, the tree.
struct PanelParts {
    content: bmux_tui::geometry::Rect,
    filter: bmux_tui::geometry::Rect,
    legend: Vec<bmux_tui::geometry::Rect>,
    tree: bmux_tui::geometry::Rect,
}

fn panel_parts(scenario: &Scenario<ReviewApp>) -> Option<PanelParts> {
    let review = scenario.surface().review()?;
    Some(PanelParts {
        content: review.body_area("review.files.content")?,
        filter: review.body_area("review.files.filter_row")?,
        legend: (0..)
            .map_while(|index| review.body_area(&format!("review.files.legend.{index}")))
            .collect(),
        tree: review.body_area("review.files.viewport")?,
    })
}

#[test]
fn a_short_file_panel_keeps_rows_of_the_tree_under_the_legend() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    settled(&mut scenario);
    scenario.key("shift+o");
    settled(&mut scenario);
    run(
        &mut scenario,
        "Compare: only pull requests with real changes",
    );
    scenario.key("shift+l");
    let screen = settled(&mut scenario);
    let full = panel_parts(&scenario).expect("the file panel").legend.len();
    assert!(full >= 3, "{}", screen.text());
    let mut capped = false;
    for (width, height) in [
        (160_u16, 40_u16),
        (120, 14),
        (110, 12),
        (100, 11),
        (96, 10),
        (90, 9),
        (88, 8),
        (200, 8),
        (70, 40),
        (40, 12),
    ] {
        scenario.resize(width, height);
        let screen = settled(&mut scenario);
        let Some(parts) = panel_parts(&scenario) else {
            continue;
        };
        let room = parts.content.height.saturating_sub(parts.filter.height);
        // The tree keeps rows under the legend, inside the panel.
        assert!(
            parts.tree.height >= room.min(3),
            "{width}x{height}: {:?} room {room}\n{}",
            parts.tree,
            screen.text()
        );
        assert!(parts.tree.bottom() <= parts.content.bottom());
        for row in &parts.legend {
            assert!(
                row.x >= parts.content.x
                    && row.right() <= parts.content.right()
                    && row.y >= parts.filter.bottom()
                    && row.bottom() <= parts.tree.y,
                "{width}x{height}: {row:?} {:?}\n{}",
                parts.tree,
                screen.text()
            );
        }
        capped |= parts.legend.len() < full;
    }
    assert!(capped, "no size left the legend short of rows");
    // Back to a roomy panel: every row shows again, and its clicks land on its action.
    scenario.resize(160, 40);
    let screen = settled(&mut scenario);
    assert_eq!(
        panel_parts(&scenario).expect("the panel").legend.len(),
        full
    );
    click_in_panel(&mut scenario, &screen, "[show all]");
    settled(&mut scenario);
    assert!(
        !scenario
            .surface()
            .review()
            .unwrap()
            .comparing()
            .only_changed()
    );
}

#[test]
fn the_summary_rows_show_button_shows_hidden_files_in_the_document_and_the_panel() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    settled(&mut scenario);
    scenario.key("shift+l");
    let screen = settled(&mut scenario);
    assert_eq!(
        scenario
            .surface()
            .review()
            .unwrap()
            .file_tree()
            .unwrap()
            .hidden_files(),
        2
    );
    let row = (0..screen.height())
        .find(|y| screen.row_text(*y).contains("[show 2 unchanged]"))
        .unwrap_or_else(|| panic!("the summary row: {}", screen.text()));
    let x = screen.column_of(row, "[show 2 unchanged]").expect("column");
    scenario.click(x + 1, row);
    // Rows measured before lay out again beside the files shown.
    let screen = settled(&mut scenario);
    assert!(screen.contains("[hide them]"), "{}", screen.text());
    let tree = scenario.surface().review().unwrap().file_tree().unwrap();
    assert_eq!(tree.hidden_files(), 0);
    assert!(
        tree.items()
            .iter()
            .any(|item| item.label.contains("layer_1.rs"))
    );
}

#[test]
fn mark_options_preview_live_in_the_menu_and_escape_puts_them_back() {
    use crate::compare_menu::MenuChoice;
    use crate::config::compare::{MarkOptions, MarkStyle, SeenHunks};
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let screen = settled(&mut scenario);
    // A hunk with lines new since the baseline says so, naming the baseline.
    assert!(screen.contains("new since you looked"), "{}", screen.text());
    scenario.key("b");
    let screen = settled(&mut scenario);
    assert!(screen.contains("Mark new lines"), "{}", screen.text());
    assert!(screen.contains("◉ bar and tint"), "{}", screen.text());
    let marks = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .expect("review")
            .comparing()
            .marks()
    };
    assert_eq!(marks(&scenario), None, "as configured");
    for (choice, expected) in [
        (
            MenuChoice::MarkStyle(MarkStyle::Strong),
            MarkOptions {
                style: MarkStyle::Strong,
                ..MarkOptions::default()
            },
        ),
        (
            MenuChoice::Words,
            MarkOptions {
                style: MarkStyle::Strong,
                words: false,
                ..MarkOptions::default()
            },
        ),
        (
            MenuChoice::RemovedInline,
            MarkOptions {
                style: MarkStyle::Strong,
                words: false,
                removed_inline: true,
                ..MarkOptions::default()
            },
        ),
        (
            MenuChoice::Seen(SeenHunks::Fold),
            MarkOptions {
                style: MarkStyle::Strong,
                words: false,
                removed_inline: true,
                seen: SeenHunks::Fold,
            },
        ),
    ] {
        menu_to(&mut scenario, choice);
        scenario.key("space");
        settled(&mut scenario);
        assert!(scenario.surface().review().unwrap().modal().is_some());
        assert_eq!(marks(&scenario), Some(expected), "{choice:?}");
    }
    let screen = settled(&mut scenario);
    assert!(screen.contains("◉ strong"), "{}", screen.text());
    assert!(
        screen.contains("[ ] Mark changed words"),
        "{}",
        screen.text()
    );
    assert!(screen.contains("◉ fold"), "{}", screen.text());
    assert!(document(&scenario).fold_seen_hunks());
    // Esc puts back the marks the menu opened on, and hunks seen before show again.
    scenario.key("escape");
    settled(&mut scenario);
    assert!(scenario.surface().review().unwrap().modal().is_none());
    assert_eq!(marks(&scenario), None);
    assert!(!document(&scenario).fold_seen_hunks());
    // Enter keeps a mark picked; the baseline the labels name follows the choice.
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::Seen(SeenHunks::Dim));
    scenario.key("space");
    menu_to(&mut scenario, MenuChoice::PreviousPush);
    scenario.key("space");
    scenario.key("enter");
    let screen = settled(&mut scenario);
    assert_eq!(
        marks(&scenario).map(|marks| marks.seen),
        Some(SeenHunks::Dim)
    );
    assert!(
        screen.contains("new since the previous push"),
        "{}",
        screen.text()
    );
}

#[test]
fn hunks_seen_before_stay_folded_after_a_refresh() {
    use crate::compare_menu::MenuChoice;
    use crate::config::compare::SeenHunks;
    let (fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    settled(&mut scenario);
    scenario.key("b");
    settled(&mut scenario);
    menu_to(&mut scenario, MenuChoice::Seen(SeenHunks::Fold));
    scenario.key("space");
    scenario.key("enter");
    settled(&mut scenario);
    assert!(document(&scenario).fold_seen_hunks());
    refresh(&fixture, &mut scenario, "fold");
    let review = scenario.surface().review().expect("review");
    assert_eq!(
        review.comparing().marks().map(|marks| marks.seen),
        Some(SeenHunks::Fold)
    );
    assert!(
        document(&scenario).fold_seen_hunks(),
        "the refreshed document folds hunks seen before as the menu says"
    );
}

#[test]
fn a_version_picked_while_a_baseline_is_in_effect_is_not_named_for_every_row() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let screen = settled(&mut scenario);
    assert!(screen.contains("new since you looked"), "{}", screen.text());
    // #101's versions picked: the layers above are still compared with what was looked at.
    let screen = run(&mut scenario, "Compare versions of this pull request");
    assert!(screen.contains("Versions of #101"), "{}", screen.text());
    scenario.key("down");
    scenario.key("enter");
    let screen = settled(&mut scenario);
    let review = scenario.surface().review().expect("review");
    assert!(picked(review, 101));
    assert!(
        screen.contains("Changes since: [mixed"),
        "{}",
        screen.text()
    );
    assert!(!screen.contains("new since v"), "{}", screen.text());
    assert!(screen.contains("new since then"), "{}", screen.text());
}

#[test]
fn guiding_the_changes_starts_a_since_guide_and_asks_the_assistant_to_write_it() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let pull = bcode_code_review_models::ReviewSourceKind::PullRequest {
        provider: FAKE_PROVIDER.to_owned(),
        repository: FAKE_REPOSITORY.to_owned(),
        number: 101,
    };
    let workspace = create(&backend, &fixture, "One pull request", vec![pull]);
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);
    scenario.key("n");
    scenario.key("v");
    scenario.key("q");
    settled(&mut scenario);
    push_to(&fixture, STACK_BRANCHES[0], "pushed-later.txt");
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    settled(&mut scenario);

    let screen = run(
        &mut scenario,
        "walk me through what changed since I last looked",
    );
    let screen = (0..4).fold(screen, |_, _| settled(&mut scenario));
    let review = scenario.surface().review().expect("review");
    let guide = review
        .guide()
        .unwrap_or_else(|| panic!("the since guide shows: {}", screen.text()));
    let bcode_code_review_models::GuideScope::Since { pairs, .. } = &guide.guide.scope else {
        panic!("a since guide: {:?}", guide.guide.scope);
    };
    assert_eq!(pairs.len(), 1, "the compared pull request: {pairs:?}");
    assert_eq!(guide.version.version, 1);
    assert_eq!(
        review.guide_grant(),
        Some(&bcode_code_review_models::GuideGrant {
            guide_id: guide.guide.guide_id.clone(),
            version: Some(1),
            mode: bcode_code_review_models::GrantMode::Generate,
        }),
        "the assistant may write its version 1"
    );
    assert!(
        screen.contains("Changes since") || screen.contains("walk you through the changes"),
        "{}",
        screen.text()
    );
    let host = backend.host();
    let asked: Vec<String> = host
        .turns()
        .into_iter()
        .map(|(_, request)| request.text)
        .chain(host.messages().into_iter().map(|(_, text)| text))
        .collect();
    assert!(
        asked
            .iter()
            .any(|text| text.starts_with("Walk me through what changed since I last looked")),
        "the assistant is asked: {asked:?}"
    );
}

/// Whether a version of pull request `number` was picked to compare with.
fn picked(review: &crate::surface::ReviewSurface, number: u64) -> bool {
    review
        .comparing()
        .picks()
        .keys()
        .any(|pull| pull.number == number)
}

/// The row of the open panel titled `title` that holds `text`.
fn panel_row(screen: &Screen, title: &str, text: &str) -> (u16, u16) {
    let top = (0..screen.height())
        .find(|y| screen.row_text(*y).contains(title))
        .unwrap_or_else(|| panic!("no panel {title:?}:\n{}", screen.text()));
    let left = screen.column_of(top, title).expect("title column");
    (top + 1..screen.height())
        .find_map(|y| {
            let x = screen.column_of(y, text)?;
            (x + 4 >= left).then_some((x, y))
        })
        .unwrap_or_else(|| panic!("no row {text:?}:\n{}", screen.text()))
}

#[test]
fn a_click_on_a_layer_of_the_history_matrix_compares_it_as_enter_does() {
    let (_fixture, _backend, _, mut scenario) = reopened_after_a_restack(TestBackend::default());
    scenario.key("shift+b");
    let screen = settled(&mut scenario);
    let (_, y) = panel_row(&screen, "Stack history", "#101 Layer 101");
    // The second column: after the push, which is compared with the first.
    let x = screen
        .column_of(y, "+")
        .expect("the push that changed #101");
    // A press that ends elsewhere picks nothing.
    scenario.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
    scenario.mouse(MouseEventKind::Up(MouseButton::Left), x, y + 1);
    let screen = settled(&mut scenario);
    assert!(screen.contains("Stack history"), "{}", screen.text());

    scenario.click(x, y);
    let screen = settled(&mut scenario);
    assert!(!screen.contains("Stack history"), "{}", screen.text());
    let review = scenario.surface().review().expect("review");
    let picked: Vec<u64> = review
        .comparing()
        .picks()
        .keys()
        .map(|pull| pull.number)
        .collect();
    assert_eq!(picked, [101]);
}

#[test]
fn a_click_on_a_version_compares_it_as_enter_does() {
    let (_fixture, _backend, _, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let screen = run(&mut scenario, "Compare versions of this pull request");
    let title = "Versions of #";
    assert!(screen.contains(title), "{}", screen.text());
    let (x, y) = panel_row(&screen, title, "v1");
    scenario.click(x, y);
    let screen = settled(&mut scenario);
    assert!(!screen.contains(title), "{}", screen.text());
    let review = scenario.surface().review().expect("review");
    assert!(!review.comparing().picks().is_empty());
}
