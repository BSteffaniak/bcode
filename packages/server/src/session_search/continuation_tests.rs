//! Searches over real providers that need several steps, through the host.

// Every test needs its server and its storage directory until its end.
#![allow(clippy::significant_drop_tightening)]

use super::*;
use crate::tests::{
    load_test_plugins_with_config, shared_test_plugin, test_server_state_with_plugins,
    test_working_directory,
};
use bcode_session_models::{SessionId, ToolInvocationResultRecord};
use bcode_session_search::continuation::SearchRun;
use bcode_session_search::{
    SearchContentKind, SearchOmissionReason, SessionSearchExecutionClass, SessionSearchFilters,
    SessionSearchPlanPolicy, SessionSearchQuery, SessionSearchSort, TextMatchMode,
};

const SCAN: &str = "bcode.compressed-session-search";
const INDEX: &str = "bcode.tantivy-session-search";
/// The scan provider reads this many chunks in one step.
const CHUNKS_PER_STEP: u64 = 128;
/// More than one canonical page, which again takes more than one 4 MiB batch.
const LONG_OUTPUTS: usize = 200;

struct Fixture {
    state: ServerState,
    session: SessionId,
    storage: tempfile::TempDir,
    scan_config: serde_json::Value,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_scan_config(serde_json::json!({})).await
    }

    async fn with_scan_config(scan_config: serde_json::Value) -> Self {
        let storage = tempfile::tempdir().expect("storage");
        let state = Self::start(storage.path(), &scan_config);
        let session = state
            .sessions
            .create_session(Some("long history".to_owned()), test_working_directory())
            .await
            .expect("session")
            .id;
        Self {
            state,
            session,
            storage,
            scan_config,
        }
    }

    /// Start a daemon with both providers on `storage`.
    fn start(storage: &std::path::Path, scan_config: &serde_json::Value) -> ServerState {
        let config = |name: &str, mut value: serde_json::Value| {
            value["storage_root"] = serde_json::json!(storage.join(name));
            bcode_plugin::ResolvedPluginConfig::new(value.clone(), value)
        };
        let plugins = load_test_plugins_with_config(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from([SCAN.to_owned(), INDEX.to_owned()]),
                disabled: BTreeSet::new(),
            },
            &[
                shared_test_plugin(
                    include_str!(
                        "../../../../plugins/compressed-session-search-plugin/bcode-plugin.toml"
                    ),
                    bcode_compressed_session_search_plugin::plugin_definition,
                ),
                shared_test_plugin(
                    include_str!(
                        "../../../../plugins/tantivy-session-search-plugin/bcode-plugin.toml"
                    ),
                    bcode_tantivy_session_search_plugin::plugin_definition,
                ),
            ],
            BTreeMap::from([
                (SCAN.to_owned(), config("scan", scan_config.clone())),
                (INDEX.to_owned(), config("index", serde_json::json!({}))),
            ]),
        )
        .expect("load search providers");
        test_server_state_with_plugins(
            bcode_session::SessionManager::persistent_lazy(storage.join("sessions")),
            plugins,
        )
    }

    /// End the daemon without ingesting what is queued, and start another one.
    async fn restart(self) -> Self {
        let Self {
            state,
            session,
            storage,
            scan_config,
        } = self;
        state.sessions.flush_catalog_updates().await;
        state
            .plugins
            .deactivate_all()
            .await
            .expect("stop the providers");
        drop(state);
        let state = Self::start(storage.path(), &scan_config);
        Self {
            state,
            session,
            storage,
            scan_config,
        }
    }

    /// One whole deep search.
    async fn search(&self, text: &str) -> SearchRun {
        let mut run = deep_search(text);
        while run.can_continue() {
            self.step(&mut run).await;
        }
        run
    }

    /// Commit tool results as the daemon does, without waiting for their ingestion.
    async fn commit_outputs(&self, outputs: impl IntoIterator<Item = String>) {
        append_outputs(&self.state.sessions, self.session, outputs).await;
        self.state
            .session_search_dirty
            .mark_committed(self.session)
            .await;
    }

    async fn ingest(&self) {
        for _ in 0..64 {
            process_dirty_sessions(&self.state).await;
            if self
                .state
                .session_search_dirty
                .snapshot()
                .await
                .0
                .is_empty()
            {
                return;
            }
        }
        panic!("ingestion does not come to its end");
    }

    async fn step(&self, run: &mut SearchRun) {
        let request = run.next_request().expect("an open step");
        let response =
            search_federated_with_policy_and_routes(&self.state, &request, run.policy(), &[])
                .await
                .expect("search step");
        run.record(response, Vec::new());
    }
}

