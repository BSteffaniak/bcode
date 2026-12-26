//! The app: home groups, filtering, suggestions from fixture repository
//! state (with and without a review-source provider), continue-latest, rename, archive and
//! restore, route transitions that keep home and review state, entries that resolve before the
//! review opens, and saving a transient review.

use crate::action::Action;
use crate::app::{ReviewApp, RouteName};
use crate::config::ReviewViewConfig;
use crate::entry::{Entry, TRANSIENT_WORKSPACE_ID};
use crate::home::model::{RowKey, SuggestionAction};
use crate::notes::NoteScope;
use crate::testing::backend::TestBackend;
use crate::testing::fake_provider::{
    FAKE_OLD_REPOSITORY, FAKE_OTHER_REPOSITORY, FAKE_PROVIDER, FAKE_REPOSITORY, FAKE_REQUESTED,
    FakeProvider,
};
use crate::testing::fixture::{BASE_BRANCH, FixtureSpec, GitFixture, HEAD_BRANCH};
use crate::testing::harness::{Scenario, Screen};
use bcode_code_review_models::{
    CreateReviewWorkspaceRequest, CreateReviewWorkspaceResponse, GetReviewWorkspaceRequest,
    GetReviewWorkspaceResponse, ListDraftsRequest, ListDraftsResponse, ListReviewWorkspacesRequest,
    ListReviewWorkspacesResponse, REVIEW_SOURCE_ERROR_UNAUTHENTICATED, ReviewSource,
    ReviewSourceKind, ReviewWorkspace, ReviewedRevision, UpdateReviewWorkspaceRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// A fixture whose `origin/HEAD` points at the base branch, so the current branch has a base.
pub(super) fn fixture() -> GitFixture {
    let fixture = GitFixture::generate(FixtureSpec::small());
    fixture.run(&["update-ref", "refs/remotes/origin/main", BASE_BRANCH]);
    fixture.run(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    fixture
}

pub(super) fn app(fixture: &GitFixture, backend: &Arc<TestBackend>, entry: Entry) -> ReviewApp {
    ReviewApp::new(
        backend.services(),
        fixture.root().to_path_buf(),
        ReviewViewConfig::default(),
        entry,
    )
    .with_scroll_motion(Duration::ZERO)
}

/// Frame until the app issues no more work and the screen stops changing.
pub(super) fn settled(scenario: &mut Scenario<ReviewApp>) -> Screen {
    let mut previous = scenario.frame();
    for _ in 0..64 {
        let screen = scenario.frame();
        let app = scenario.surface();
        let idle = scenario.host().pending_tasks() == 0
            && app.home().is_none_or(|home| home.loading() == 0)
            && app
                .review()
                .is_none_or(|review| review.outstanding_requests() == 0);
        if idle && screen.text() == previous.text() {
            return screen;
        }
        previous = screen;
    }
    panic!("app did not settle:\n{}", previous.text());
}

pub(super) fn open(
    fixture: &GitFixture,
    backend: &Arc<TestBackend>,
    entry: Entry,
    width: u16,
    height: u16,
) -> (Scenario<ReviewApp>, Screen) {
    // One host serves the screen and Bcode, as in the app.
    let mut scenario =
        Scenario::with_shared_host(app(fixture, backend, entry), backend.host(), width, height);
    let screen = settled(&mut scenario);
    (scenario, screen)
}

pub(super) fn create(
    backend: &TestBackend,
    fixture: &GitFixture,
    title: &str,
    sources: Vec<ReviewSourceKind>,
) -> ReviewWorkspace {
    let response: CreateReviewWorkspaceResponse = backend.call_now(CreateReviewWorkspaceRequest {
        repo_path: fixture.root().display().to_string(),
        title: Some(title.to_owned()),
        sources: sources
            .into_iter()
            .enumerate()
            .map(|(index, kind)| ReviewSource {
                id: format!("source-{}", index + 1),
                label: kind.label(),
                kind,
                included: true,
            })
            .collect(),
        presentation: None,
    });
    response.workspace
}

pub(super) fn update(backend: &TestBackend, workspace: &ReviewWorkspace) {
    let _ = backend.call_now(UpdateReviewWorkspaceRequest {
        repo_path: workspace.repo_root.clone(),
        workspace: workspace.clone(),
        base: None,
    });
}

pub(super) fn stored(backend: &TestBackend, fixture: &GitFixture, id: &str) -> ReviewWorkspace {
    let response: GetReviewWorkspaceResponse = backend.call_now(GetReviewWorkspaceRequest {
        repo_path: fixture.root().display().to_string(),
        workspace_id: id.to_owned(),
    });
    response.workspace.expect("stored workspace")
}

pub(super) fn listed(backend: &TestBackend, fixture: &GitFixture) -> Vec<ReviewWorkspace> {
    let response: ListReviewWorkspacesResponse = backend.call_now(ListReviewWorkspacesRequest {
        repo_path: fixture.root().display().to_string(),
        include_archived: true,
    });
    response.workspaces
}

fn rows(scenario: &Scenario<ReviewApp>) -> Vec<String> {
    scenario.surface().home().expect("home").row_labels()
}

fn closed(scenario: &Scenario<ReviewApp>) -> bool {
    scenario
        .actions()
        .iter()
        .any(|action| matches!(action, Action::Close { .. }))
}

fn rev_parse(fixture: &GitFixture, rev: &str) -> String {
    fixture.git(&["rev-parse", rev]).trim().to_owned()
}

#[test]
fn home_groups_reviews_collapses_archived_and_restores() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    create(
        &backend,
        &fixture,
        "Alpha",
        vec![ReviewSourceKind::LastCommit],
    );
    create(&backend, &fixture, "Beta", Vec::new());
    let mut gamma = create(
        &backend,
        &fixture,
        "Gamma",
        vec![ReviewSourceKind::IndexStaged],
    );
    gamma.archived_at_ms = Some(1);
    update(&backend, &gamma);

    let (mut scenario, screen) = open(&fixture, &backend, Entry::Home, 160, 40);
    assert_eq!(scenario.surface().route_name(), RouteName::Home);
    assert_eq!(
        rows(&scenario),
        [
            "Needs attention (1)",
            "Beta",
            "In progress (1)",
            "Alpha",
            "+Archived (1)"
        ]
    );
    for text in [
        "Code reviews",
        "Needs attention",
        "In progress",
        "Alpha",
        "Beta",
        "Preview",
    ] {
        assert!(screen.contains(text), "{text} missing:\n{}", screen.text());
    }
    assert!(
        !screen.contains("Gamma"),
        "archived reviews start collapsed"
    );
    // The first review row is selected and previewed.
    assert_eq!(
        scenario.surface().home().unwrap().selected(),
        Some(&RowKey::Review(
            listed(&backend, &fixture)
                .iter()
                .find(|workspace| workspace.title == "Beta")
                .unwrap()
                .id
                .clone()
        ))
    );
    // Unfold the archived group from its heading.
    scenario.key("shift+g");
    scenario.key("enter");
    let screen = settled(&mut scenario);
    assert!(screen.contains("Gamma"));
    // An archived review does not open; restoring it moves it back.
    scenario.key("shift+g");
    scenario.key("enter");
    assert_eq!(scenario.surface().route_name(), RouteName::Home);
    assert!(
        scenario
            .surface()
            .home()
            .unwrap()
            .status()
            .is_some_and(|status| status.contains("archived"))
    );
    scenario.key("shift+r");
    settled(&mut scenario);
    assert!(
        stored(&backend, &fixture, &gamma.id)
            .archived_at_ms
            .is_none()
    );
    assert_eq!(
        rows(&scenario),
        [
            "Needs attention (1)",
            "Beta",
            "In progress (2)",
            "Gamma",
            "Alpha"
        ]
    );
    assert!(
        scenario
            .surface()
            .home()
            .unwrap()
            .toasts()
            .iter()
            .any(|toast| toast.contains("restored"))
    );
}

#[test]
fn home_filter_matches_titles_and_sources_and_narrow_screens_degrade() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    create(
        &backend,
        &fixture,
        "Parser cleanup",
        vec![ReviewSourceKind::LastCommit],
    );
    create(
        &backend,
        &fixture,
        "Release notes",
        vec![ReviewSourceKind::IndexStaged],
    );
    // Wide graphemes and combining marks in a title.
    create(
        &backend,
        &fixture,
        "漢字レビュー 🙂 e\u{301}",
        vec![ReviewSourceKind::LastCommit],
    );
    let (mut scenario, screen) = open(&fixture, &backend, Entry::Home, 140, 40);
    assert!(screen.contains("漢字レビュー"));
    scenario.key("/");
    scenario.paste("staged");
    let screen = settled(&mut scenario);
    assert_eq!(rows(&scenario), ["In progress (1)", "Release notes"]);
    assert!(screen.contains("1 of 3"));
    // Typing never reaches home actions.
    scenario.key("q");
    let screen = settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Home);
    assert_eq!(rows(&scenario), Vec::<String>::new());
    assert!(screen.contains("No matching reviews"));
    scenario.key("esc");
    settled(&mut scenario);
    assert_eq!(rows(&scenario).len(), 4);
    scenario.paste("漢字");
    assert_eq!(
        rows(&scenario).len(),
        4,
        "the filter is not focused any more"
    );

    // Narrow: the preview and secondary columns drop, and nothing is cut mid-glyph.
    for (width, height) in [(60, 30), (31, 12), (12, 5), (2, 3), (1, 1)] {
        scenario.resize(width, height);
        let screen = settled(&mut scenario);
        assert!(!screen.contains("Preview"), "{width}x{height}");
        if height >= 30 {
            assert!(
                screen.contains("Parser"),
                "{width}x{height}:\n{}",
                screen.text()
            );
        }
    }
}