async fn append_outputs(
    sessions: &bcode_session::SessionManager,
    session: SessionId,
    outputs: impl IntoIterator<Item = String>,
) {
    for model_output in outputs {
        sessions
            .append_tool_invocation_result(
                session,
                ToolInvocationResultRecord {
                    invocation_id: format!("call-{}", SessionId::new()),
                    model_output,
                    is_error: false,
                    presentation: None,
                    result: None,
                    content: Vec::new(),
                },
            )
            .await
            .expect("append tool result");
    }
}

/// What each provider report left out.
fn omissions(run: &SearchRun) -> BTreeSet<(SearchOmissionReason, u64)> {
    run.providers()
        .flat_map(|report| report.omissions.iter())
        .map(|omission| (omission.reason, omission.count))
        .collect()
}

/// Outputs that take several batches and pages. `first` begins the oldest one.
fn long_outputs(first: &str) -> Vec<String> {
    let filler = "output line\n".to_owned() + &"x".repeat(60 * 1024);
    let mut outputs = vec![format!("{first} {filler}")];
    outputs.resize(LONG_OUTPUTS, filler);
    outputs
}

fn deep_search(text: &str) -> SearchRun {
    SearchRun::new(
        SessionSearchRequest {
            query: SessionSearchQuery::Text {
                text: text.to_owned(),
                mode: TextMatchMode::Terms,
                fields: BTreeSet::new(),
            },
            filters: SessionSearchFilters::default(),
            sort: SessionSearchSort::ProviderRelevance,
            limit: 20,
            cursor: None,
            deadline_ms: Some(20_000),
        },
        SessionSearchPlanPolicy {
            execution_class: SessionSearchExecutionClass::Deep,
            per_provider_deadline_ms: 20_000,
            ..SessionSearchPlanPolicy::default()
        },
    )
}

fn found(run: &SearchRun) -> Vec<u64> {
    run.hits().iter().map(|hit| hit.locator.sequence).collect()
}

#[tokio::test]
async fn a_long_history_is_searched_to_its_oldest_output_while_it_grows() {
    let fixture = Fixture::new().await;
    // Every ingestion begins a new chunk, so this history has more of them than one step reads.
    let chunks = CHUNKS_PER_STEP + 2;
    for index in 0..chunks {
        let output = if index == 0 { "needle" } else { "other output" };
        fixture.commit_outputs([output.to_owned()]).await;
        fixture.ingest().await;
    }
    let oldest = 1;

    let mut run = deep_search("needle");
    fixture.step(&mut run).await;
    assert_eq!(found(&run), Vec::<u64>::new());
    assert!(run.can_continue());
    let progress = run.progress().expect("progress");
    assert_eq!(progress.searched_parts, CHUNKS_PER_STEP);
    assert_eq!(progress.total_parts, chunks);
    assert!(run.summary().headline.starts_with("No match yet."));

    // The session goes on between two steps. The new event is indexed only after the next one.
    fixture.commit_outputs(["another needle".to_owned()]).await;
    fixture.step(&mut run).await;
    assert_eq!(found(&run), [oldest]);
    assert!(!run.is_complete(), "the newest event is not searched yet");

    fixture.ingest().await;
    let mut again = deep_search("needle");
    while again.can_continue() {
        fixture.step(&mut again).await;
    }
    let newest = found(&again)[0];
    assert!(newest > chunks);
    assert_eq!(found(&again), [newest, oldest]);
    assert!(again.is_complete(), "{:?}", again.summary());
}

#[tokio::test]
async fn an_ordinary_search_tells_that_it_did_not_read_tool_output() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["needle".to_owned()]).await;
    fixture.ingest().await;

    let mut run = deep_search("needle");
    fixture.step(&mut run).await;
    assert_eq!(found(&run), [1]);
    assert!(run.is_complete(), "{:?}", run.summary());

    let mut ordinary = SearchRun::new(
        run_request("needle", BTreeSet::new()),
        SessionSearchPlanPolicy::default(),
    );
    fixture.step(&mut ordinary).await;
    assert_eq!(found(&ordinary), Vec::<u64>::new());
    assert!(!ordinary.can_continue());
    assert!(!ordinary.is_complete());
    let summary = ordinary.summary();
    assert!(summary.deep_search_helps);
    assert!(summary.headline.contains("not everything was searched"));
    // Both providers took part, not only the first one.
    assert_eq!(ordinary.providers().count(), 2);

    let mut titles = SearchRun::new(
        run_request("needle", BTreeSet::from([SearchContentKind::SessionTitle])),
        SessionSearchPlanPolicy::default(),
    );
    fixture.step(&mut titles).await;
    assert!(titles.is_complete(), "{:?}", titles.summary());
}

#[tokio::test]
async fn a_provider_that_cannot_answer_the_filters_does_not_spoil_a_deep_search() {
    let fixture = Fixture::new().await;
    let metadata = serde_json::json!({
        "mode": "captured",
        "exit_code": 1,
        "timed_out": false,
        "cancelled": false,
        "duration_ms": 25,
        "stdout": "needle",
        "stderr": "",
        "stdout_truncated": false,
        "stderr_truncated": false,
        "stdout_bytes": 6,
        "stderr_bytes": 0
    });
    let artifact = bcode_session_models::ToolArtifact {
        artifact_id: "shell-result".to_owned(),
        producer_plugin_id: "bcode.shell".to_owned(),
        schema: "bcode.shell.run".to_owned(),
        schema_version: 1,
        tool_call_id: Some("call-shell".to_owned()),
        title: None,
        metadata,
        refs: Vec::new(),
    };
    fixture
        .state
        .sessions
        .append_tool_invocation_result(
            fixture.session,
            ToolInvocationResultRecord {
                invocation_id: "call-shell".to_owned(),
                model_output: "needle".to_owned(),
                is_error: true,
                presentation: None,
                result: Some(bcode_session_models::ToolInvocationResult::Artifact {
                    artifact: Box::new(artifact),
                }),
                content: Vec::new(),
            },
        )
        .await
        .expect("append shell result");
    // This output names no tool.
    fixture.commit_outputs(["needle".to_owned()]).await;
    fixture.ingest().await;

    let mut request = run_request("needle", BTreeSet::new());
    request.filters.tool_names = BTreeSet::from(["shell.run".to_owned()]);
    request.filters.tool_statuses = BTreeSet::from(["failed".to_owned()]);
    let mut deep = SearchRun::new(request.clone(), deep_search("needle").policy().clone());
    while deep.can_continue() {
        fixture.step(&mut deep).await;
    }
    assert_eq!(found(&deep), [1]);
    assert!(deep.is_complete(), "{:?}", deep.summary());
    assert_eq!(deep.providers().count(), 1);

    let mut ordinary = SearchRun::new(request, SessionSearchPlanPolicy::default());
    fixture.step(&mut ordinary).await;
    assert_eq!(
        ordinary.failures()[0].error.code,
        SearchErrorCode::UnsupportedQuery
    );
    assert!(
        ordinary.failures()[0].error.message.contains("deep search"),
        "{:?}",
        ordinary.failures()
    );
}