#[test]
fn the_current_branchs_stack_is_suggested_when_the_recent_list_misses_its_pull_request() {
    let fixture = fixture();
    // #100 (the current branch's pull request) is too old for the provider's recent list.
    let backend = Arc::new(
        TestBackend::default().with_provider(FakeProvider::new(fixture.root()).unlisted(&[100])),
    );
    let (scenario, _) = open(&fixture, &backend, Entry::Home, 160, 40);
    let titles = scenario.surface().home().unwrap().suggestion_titles();
    assert!(titles.contains(&"Stack of #100 (4 layers)"), "{titles:?}");
    assert!(
        backend.provider().unwrap().calls().contains(&format!(
            "{} {HEAD_BRANCH}",
            bcode_code_review_models::review_source_contract::OP_PULLS_LIST.as_str()
        )),
        "{:?}",
        backend.provider().unwrap().calls()
    );
}

#[test]
fn suggestions_follow_repository_state_and_the_provider() {
    let fixture = fixture();
    // Without a provider: uncommitted changes, the branch ahead of its base, and the wizard.
    let backend = Arc::new(TestBackend::default());
    let (scenario, screen) = open(&fixture, &backend, Entry::Home, 160, 40);
    assert_eq!(
        scenario.surface().home().unwrap().suggestion_titles(),
        [
            "Uncommitted changes",
            "Branch main",
            "New review…",
            "Review files or folders…"
        ]
    );
    assert!(screen.contains("1 commit ahead of origin/main"));
    assert!(screen.contains("Start a review"));

    // With a provider: the stack of the current branch's pull request and review requests.
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    // A review whose head moved since its recorded pass.
    let mut moved = create(
        &backend,
        &fixture,
        "Old pass",
        vec![ReviewSourceKind::LastCommit],
    );
    moved.reviewed_revisions = BTreeMap::from([(
        "source-1".to_owned(),
        ReviewedRevision {
            reviewed_base_oid: None,
            reviewed_head_oid: Some(rev_parse(&fixture, BASE_BRANCH)),
            recorded_at_ms: Some(1),
        },
    )]);
    update(&backend, &moved);
    let (mut scenario, screen) = open(&fixture, &backend, Entry::Home, 160, 40);
    let home = scenario.surface().home().unwrap();
    assert_eq!(
        home.suggestion_titles(),
        [
            "Uncommitted changes",
            "Branch main",
            "Stack of #100 (4 layers)",
            &format!("Review requested: #{FAKE_REQUESTED}"),
            "New commits: Old pass",
            "New review…",
            "Review files or folders…",
        ]
    );
    assert!(home.stats(&moved.id).is_some_and(|stats| stats.new_commits));
    assert_eq!(rows(&scenario)[0], "Needs attention (1)");
    assert!(screen.contains("Stack of #100"));
    // Starting the review-requested suggestion (key 4) opens that pull request.
    assert_eq!(
        home.suggestions()[3].action,
        SuggestionAction::Start(Entry::Sources {
            title: Some(format!("#{FAKE_REQUESTED} Layer {FAKE_REQUESTED}")),
            sources: vec![ReviewSourceKind::PullRequest {
                provider: FAKE_PROVIDER.to_owned(),
                repository: FAKE_REPOSITORY.to_owned(),
                number: FAKE_REQUESTED,
            }],
        })
    );
    scenario.key("4");
    settled(&mut scenario);
    let review = scenario.surface().review().expect("review route");
    assert!(review.document().is_some_and(|doc| !doc.is_empty()));
    assert!(backend.provider().unwrap().calls().contains(&format!(
        "{} #{FAKE_REQUESTED}",
        bcode_code_review_models::review_source_contract::OP_PULL_FETCH.as_str()
    )));

    // A failing provider (no credentials) keeps every local suggestion and says why.
    let backend = Arc::new(
        TestBackend::default().with_provider(
            FakeProvider::new(fixture.root())
                .failing_pulls(REVIEW_SOURCE_ERROR_UNAUTHENTICATED, "token missing"),
        ),
    );
    let (scenario, screen) = open(&fixture, &backend, Entry::Home, 160, 40);
    assert_eq!(
        scenario.surface().home().unwrap().suggestion_titles(),
        [
            "Uncommitted changes",
            "Branch main",
            "New review…",
            "Review files or folders…"
        ]
    );
    assert!(screen.contains("not signed in"), "{}", screen.text());
}

#[test]
fn continue_latest_and_exit_return_home_keeping_state() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    create(
        &backend,
        &fixture,
        "Older",
        vec![ReviewSourceKind::IndexStaged],
    );
    let latest = create(
        &backend,
        &fixture,
        "Latest",
        vec![ReviewSourceKind::LastCommit],
    );
    let (mut scenario, _) = open(&fixture, &backend, Entry::Home, 140, 40);
    // Home keeps its filter while a review is open.
    scenario.key("/");
    scenario.paste("e");
    scenario.key("enter");
    scenario.key("c");
    let screen = settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Review);
    assert!(screen.contains("Latest"));
    let review = scenario.surface().review().unwrap();
    assert_eq!(review.workspace().unwrap().id, latest.id);
    assert!(!review.is_transient());
    // Mark the first file viewed and the pass complete; leaving saves both.
    scenario.key("v");
    settled(&mut scenario);
    scenario.key("shift+m");
    assert!(
        scenario
            .surface()
            .review()
            .unwrap()
            .toasts()
            .contains(&"Review pass recorded")
    );
    scenario.key("q");
    let screen = settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Home);
    assert!(!closed(&scenario), "leaving a review returns home");
    assert!(screen.contains("Code reviews"));
    let saved = stored(&backend, &fixture, &latest.id);
    assert_eq!(saved.viewed_files.len(), 1);
    assert_eq!(
        saved
            .reviewed_revisions
            .get("source-1")
            .and_then(|revision| revision.reviewed_head_oid.clone()),
        Some(rev_parse(&fixture, HEAD_BRANCH))
    );
    // Home reloaded (the viewed count shows) and kept its filter.
    assert!(screen.contains("1/"), "{}", screen.text());
    assert!(screen.contains("2 of 2"), "{}", screen.text());
    // Reopening restores the review state.
    scenario.key("c");
    settled(&mut scenario);
    let doc = scenario.surface().review().unwrap().document().unwrap();
    assert_eq!(doc.viewed_progress().viewed, 1);
    assert_eq!(scenario.surface().opened_reviews(), 2);
    // `q` leaves the review; on home `esc` clears the filter and `q` closes the app.
    scenario.key("q");
    settled(&mut scenario);
    scenario.key("esc");
    settled(&mut scenario);
    assert_eq!(rows(&scenario).len(), 3);
    assert!(!closed(&scenario));
    scenario.key("q");
    assert!(closed(&scenario));
}

#[test]
fn rename_and_archive_update_the_store_and_the_table() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let review = create(
        &backend,
        &fixture,
        "Draft",
        vec![ReviewSourceKind::LastCommit],
    );
    let (mut scenario, _) = open(&fixture, &backend, Entry::Home, 140, 40);
    scenario.key("r");
    scenario.paste(" two");
    scenario.key("enter");
    let screen = settled(&mut scenario);
    assert_eq!(stored(&backend, &fixture, &review.id).title, "Draft two");
    assert!(screen.contains("Draft two"));
    // An empty title is refused.
    scenario.key("r");
    for _ in 0.."Draft two".len() {
        scenario.key("backspace");
    }
    scenario.key("enter");
    assert!(
        scenario
            .surface()
            .home()
            .unwrap()
            .status()
            .is_some_and(|status| status.contains("title"))
    );
    scenario.key("esc");
    scenario.key("x");
    settled(&mut scenario);
    assert!(
        stored(&backend, &fixture, &review.id)
            .archived_at_ms
            .is_some()
    );
    assert_eq!(rows(&scenario), ["+Archived (1)"]);
}