fn run_request(text: &str, content_kinds: BTreeSet<SearchContentKind>) -> SessionSearchRequest {
    let mut request = deep_search(text).next_request().expect("request");
    request.filters.content_kinds = content_kinds;
    request
}

#[tokio::test]
async fn sessions_that_no_index_holds_are_reported() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["text".to_owned()]).await;
    fixture.ingest().await;
    fixture
        .state
        .sessions
        .create_session(None, test_working_directory())
        .await
        .expect("session without index");
    let mut run = deep_search("needle");
    fixture.step(&mut run).await;
    assert_eq!(
        omissions(&run),
        BTreeSet::from([(SearchOmissionReason::NotIndexed, 1)])
    );
    assert!(run.summary().backfill_helps);

    let mut request = run_request("needle", BTreeSet::new());
    request.filters.session_ids = BTreeSet::from([fixture.session, SessionId::new()]);
    let mut selected = SearchRun::new(request, run.policy().clone());
    fixture.step(&mut selected).await;
    assert_eq!(
        omissions(&selected),
        BTreeSet::from([(SearchOmissionReason::NotIndexed, 1)]),
        "a session that does not exist was not searched"
    );
}

#[tokio::test]
async fn an_index_of_the_first_projection_is_replaced_in_bounded_slices() {
    // An earlier release recorded the canonical fingerprint.
    Box::pin(assert_earlier_index_is_replaced(str::to_owned)).await;
}

#[tokio::test]
async fn an_index_without_roles_and_tool_status_is_replaced_in_bounded_slices() {
    let revision_2 = |canonical: &str| revision_fingerprint(canonical, 2);
    Box::pin(assert_earlier_index_is_replaced(revision_2)).await;
}

async fn assert_earlier_index_is_replaced(earlier_fingerprint: impl Fn(&str) -> String) {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(long_outputs("needle")).await;
    let summary = fixture
        .state
        .sessions
        .session_summary(fixture.session)
        .await
        .expect("summary");
    let scan = || async {
        list_providers(&fixture.state)
            .await
            .providers
            .into_iter()
            .find(|provider| provider.plugin_id == SCAN)
            .expect("scan provider")
    };
    // It claims all events at once.
    let tail = canonical_session_tail(&fixture.state, fixture.session)
        .await
        .expect("tail");
    let earlier = ApplySearchRecordsRequest {
        provider_id: SCAN.to_owned(),
        batch_id: format!("{}:0:{}", fixture.session, tail.expect("events")),
        generation: SearchCanonicalGeneration {
            session_id: fixture.session,
            fingerprint: earlier_fingerprint(&canonical_generation_fingerprint(&summary)),
            last_sequence: tail,
        },
        expected_previous_sequence: None,
        expected_previous_session_text_bytes: 0,
        indexed_through_sequence: tail,
        records: Vec::new(),
    };
    for provider in list_providers(&fixture.state).await.providers {
        let earlier = ApplySearchRecordsRequest {
            provider_id: provider.plugin_id.clone(),
            ..earlier.clone()
        };
        invoke_apply_batch(&fixture.state, &provider, &earlier, None, None)
            .await
            .expect("earlier index");
    }
    // Reading the state and searching change nothing: the search says what can be missing.
    let mut run = deep_search("needle");
    fixture.step(&mut run).await;
    // It concerns every provider, whatever content it holds.
    for report in run.providers() {
        assert_eq!(
            report.omissions,
            [bcode_session_search::SearchOmission {
                reason: SearchOmissionReason::OutdatedIndex,
                count: 1,
            }],
            "{}",
            report.provider_id
        );
    }
    assert_eq!(run.providers().count(), 2);
    assert!(!run.is_complete());
    let untouched = scan().await.status;
    assert_eq!(untouched.coverage[0].generation, earlier.generation);

    // One slice reads a bounded part and leaves the rest to the next one.
    let provider = scan().await;
    let slice = ingest_provider_pages(
        &fixture.state,
        fixture.session,
        &summary,
        &provider,
        1,
        None,
        false,
        None,
    )
    .await
    .expect("first slice");
    assert_eq!(slice.batches_applied, 1);
    assert!(!slice.complete);
    let first_batch = scan().await.status;
    assert_ne!(
        first_batch.coverage[0].generation.fingerprint,
        earlier.generation.fingerprint
    );
    assert!(first_batch.document_count > 0);

    fixture
        .state
        .session_search_dirty
        .mark_committed(fixture.session)
        .await;
    fixture.ingest().await;
    let mut run = deep_search("needle");
    while run.can_continue() {
        fixture.step(&mut run).await;
    }
    assert_eq!(found(&run), [1]);
    assert!(run.is_complete(), "{:?}", run.summary());
    assert_eq!(
        scan().await.status.document_count,
        LONG_OUTPUTS as u64,
        "a page that does not fit one batch loses nothing"
    );
}

#[tokio::test]
async fn deleting_a_session_removes_every_generation_of_its_records() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["needle".to_owned()]).await;
    fixture.ingest().await;
    let summary = fixture
        .state
        .sessions
        .session_summary(fixture.session)
        .await
        .expect("summary");
    remove_session_from_providers(
        &fixture.state,
        fixture.session,
        Some(generation_fingerprint(&summary)),
    )
    .await;
    for provider in list_providers(&fixture.state).await.providers {
        assert_eq!(provider.status.coverage, [], "{}", provider.plugin_id);
        assert_eq!(provider.status.document_count, 0, "{}", provider.plugin_id);
    }
}

#[tokio::test]
async fn a_backfill_that_fails_midway_reports_the_batches_before_the_failure() {
    // The first batch of 4 MiB fits into the quota of the session, and the second one does not.
    let fixture =
        Fixture::with_scan_config(serde_json::json!({ "session_quota_bytes": 5 * 1024 * 1024 }))
            .await;
    fixture.commit_outputs(long_outputs("needle")).await;

    let response = backfill_provider(
        &fixture.state,
        BackfillSessionSearchRequest {
            provider_id: SCAN.to_owned(),
            session_ids: BTreeSet::from([fixture.session]),
            after_timestamp_ms: None,
            before_timestamp_ms: None,
            cursor: None,
            deadline_ms: 30_000,
        },
    )
    .await
    .expect("backfill");
    let result = &response.sessions[0];
    assert_eq!(result.outcome, SessionSearchBackfillOutcome::Failed);
    assert_eq!(result.batches_applied, 1);
    let indexed = result.indexed_through_sequence.expect("indexed events");
    assert!(indexed > 0 && indexed < LONG_OUTPUTS as u64);
}

async fn backfill_everything(state: &ServerState) {
    for provider_id in [SCAN, INDEX] {
        let response = backfill_provider(
            state,
            BackfillSessionSearchRequest {
                provider_id: provider_id.to_owned(),
                session_ids: BTreeSet::new(),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                cursor: None,
                deadline_ms: 30_000,
            },
        )
        .await
        .expect("backfill");
        assert!(
            response
                .sessions
                .iter()
                .all(|session| session.outcome == SessionSearchBackfillOutcome::Complete)
        );
    }
}

/// Wait until the files of the sessions are old enough to tell a further write from the last one.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(250)).await;
}

#[tokio::test]
async fn a_commit_that_a_stopped_daemon_did_not_ingest_is_reported_and_caught_up() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["text".to_owned()]).await;
    fixture.ingest().await;
    assert!(fixture.search("needle").await.is_complete());
    fixture.commit_outputs(["needle".to_owned()]).await;

    let fixture = Box::pin(fixture.restart()).await;
    let run = fixture.search("needle").await;
    assert_eq!(found(&run), Vec::<u64>::new());
    assert_eq!(
        omissions(&run),
        BTreeSet::from([(SearchOmissionReason::BehindHistory, 1)])
    );
    assert!(!run.is_complete());

    // The new daemon looks for such commits by itself.
    assert_eq!(ChangeCheck::default().advance(&fixture.state).await, None);
    fixture.ingest().await;
    let run = fixture.search("needle").await;
    assert_eq!(found(&run), [2]);
    assert!(run.is_complete(), "{:?}", run.summary());
}