#[test]
fn entries_resolve_pull_requests_stacks_and_resume_before_opening() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let pr = Entry::PullRequest {
        reference: format!("https://example.com/{FAKE_REPOSITORY}/pull/101"),
    };
    let (scenario, screen) = open(&fixture, &backend, pr, 140, 40);
    let review = scenario.surface().review().expect("review route");
    assert!(review.is_transient());
    assert!(screen.contains("#101 Layer 101"), "{}", screen.text());

    let (scenario, _) = open(
        &fixture,
        &backend,
        Entry::Stack { reference: None },
        140,
        40,
    );
    let workspace = scenario.surface().review().unwrap().workspace().unwrap();
    // The whole stack, with its layers joined so the view can switch to them.
    let kinds: Vec<&ReviewSourceKind> = workspace.sources.iter().map(|s| &s.kind).collect();
    let layer = |number| ReviewSourceKind::StackLayer {
        provider: FAKE_PROVIDER.to_owned(),
        repository: FAKE_REPOSITORY.to_owned(),
        number,
    };
    assert_eq!(
        kinds,
        [
            &layer(100),
            &layer(101),
            &layer(102),
            &layer(103),
            &ReviewSourceKind::Stack {
                provider: FAKE_PROVIDER.to_owned(),
                repository: FAKE_REPOSITORY.to_owned(),
                top: 103,
            }
        ]
    );
    let (rail, selected) = scenario.surface().review().unwrap().rail();
    assert_eq!(
        selected
            .and_then(|index| rail.get(index))
            .map(|tab| tab.starts_with("Whole stack")),
        Some(true),
        "{rail:?}"
    );

    let saved = create(
        &backend,
        &fixture,
        "Resumable",
        vec![ReviewSourceKind::LastCommit],
    );
    let (scenario, _) = open(
        &fixture,
        &backend,
        Entry::Resume { workspace_id: None },
        140,
        40,
    );
    assert_eq!(
        scenario.surface().review().unwrap().workspace().unwrap().id,
        saved.id
    );

    // `esc` while an entry resolves abandons it for home.
    let entry = Entry::Stack { reference: None };
    let mut scenario = Scenario::new(app(&fixture, &backend, entry), 140, 40);
    let screen = scenario.render();
    assert!(
        screen.contains("Finding the current branch"),
        "{}",
        screen.text()
    );
    scenario.key("esc");
    settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Home);

    // Without a provider the pull request entry explains what is missing; esc goes home.
    let backend = Arc::new(TestBackend::default());
    let entry = Entry::PullRequest {
        reference: "7".to_owned(),
    };
    let (mut scenario, screen) = open(&fixture, &backend, entry, 140, 40);
    assert_eq!(scenario.surface().route_name(), RouteName::Opening);
    assert!(
        scenario
            .surface()
            .opening_error()
            .is_some_and(|error| error.contains("review-source provider"))
    );
    assert!(screen.contains("Could not open the review"));
    scenario.key("esc");
    settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Home);
}

#[test]
fn saving_a_transient_review_makes_it_durable_with_its_drafts() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let entry = Entry::Sources {
        title: None,
        sources: vec![ReviewSourceKind::LastCommit],
    };
    let (mut scenario, screen) = open(&fixture, &backend, entry, 140, 40);
    assert!(scenario.surface().review().unwrap().is_transient());
    assert!(screen.contains("Last commit"));
    // A review-level comment before saving.
    scenario.key("shift+c");
    scenario.paste("keep me");
    scenario.key("ctrl+s");
    settled(&mut scenario);
    scenario.key("v");
    settled(&mut scenario);
    scenario.key("ctrl+s");
    settled(&mut scenario);
    let review = scenario.surface().review().unwrap();
    assert!(!review.is_transient());
    assert!(review.toasts().contains(&"Review saved"));
    let id = review.workspace().unwrap().id.clone();
    assert_ne!(id, TRANSIENT_WORKSPACE_ID);
    let saved = stored(&backend, &fixture, &id);
    assert_eq!(saved.title, "Last commit");
    assert_eq!(saved.viewed_files.len(), 1);
    let drafts = |workspace: &ReviewWorkspace| {
        let scope = NoteScope::for_workspace(workspace);
        let response: ListDraftsResponse = backend.call_now(ListDraftsRequest {
            repo_path: scope.repo_path.display().to_string(),
            target: scope.target,
            scope: scope.scope,
        });
        response
            .drafts
            .into_iter()
            .map(|draft| draft.body)
            .collect::<Vec<_>>()
    };
    assert_eq!(drafts(&saved), ["keep me"]);
    let mut transient = saved;
    transient.id = TRANSIENT_WORKSPACE_ID.to_owned();
    assert_eq!(drafts(&transient), Vec::<String>::new(), "drafts moved");
    // Saving again says it is saved already; leaving lists it on home.
    scenario.key("ctrl+s");
    assert!(
        scenario
            .surface()
            .review()
            .unwrap()
            .status()
            .is_some_and(|status| status.contains("already saved"))
    );
    scenario.key("q");
    let screen = settled(&mut scenario);
    assert_eq!(rows(&scenario)[1], "Last commit");
    // Its preview counts its one draft in the singular.
    assert!(screen.contains("Preview"), "{}", screen.text());
    assert!(screen.contains("1 draft "), "{}", screen.text());
    assert!(!screen.contains("1 drafts"), "{}", screen.text());
}