#[tokio::test]
async fn an_event_that_another_daemon_appended_is_reported() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["text".to_owned()]).await;
    fixture.ingest().await;
    // This daemon knows the session from the catalog and does not own it.
    let fixture = Box::pin(fixture.restart()).await;
    settle().await;
    assert!(fixture.search("needle").await.is_complete());

    let other =
        bcode_session::SessionManager::persistent_lazy(fixture.storage.path().join("sessions"));
    append_outputs(&other, fixture.session, ["needle".to_owned()]).await;
    drop(other);

    let run = fixture.search("needle").await;
    assert_eq!(found(&run), Vec::<u64>::new());
    assert!(!run.is_complete(), "{:?}", run.summary());
    assert!(
        run.summary()
            .headline
            .contains("not everything was searched")
    );
}

const HELD_ROOT: &str = "BCODE_SEARCH_TEST_HELD_ROOT";
const HELD_SESSION: &str = "BCODE_SEARCH_TEST_HELD_SESSION";

/// Another daemon that has appended an event to a session and still has the session open.
struct OtherDaemon(std::process::Child);

impl OtherDaemon {
    fn append_and_hold(fixture: &Fixture) -> Self {
        let ready = fixture.storage.path().join("held");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "session_search::continuation_tests::other_daemon_helper",
                "--ignored",
            ])
            .env(HELD_ROOT, fixture.storage.path())
            .env(HELD_SESSION, fixture.session.to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("other daemon");
        while !ready.exists() {
            assert_eq!(child.try_wait().expect("other daemon"), None);
            std::thread::sleep(Duration::from_millis(10));
        }
        Self(child)
    }

    fn stop(mut self) {
        drop(self.0.stdin.take());
        assert!(self.0.wait().expect("other daemon").success());
    }
}

impl Drop for OtherDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "subprocess of the tests with another daemon"]
async fn other_daemon_helper() {
    let root = std::path::PathBuf::from(std::env::var_os(HELD_ROOT).expect("root"));
    let session = std::env::var(HELD_SESSION)
        .expect("session")
        .parse()
        .expect("session id");
    let sessions = bcode_session::SessionManager::persistent_lazy(root.join("sessions"));
    sessions
        .attach_session_recent(session, bcode_session_models::ClientId::new(), 1)
        .await
        .expect("attach");
    append_outputs(&sessions, session, ["needle".to_owned()]).await;
    std::fs::write(root.join("held"), b"").expect("ready");
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).expect("wait for the end");
}

#[tokio::test]
async fn a_session_that_another_daemon_has_open_does_not_keep_others_from_being_checked() {
    let fixture = Fixture::new().await;
    fixture
        .state
        .sessions
        .create_session(None, test_working_directory())
        .await
        .expect("another session");
    backfill_everything(&fixture.state).await;
    // The held session is the latest one, so a search looks it up first.
    fixture.commit_outputs(["text".to_owned()]).await;
    fixture.ingest().await;
    let fixture = Box::pin(fixture.restart()).await;
    fixture
        .state
        .sessions
        .wait_catalog_loaded()
        .await
        .expect("catalog");
    let other = OtherDaemon::append_and_hold(&fixture);
    settle().await;

    // Retries of the open would take longer than this.
    let read = tokio::time::timeout(
        Duration::from_secs(2),
        fixture
            .state
            .sessions
            .try_session_history_page(fixture.session, last_event_query()),
    )
    .await
    .expect("no wait for the other daemon");
    assert!(
        matches!(&read, Err(bcode_session::SessionError::Db(error)) if error.is_lock_error()),
        "{read:?}"
    );
    for _ in 0..2 {
        assert_eq!(
            omissions(&fixture.search("needle").await),
            BTreeSet::from([(SearchOmissionReason::NotVerified, 1)]),
            "only the session that is open elsewhere is not checked"
        );
    }

    // The check after a start comes back to the session.
    let mut check = ChangeCheck::default();
    let first = check.advance(&fixture.state).await.expect("retry");
    let second = check.advance(&fixture.state).await.expect("retry");
    assert!(second > first);
    other.stop();
    assert_eq!(check.advance(&fixture.state).await, None);
    fixture.ingest().await;
    let run = fixture.search("needle").await;
    assert_eq!(found(&run), [2]);
    assert!(run.is_complete(), "{:?}", run.summary());
}