/// Unsaved reviews keep their comments per target: another target's unsaved review
/// does not show them, reopening the same target does, and saving moves them out of it.
#[test]
fn unsaved_reviews_keep_their_comments_per_target() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let last_commit = || Entry::Sources {
        title: None,
        sources: vec![ReviewSourceKind::LastCommit],
    };
    let branch = || Entry::Sources {
        title: None,
        sources: vec![ReviewSourceKind::BranchCompare {
            base_branch: BASE_BRANCH.to_owned(),
            head_branch: HEAD_BRANCH.to_owned(),
            merge_base: true,
        }],
    };
    let comment = |scenario: &mut Scenario<ReviewApp>, body: &str| {
        scenario.key("shift+c");
        scenario.paste(body);
        scenario.key("ctrl+s");
        settled(scenario)
    };
    let (mut scenario, _) = open(&fixture, &backend, last_commit(), 140, 40);
    let screen = comment(&mut scenario, "about the last commit");
    assert!(
        screen.contains("about the last commit"),
        "{}",
        screen.text()
    );

    // Another target's unsaved review starts without it.
    let (mut scenario, screen) = open(&fixture, &backend, branch(), 140, 40);
    assert!(scenario.surface().review().unwrap().is_transient());
    assert!(
        !screen.contains("about the last commit"),
        "{}",
        screen.text()
    );
    let screen = comment(&mut scenario, "about the branch");
    assert!(screen.contains("about the branch"), "{}", screen.text());

    // Reopening each target shows its own comments only.
    let (_, screen) = open(&fixture, &backend, last_commit(), 140, 40);
    assert!(
        screen.contains("about the last commit"),
        "{}",
        screen.text()
    );
    assert!(!screen.contains("about the branch"), "{}", screen.text());
    let (_, screen) = open(&fixture, &backend, branch(), 140, 40);
    assert!(screen.contains("about the branch"), "{}", screen.text());
    assert!(
        !screen.contains("about the last commit"),
        "{}",
        screen.text()
    );

    // Saving the last-commit review moves its comment into the saved review and out of the
    // unsaved scope; the branch review's comment stays where it was.
    let (mut scenario, _) = open(&fixture, &backend, last_commit(), 140, 40);
    scenario.key("ctrl+s");
    settled(&mut scenario);
    let saved = scenario
        .surface()
        .review()
        .unwrap()
        .workspace()
        .unwrap()
        .id
        .clone();
    assert_ne!(saved, TRANSIENT_WORKSPACE_ID);
    let resume = Entry::Resume {
        workspace_id: Some(saved),
    };
    let (_, screen) = open(&fixture, &backend, resume, 140, 40);
    assert!(
        screen.contains("about the last commit"),
        "{}",
        screen.text()
    );
    let (_, screen) = open(&fixture, &backend, last_commit(), 140, 40);
    assert!(
        !screen.contains("about the last commit"),
        "{}",
        screen.text()
    );
    let (_, screen) = open(&fixture, &backend, branch(), 140, 40);
    assert!(screen.contains("about the branch"), "{}", screen.text());
}

/// Unsaved reviews keep their viewed files per target across exit and reopen, like their
/// comments, and saving the review takes them along.
#[test]
fn unsaved_reviews_keep_their_viewed_files_per_target() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let last_commit = || Entry::Sources {
        title: None,
        sources: vec![ReviewSourceKind::LastCommit],
    };
    let viewed = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .and_then(|review| review.document())
            .map_or(0, |doc| doc.viewed_progress().viewed)
    };
    let (mut scenario, _) = open(&fixture, &backend, last_commit(), 140, 40);
    assert!(scenario.surface().review().unwrap().is_transient());
    assert_eq!(viewed(&scenario), 0);
    scenario.key("v");
    settled(&mut scenario);
    assert_eq!(viewed(&scenario), 1);
    scenario.key("q");
    settled(&mut scenario);

    // Reopened: still viewed, and home lists no extra review for the stored state.
    let (mut scenario, _) = open(&fixture, &backend, last_commit(), 140, 40);
    assert_eq!(viewed(&scenario), 1);
    assert_eq!(listed(&backend, &fixture), Vec::new());
    // Another target's unsaved review does not see it.
    let branch = Entry::Sources {
        title: None,
        sources: vec![ReviewSourceKind::BranchCompare {
            base_branch: BASE_BRANCH.to_owned(),
            head_branch: HEAD_BRANCH.to_owned(),
            merge_base: true,
        }],
    };
    let (other, _) = open(&fixture, &backend, branch, 140, 40);
    assert_eq!(viewed(&other), 0);

    // Saving moves the viewed file into the saved review.
    scenario.key("ctrl+s");
    settled(&mut scenario);
    let saved = scenario
        .surface()
        .review()
        .unwrap()
        .workspace()
        .unwrap()
        .id
        .clone();
    assert_eq!(stored(&backend, &fixture, &saved).viewed_files.len(), 1);
    let (scenario, _) = open(&fixture, &backend, last_commit(), 140, 40);
    assert_eq!(viewed(&scenario), 0, "the unsaved scope no longer has it");
}

/// Store a complete guide `guide-1` under `scope`.
fn seed_guide(backend: &TestBackend, scope: &crate::notes::NoteScope) {
    let _ = backend.call_now(bcode_code_review_models::CreateReviewGuideRequest {
        repo_path: scope.repo_path.clone(),
        target: scope.target.clone(),
        scope: scope.scope.clone(),
        guide: bcode_code_review_models::ReviewGuide {
            guide_id: "guide-1".to_owned(),
            review_key: String::new(),
            scope: bcode_code_review_models::GuideScope::Review,
            parent_guide_id: None,
            title: "Walkthrough".to_owned(),
            current_version: 1,
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        },
        version: bcode_code_review_models::GuideVersion {
            guide_id: "guide-1".to_owned(),
            version: 1,
            schema_version: bcode_code_review_models::REVIEW_GUIDE_SCHEMA_VERSION,
            heads: std::collections::BTreeMap::new(),
            based_on: None,
            origin: bcode_code_review_models::GuideOrigin::default(),
            status: bcode_code_review_models::GuideStatus::Complete,
            generation: None,
            outline: Vec::new(),
            citations: std::collections::BTreeMap::new(),
            retired_sections: Vec::new(),
            created_at_ms: 1,
            updated_at_ms: 1,
        },
    });
}

/// Saving an unsaved review moves every viewed mark, threads included, and its guides out of the
/// unsaved scope: reopening the same target unsaved starts with nothing viewed and no guide.
#[test]
fn saving_an_unsaved_review_leaves_no_viewed_threads_or_guides_behind() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let (scenario, _) = open(
        &fixture,
        &backend,
        Entry::Sources {
            title: None,
            sources: vec![ReviewSourceKind::LastCommit],
        },
        140,
        40,
    );
    let mut transient = scenario
        .surface()
        .review()
        .and_then(|review| review.workspace())
        .cloned()
        .expect("an unsaved review");
    assert_eq!(transient.id, TRANSIENT_WORKSPACE_ID);
    transient
        .viewed_threads
        .push(bcode_code_review_models::ThreadViewMark {
            thread_id: "thread-1".to_owned(),
            comment_ids: vec!["comment-1".to_owned()],
            viewed_at_ms: 1,
        });
    let scope = bcode_code_review::scope::annotation_workspace_id(&transient);
    let unsaved = crate::notes::NoteScope::for_workspace(&transient);
    let guides = |scope: &crate::notes::NoteScope| {
        backend
            .call_now(bcode_code_review_models::ListReviewGuidesRequest {
                repo_path: scope.repo_path.clone(),
                target: scope.target.clone(),
                scope: scope.scope.clone(),
                include_archived: true,
            })
            .guides
            .into_iter()
            .map(|record| record.guide.guide_id)
            .collect::<Vec<_>>()
    };
    seed_guide(&backend, &unsaved);
    assert_eq!(guides(&unsaved), ["guide-1"]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let saved = runtime
        .block_on(crate::loader::save_as(
            backend.services(),
            transient,
            crate::notes::LoadedNotes::default(),
        ))
        .expect("saved");
    assert_eq!(
        stored(&backend, &fixture, &saved.id).viewed_threads.len(),
        1
    );
    let left = stored(&backend, &fixture, &scope);
    assert!(
        left.viewed_threads.is_empty(),
        "the unsaved scope kept {:?}",
        left.viewed_threads
    );
    assert_eq!(
        guides(&crate::notes::NoteScope::for_workspace(&saved)),
        ["guide-1"],
        "the guide moves with the review"
    );
    assert!(
        guides(&unsaved).is_empty(),
        "the unsaved scope keeps no guide"
    );
}

#[test]
fn home_clicks_start_suggestions_and_open_reviews_where_painted() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let review = create(
        &backend,
        &fixture,
        "Clickable",
        vec![ReviewSourceKind::LastCommit],
    );
    create(
        &backend,
        &fixture,
        "Other",
        vec![ReviewSourceKind::IndexStaged],
    );
    let (mut scenario, screen) = open(&fixture, &backend, Entry::Home, 140, 40);
    let point = screen.find("Branch main").expect("suggestion painted");
    scenario.click(point.x, point.y);
    let screen = settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Review);
    let workspace = scenario.surface().review().unwrap().workspace().unwrap();
    assert_eq!(
        workspace.sources[0].kind,
        ReviewSourceKind::CurrentBranch { base: None }
    );
    assert!(screen.contains(HEAD_BRANCH));
    scenario.key("q");
    let screen = settled(&mut scenario);
    // The first click selects a row, a press on the selected row opens it.
    let point = screen.find("Clickable").expect("row painted");
    scenario.click(point.x, point.y);
    settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Home);
    assert_eq!(
        scenario.surface().home().unwrap().selected(),
        Some(&RowKey::Review(review.id.clone()))
    );
    scenario.click(point.x, point.y);
    settled(&mut scenario);
    assert_eq!(
        scenario.surface().review().unwrap().workspace().unwrap().id,
        review.id
    );
}

#[test]
fn commits_that_are_not_a_chain_show_each_part_label_once() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let first = rev_parse(&fixture, crate::testing::fixture::STACK_BRANCHES[0]);
    let last = rev_parse(&fixture, crate::testing::fixture::STACK_BRANCHES[2]);
    let workspace = create(
        &backend,
        &fixture,
        "Two commits",
        vec![ReviewSourceKind::Commits {
            revs: vec![first, last],
        }],
    );
    // Compact file headers, so both parts fit on one screen.
    let config = ReviewViewConfig {
        file_header: crate::config::view::FileHeaderDensity::Compact,
        ..ReviewViewConfig::default()
    };
    let entry = Entry::Resume {
        workspace_id: Some(workspace.id),
    };
    let app = ReviewApp::new(
        backend.services(),
        fixture.root().to_path_buf(),
        config,
        entry,
    )
    .with_scroll_motion(Duration::ZERO);
    let mut scenario = Scenario::new(app, 200, 50);
    let screen = settled(&mut scenario);
    let doc = scenario
        .surface()
        .review()
        .expect("review")
        .document()
        .expect("document");
    let headers: Vec<String> = doc
        .groups()
        .filter_map(|group| Some(group.source.part.as_ref()?.label.clone()))
        .collect();
    assert_eq!(headers.len(), 2, "{}", screen.text());
    for part in headers {
        let row = screen.find(&part).expect("part label painted");
        assert_eq!(
            screen.row_text(row.y).matches(part.as_str()).count(),
            1,
            "{}",
            screen.text()
        );
    }
}

#[test]
fn an_empty_home_invites_a_first_review() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let (mut scenario, screen) = open(&fixture, &backend, Entry::Home, 120, 36);
    assert!(
        screen.contains("Your next review starts here"),
        "{}",
        screen.text()
    );
    assert!(
        screen.contains("press n for a new review"),
        "{}",
        screen.text()
    );
    assert_eq!(rows(&scenario), Vec::<String>::new());
    scenario.key("n");
    settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::NewReview);
    scenario.key("esc");
    settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::Home);
}