#[tokio::test]
async fn the_check_after_a_start_waits_for_a_provider_that_does_not_answer() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["text".to_owned()]).await;
    fixture.ingest().await;
    fixture.commit_outputs(["needle".to_owned()]).await;
    let mut check = ChangeCheck::default();
    fixture
        .state
        .plugins
        .deactivate_all()
        .await
        .expect("stop the providers");
    let failures = list_providers(&fixture.state).await.failures;
    assert!(failures.iter().any(|failure| failure.error.retryable));
    assert!(check.advance(&fixture.state).await.is_some());

    let fixture = Box::pin(fixture.restart()).await;
    assert_eq!(check.advance(&fixture.state).await, None);
    fixture.ingest().await;
    assert_eq!(found(&fixture.search("needle").await), [2]);
}

#[tokio::test]
async fn the_check_after_a_start_waits_for_a_provider_that_accepts_no_writes() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["text".to_owned()]).await;
    fixture.ingest().await;
    fixture.commit_outputs(["needle".to_owned()]).await;
    let marker = fixture
        .storage
        .path()
        .join("index")
        .join("rebuild-in-progress");
    std::fs::write(&marker, b"").expect("rebuild marker");
    let mut check = ChangeCheck::default();
    assert!(check.advance(&fixture.state).await.is_some());

    std::fs::remove_file(&marker).expect("remove rebuild marker");
    let fixture = Box::pin(fixture.restart()).await;
    // The other provider is compared already. This one is compared only now.
    assert_eq!(check.advance(&fixture.state).await, None);
    assert_eq!(
        fixture.state.session_search_dirty.snapshot().await.0,
        [fixture.session]
    );
    fixture.ingest().await;
    let run = fixture.search("needle").await;
    assert_eq!(found(&run), [2]);
    assert!(run.is_complete(), "{:?}", run.summary());
}

#[tokio::test]
async fn a_session_that_a_stopped_daemon_ingested_in_part_is_continued() {
    let fixture = Fixture::new().await;
    let mut outputs = long_outputs("text");
    outputs.push("needle".to_owned());
    fixture.commit_outputs(outputs).await;
    let summary = fixture
        .state
        .sessions
        .session_summary(fixture.session)
        .await
        .expect("summary");
    for provider in list_providers(&fixture.state).await.providers {
        let slice = ingest_provider_pages(
            &fixture.state,
            fixture.session,
            &summary,
            &provider,
            1,
            None,
            false,
            None,
        )
        .await
        .expect("first slice");
        // The batches of the other provider are larger.
        assert!(provider.plugin_id != SCAN || !slice.complete);
    }

    let fixture = Box::pin(fixture.restart()).await;
    assert_eq!(ChangeCheck::default().advance(&fixture.state).await, None);
    fixture.ingest().await;
    let run = fixture.search("needle").await;
    assert_eq!(found(&run), [LONG_OUTPUTS as u64 + 1]);
    assert!(run.is_complete(), "{:?}", run.summary());
}

#[tokio::test]
async fn a_commit_reaches_the_ready_provider_and_waits_for_the_other_one() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["text".to_owned()]).await;
    fixture.ingest().await;

    // An interrupted rebuild keeps one provider from accepting records.
    let marker = fixture
        .storage
        .path()
        .join("index")
        .join("rebuild-in-progress");
    std::fs::write(&marker, b"").expect("rebuild marker");
    fixture.commit_outputs(["needle".to_owned()]).await;
    process_dirty_sessions(&fixture.state).await;
    let through = |providers: Vec<SessionSearchProviderInfo>, id: &str| {
        providers
            .into_iter()
            .find(|provider| provider.plugin_id == id)
            .and_then(|provider| provider.status.coverage.first()?.indexed_through_sequence)
    };
    assert_eq!(
        through(list_providers(&fixture.state).await.providers, SCAN),
        Some(2)
    );
    assert_eq!(
        fixture.state.session_search_dirty.snapshot().await.0,
        [fixture.session],
        "the session waits for the provider that was skipped"
    );

    std::fs::remove_file(&marker).expect("remove rebuild marker");
    let run = fixture.search("needle").await;
    assert_eq!(
        omissions(&run),
        BTreeSet::from([(SearchOmissionReason::BehindHistory, 1)])
    );
    fixture
        .state
        .session_search_dirty
        .mark_committed(fixture.session)
        .await;
    fixture.ingest().await;
    assert_eq!(
        through(list_providers(&fixture.state).await.providers, INDEX),
        Some(2)
    );
    assert!(fixture.search("needle").await.is_complete());
}

#[tokio::test]
async fn sessions_are_verified_in_bounded_slices_and_stay_verified() {
    let fixture = Fixture::new().await;
    let others = scope::MAX_TAIL_CHECKS + 3;
    for _ in 0..others {
        fixture
            .state
            .sessions
            .create_session(None, test_working_directory())
            .await
            .expect("session");
    }
    backfill_everything(&fixture.state).await;
    let fixture = Box::pin(fixture.restart()).await;
    settle().await;

    let first = fixture.search("needle").await;
    assert_eq!(
        omissions(&first),
        BTreeSet::from([(SearchOmissionReason::NotVerified, 4)])
    );
    assert!(!first.is_complete());
    assert!(!first.summary().backfill_helps);
    let second = fixture.search("needle").await;
    assert!(second.is_complete(), "{:?}", second.summary());
}

#[tokio::test]
async fn sessions_that_cannot_be_checked_in_time_are_not_taken_for_current() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["text".to_owned()]).await;
    fixture.ingest().await;
    let fixture = Box::pin(fixture.restart()).await;
    fixture
        .state
        .sessions
        .wait_catalog_loaded()
        .await
        .expect("catalog");
    let providers = list_providers(&fixture.state).await.providers;

    let scope = SearchScope::load(
        &fixture.state,
        &SessionSearchFilters::default(),
        Duration::ZERO,
    )
    .await;
    for provider in &providers {
        assert_eq!(
            scope.coverage(provider).omissions,
            [bcode_session_search::SearchOmission {
                reason: SearchOmissionReason::NotVerified,
                count: 1,
            }]
        );
    }
}

#[tokio::test]
async fn an_index_that_does_not_fit_the_session_needs_a_rebuild() {
    let fixture = Fixture::new().await;
    fixture.commit_outputs(["text".to_owned()]).await;
    let providers = list_providers(&fixture.state).await.providers;
    for provider in &providers {
        let foreign = ApplySearchRecordsRequest {
            provider_id: provider.plugin_id.clone(),
            batch_id: "foreign".to_owned(),
            generation: SearchCanonicalGeneration {
                session_id: fixture.session,
                fingerprint: "foreign".to_owned(),
                last_sequence: Some(1),
            },
            expected_previous_sequence: None,
            expected_previous_session_text_bytes: 0,
            indexed_through_sequence: Some(1),
            records: Vec::new(),
        };
        invoke_apply_batch(&fixture.state, provider, &foreign, None, None)
            .await
            .expect("foreign index");
    }

    let run = fixture.search("needle").await;
    assert_eq!(
        omissions(&run),
        BTreeSet::from([(SearchOmissionReason::RebuildRequired, 1)])
    );
    let summary = run.summary();
    assert!(summary.rebuild_helps);
    assert!(!summary.backfill_helps, "ingestion refuses such a session");
}