/// A stored review with path-only viewed files, an older presentation state, and drafts whose
/// anchors record neither head nor blob.
#[test]
fn a_review_with_path_only_viewed_marks_opens_with_its_viewed_files_and_drafts() {
    use bcode_code_review::document::{AnchorPlacement, LineKind, ReviewItem};
    use bcode_code_review_models::{SaveDraftRequest, SaveDraftResponse};
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_conversation_config(super::inline_cards()));
    let workspace = create(
        &backend,
        &fixture,
        "Earlier review",
        vec![ReviewSourceKind::BranchCompare {
            base_branch: BASE_BRANCH.to_owned(),
            head_branch: HEAD_BRANCH.to_owned(),
            merge_base: true,
        }],
    );
    let resume = || Entry::Resume {
        workspace_id: Some(workspace.id.clone()),
    };
    // The anchor of the first added line, recorded without head or blob.
    let mut anchor = {
        let (scenario, _) = open(&fixture, &backend, resume(), 140, 40);
        let doc = scenario.surface().review().unwrap().document().unwrap();
        let index = (0..doc.len())
            .find(|index| {
                matches!(doc.item(*index), Some(ReviewItem::Line(line)) if line.kind == LineKind::Added)
                    || matches!(doc.item(*index), Some(ReviewItem::LinePair(pair))
                        if pair.new.as_ref().is_some_and(|side| side.kind == LineKind::Added))
            })
            .expect("an added line");
        doc.anchor_for(&doc.item(index).unwrap().key())
            .expect("line anchor")
            .to_draft_anchor()
    };
    anchor.head_oid = None;
    anchor.blob_oid = None;
    let scope = NoteScope::for_workspace(&workspace);
    let _: SaveDraftResponse = backend.call_now(SaveDraftRequest {
        thread_id: None,
        repo_path: scope.repo_path.display().to_string(),
        target: scope.target,
        scope: scope.scope,
        anchor: anchor.clone(),
        body: "written earlier".to_owned(),
    });
    let mut legacy = serde_json::to_value(&workspace).expect("workspace encodes");
    legacy["viewed_files"] = serde_json::json!([anchor.file_path]);
    legacy["presentation_state"] = serde_json::json!({
        "schema_version": 1,
        "selected_path": anchor.file_path,
        "sidebar_mode": "files",
        "sidebar_visible": true,
        "thread_filter": "open",
        "show_resolved_threads": true,
        "collapsed_thread_keys": ["thread:1"],
    });
    let _ = backend.call_now(UpdateReviewWorkspaceRequest {
        repo_path: fixture.root().display().to_string(),
        workspace: serde_json::from_value(legacy).expect("stored workspace decodes"),
        base: None,
    });
    let (mut scenario, screen) = open(&fixture, &backend, resume(), 140, 40);
    assert_eq!(scenario.surface().route_name(), RouteName::Review);
    let doc = scenario.surface().review().unwrap().document().unwrap();
    assert_eq!(doc.viewed_progress().viewed, 1, "{}", screen.text());
    // The viewed file is folded; opened, its draft is on its line.
    let file = doc
        .file_keys()
        .find(|file| file.path == anchor.file_path)
        .cloned()
        .expect("the viewed file");
    assert!(doc.is_collapsed(&file));
    // Its chevron opens it.
    let at = scenario
        .frame()
        .find("▸")
        .expect("the folded file's chevron");
    scenario.click(at.x, at.y);
    let screen = settled(&mut scenario);
    let doc = scenario.surface().review().unwrap().document().unwrap();
    let placements: Vec<AnchorPlacement> = (0..doc.len())
        .filter_map(|index| match doc.item(index) {
            Some(ReviewItem::Thread(thread)) => Some(thread.placement),
            _ => None,
        })
        .collect();
    assert_eq!(placements, [AnchorPlacement::Line]);
    assert!(screen.contains("written earlier"), "{}", screen.text());
}

/// A review is updated when it changes (its comments, viewed files, title), not when it is
/// only looked at: opening and scrolling it keeps its home "Updated" time.
#[test]
fn looking_at_a_review_keeps_its_updated_time_and_commenting_moves_it() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let review = create(
        &backend,
        &fixture,
        "Old review",
        vec![ReviewSourceKind::LastCommit],
    );
    let updated = |backend: &TestBackend| {
        let response: ListReviewWorkspacesResponse =
            backend.call_now(ListReviewWorkspacesRequest {
                repo_path: fixture.root().display().to_string(),
                include_archived: true,
            });
        response.items[0].workspace.updated_at_ms.unwrap()
    };
    let created = updated(&backend);
    std::thread::sleep(Duration::from_millis(5));
    let (mut scenario, _) = open(&fixture, &backend, Entry::Home, 160, 40);
    scenario.key("enter");
    settled(&mut scenario);
    scenario.keys(&["j", "j", "j"]);
    settled(&mut scenario);
    scenario.key("q");
    settled(&mut scenario);
    assert_eq!(updated(&backend), created, "only looked at");
    // Presentation was still remembered.
    assert!(
        stored(&backend, &fixture, &review.id)
            .presentation
            .is_some()
    );

    std::thread::sleep(Duration::from_millis(5));
    scenario.key("enter");
    settled(&mut scenario);
    scenario.key("shift+c");
    scenario.paste("a comment");
    scenario.key("ctrl+s");
    settled(&mut scenario);
    scenario.key("q");
    settled(&mut scenario);
    assert!(updated(&backend) > created, "commented");
}

#[test]
fn a_dismissed_stack_warning_stays_dismissed_unless_configured_to_remind() {
    use bcode_code_review_models::{ReviewStackLimit, StackLimitReminder, StackOverLimit};
    let fixture = fixture();
    let backend = |remind| {
        Arc::new(
            TestBackend::default()
                .with_provider(FakeProvider::new(fixture.root()))
                .with_stack_limit(ReviewStackLimit {
                    max_layers: 2,
                    over_limit: StackOverLimit::Warn,
                    remind,
                }),
        )
    };
    let toast = "Stack of 4 layers";
    let shows = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .review()
            .expect("review")
            .toasts()
            .contains(&toast)
    };
    // An unsaved stack review: warned once, then closed with the toast's ×.
    let once = backend(StackLimitReminder::Once);
    let stack = || Entry::Stack { reference: None };
    let (mut scenario, screen) = open(&fixture, &once, stack(), 140, 40);
    assert!(shows(&scenario), "{}", screen.text());
    let close = screen.find("×").expect("toast close button");
    scenario.click(close.x, close.y);
    settled(&mut scenario);
    assert!(!shows(&scenario));
    // Opening it again does not warn again.
    let (scenario, _) = open(&fixture, &once, stack(), 140, 40);
    assert!(!shows(&scenario));

    // Configured to remind: every open warns, dismissed or not.
    let every = backend(StackLimitReminder::EveryOpen);
    let (mut scenario, screen) = open(&fixture, &every, stack(), 140, 40);
    assert!(shows(&scenario));
    let close = screen.find("×").expect("toast close button");
    scenario.click(close.x, close.y);
    settled(&mut scenario);
    let (scenario, _) = open(&fixture, &every, stack(), 140, 40);
    assert!(shows(&scenario));
}

#[test]
fn a_click_on_a_command_of_homes_palette_or_help_runs_it_as_enter_does() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    let command = "New review";
    let (mut scenario, _) = open(&fixture, &backend, Entry::Home, 140, 40);
    scenario.key(":");
    scenario.paste(command);
    scenario.key("enter");
    settled(&mut scenario);
    assert_eq!(scenario.surface().route_name(), RouteName::NewReview);

    // The help has no filter: its rows are as they were painted.
    for (overlay, query) in [(":", command), ("?", "")] {
        let (mut scenario, _) = open(&fixture, &backend, Entry::Home, 140, 40);
        scenario.key(overlay);
        scenario.paste(query);
        let screen = settled(&mut scenario);
        // The last one: the palette paints its query above its rows.
        let (x, y) = (0..screen.height())
            .rev()
            .filter(|y| screen.row_text(*y).contains('│'))
            .find_map(|y| Some((screen.column_of(y, command)?, y)))
            .unwrap_or_else(|| panic!("no row to click:\n{}", screen.text()));
        scenario.click(x, y);
        let after = settled(&mut scenario);
        assert_eq!(
            scenario.surface().route_name(),
            RouteName::NewReview,
            "{overlay}\n{}\n{}",
            screen.text(),
            after.text()
        );
    }
}

#[test]
fn a_click_on_the_highlighted_row_runs_it_too() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default());
    // The palette's one match, and the help's first row: `enter` would run them.
    for (overlay, query) in [(":", "Rename"), ("?", "")] {
        let (mut scenario, _) = open(&fixture, &backend, Entry::Home, 140, 40);
        let before = settled(&mut scenario).text();
        scenario.key(overlay);
        scenario.paste(query);
        let screen = settled(&mut scenario);
        let bar = "▌";
        let row = (0..screen.height())
            .find(|y| screen.row_text(*y).contains(&format!("│ {bar}")))
            .unwrap_or_else(|| panic!("no highlighted row:\n{}", screen.text()));
        let x = screen.column_of(row, bar).expect("bar") + 4;
        scenario.click(x, row);
        settled(&mut scenario);
        // It ran: the overlay is gone (another `enter` or click is not needed).
        let after = settled(&mut scenario);
        assert!(
            !after.contains("enter run"),
            "{overlay}\n{}\n{before}",
            after.text()
        );
    }
}

#[test]
fn a_pull_requests_address_opens_it_in_the_repository_it_names() {
    let fixture = fixture();
    let backend = Arc::new(TestBackend::default().with_provider(FakeProvider::new(fixture.root())));
    let other = format!("https://example.com/{FAKE_OTHER_REPOSITORY}/pull/101");
    let repositories = |scenario: &Scenario<ReviewApp>| -> Vec<String> {
        scenario
            .surface()
            .review()
            .expect("review")
            .workspace()
            .expect("workspace")
            .sources
            .iter()
            .map(|source| match &source.kind {
                ReviewSourceKind::PullRequest { repository, .. }
                | ReviewSourceKind::StackLayer { repository, .. }
                | ReviewSourceKind::Stack { repository, .. } => repository.clone(),
                kind => panic!("{kind:?}"),
            })
            .collect()
    };
    let entry = Entry::PullRequest {
        reference: other.clone(),
    };
    let (scenario, _) = open(&fixture, &backend, entry, 140, 40);
    assert_eq!(repositories(&scenario), [FAKE_OTHER_REPOSITORY]);
    // By the name the repository had before, it is the same pull request as by its number.
    let entry = Entry::PullRequest {
        reference: format!("https://example.com/{FAKE_OLD_REPOSITORY}/pull/101"),
    };
    let (scenario, _) = open(&fixture, &backend, entry, 140, 40);
    assert_eq!(repositories(&scenario), [FAKE_REPOSITORY]);

    let entry = Entry::Stack {
        reference: Some(other),
    };
    let (scenario, _) = open(&fixture, &backend, entry, 140, 40);
    let named = repositories(&scenario);
    assert_ne!(named, [""; 0]);
    assert!(
        named.iter().all(|name| name == FAKE_OTHER_REPOSITORY),
        "{named:?}"
    );
}

#[test]
fn an_address_the_provider_answers_for_another_repository_is_refused_naming_both() {
    let fixture = fixture();
    let provider = FakeProvider::new(fixture.root()).ignoring_addresses();
    let backend = Arc::new(TestBackend::default().with_provider(provider));
    let reference = format!("https://example.com/{FAKE_OTHER_REPOSITORY}/pull/101");
    for entry in [
        Entry::PullRequest {
            reference: reference.clone(),
        },
        Entry::Stack {
            reference: Some(reference),
        },
    ] {
        let (scenario, screen) = open(&fixture, &backend, entry, 140, 40);
        assert_eq!(scenario.surface().route_name(), RouteName::Opening);
        let error = scenario.surface().opening_error().unwrap_or_default();
        assert!(
            error.contains(FAKE_OTHER_REPOSITORY) && error.contains(FAKE_REPOSITORY),
            "{error}\n{}",
            screen.text()
        );
    }
}
