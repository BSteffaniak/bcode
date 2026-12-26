//! Behavioral coverage for the human and JSON output of `session search`.
use super::*;
use bcode_compressed_session_search_plugin::testing::{PARTS_PER_STEP, SearchIndex};
use bcode_plugin_sdk::ServiceCancellation;
use bcode_session_search::continuation::SearchRun;
use bcode_session_search::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

fn response() -> FederatedSessionSearchResponse {
    FederatedSessionSearchResponse {
        hits: Vec::new(),
        query_complete: true,
        coverage_complete: true,
        providers: vec![FederatedProviderReport {
            provider_id: "messages".into(),
            outcome: ProviderSearchOutcome::Complete,
            elapsed_ms: 7,
            query_complete: true,
            coverage_complete: true,
            next_cursor: None,
            searched_content: vec![SearchContentKind::UserMessage],
            excluded_content: Vec::new(),
            indexed_sessions: Some(2),
            progress: None,
            omissions: Vec::new(),
        }],
        failures: Vec::new(),
        excluded_content: Vec::new(),
    }
}

fn search(cursors: Vec<SearchCursor>, deep: bool) -> SearchRun {
    let scope = SessionSearchCliScope {
        deep,
        ..SessionSearchCliScope::default()
    };
    let policy = scope.policy(5_000);
    let request = session_search_request(
        "needle".to_owned(),
        TextMatchMode::Terms,
        BTreeSet::new(),
        scope.filters(Vec::new()),
        20,
        5_000,
    );
    SearchRun::resume(request, policy, cursors)
}

fn answered(response: FederatedSessionSearchResponse) -> SearchRun {
    let mut run = search(Vec::new(), false);
    run.record(response, Vec::new());
    run
}

fn render(run: &SearchRun, end: SessionSearchEnd) -> String {
    let mut output = Vec::new();
    write_session_search_summary(&mut output, run, end).unwrap();
    String::from_utf8(output).unwrap()
}

/// Search `index` as the command does. Returns the sequences of the hits as they were printed.
async fn run_steps(
    index: &Mutex<SearchIndex>,
    run: &mut SearchRun,
    all: bool,
    interrupt: impl std::future::Future<Output = std::io::Result<()>> + Send,
    after_step: impl Fn() + Send + Sync,
) -> (SessionSearchEnd, Vec<u64>) {
    let mut printed = Vec::new();
    let end = run_session_search(
        run,
        all,
        interrupt,
        |request| {
            let after_step = &after_step;
            async move {
                let answer = index
                    .lock()
                    .expect("index")
                    .step(&request, &ServiceCancellation::default())
                    .expect("step");
                after_step();
                Ok((answer, Vec::new()))
            }
        },
        |hits| {
            printed.extend(hits.iter().map(|hit| hit.locator.sequence));
            Ok(())
        },
    )
    .await
    .expect("search");
    (end, printed)
}

#[tokio::test]
async fn the_oldest_output_of_a_long_history_is_found_step_by_step_and_at_once() {
    let storage = tempfile::tempdir().unwrap();
    let mut index = SearchIndex::new(storage.path());
    index
        .append_long_history("needle", PARTS_PER_STEP * 2 + 1)
        .unwrap();
    let index = Mutex::new(index);

    let mut run = search(Vec::new(), true);
    let (_, printed) = run_steps(&index, &mut run, false, std::future::pending(), || {}).await;
    assert_eq!(printed, Vec::<u64>::new());
    let text = render(&run, SessionSearchEnd::Finished);
    assert!(
        text.contains("No match yet. 128 of 257 parts read."),
        "{text}"
    );
    assert!(text.contains("To go on, repeat the command with: --cursor"));
    assert_eq!(session_search_cli_outcome(&run), "incomplete_query");

    // Each command goes on with what the one before it printed.
    let mut invocations = 1;
    let mut found = Vec::new();
    while run.can_continue() {
        let cursors = session_search_json(&run)["next_cursors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cursor| parse_session_search_cursor(cursor.as_str().unwrap()).unwrap())
            .collect();
        run = search(cursors, true);
        found.extend(
            run_steps(&index, &mut run, false, std::future::pending(), || {})
                .await
                .1,
        );
        invocations += 1;
        assert!(invocations < 10, "the search does not come to its end");
    }
    assert_eq!((invocations, found), (3, vec![1]));

    let mut run = search(Vec::new(), true);
    let (end, printed) = run_steps(&index, &mut run, true, std::future::pending(), || {}).await;
    assert_eq!((end, printed), (SessionSearchEnd::Finished, vec![1]));
    assert_eq!(session_search_cli_outcome(&run), "complete");
}

#[tokio::test]
async fn an_interrupted_search_goes_on_and_finds_events_appended_meanwhile() {
    let storage = tempfile::tempdir().unwrap();
    let mut index = SearchIndex::new(storage.path());
    index
        .append_long_history("needle", PARTS_PER_STEP * 2 + 1)
        .unwrap();
    let index = Mutex::new(index);

    let stopped = AtomicBool::new(false);
    let interrupt = std::future::poll_fn(|_| {
        if stopped.load(Ordering::Relaxed) {
            std::task::Poll::Ready(Ok(()))
        } else {
            std::task::Poll::Pending
        }
    });
    let mut run = search(Vec::new(), true);
    let (end, printed) = run_steps(&index, &mut run, true, interrupt, || {
        stopped.store(true, Ordering::Relaxed);
    })
    .await;
    assert_eq!((end, printed), (SessionSearchEnd::Interrupted, Vec::new()));
    let text = render(&run, end);
    assert!(text.starts_with("The search was stopped.\nNo match yet."));
    assert!(text.contains("--cursor '"));

    index.lock().unwrap().append(&["another needle"]).unwrap();
    let mut rest = search(run.open_cursors().cloned().collect(), true);
    let (_, printed) = run_steps(&index, &mut rest, true, std::future::pending(), || {}).await;
    assert_eq!(BTreeSet::from_iter(printed), BTreeSet::from([1, 258]));
}

#[test]
fn a_missing_match_is_final_only_after_a_complete_search() {
    let complete = answered(response());
    assert_eq!(session_search_cli_outcome(&complete), "no_results");
    assert_eq!(
        render(&complete, SessionSearchEnd::Finished).lines().next(),
        Some("No match. All indexed content in scope was searched.")
    );

    let mut partial = response();
    partial.coverage_complete = false;
    partial.providers[0].coverage_complete = false;
    partial.providers[0].omissions = vec![SearchOmission {
        reason: SearchOmissionReason::NotIndexed,
        count: 3,
    }];
    partial.excluded_content = vec![SearchContentKind::ToolOutput];
    let partial = answered(partial);
    assert_eq!(session_search_cli_outcome(&partial), "incomplete_coverage");
    let text = render(&partial, SessionSearchEnd::Finished);
    for expected in [
        "No match in what was searched, but not everything was searched.",
        "Searched in 2 sessions: user messages.",
        "Not searched: tool output.",
        "Not in the search index yet: 3 sessions.",
        "add --deep",
        "bcode session search-backfill",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    let json = session_search_json(&partial);
    assert_eq!(json["coverage_complete"], false);
    assert_eq!(json["providers"][0]["omissions"][0]["count"], 3);
}

#[test]
fn an_index_that_only_a_rebuild_repairs_gets_that_advice() {
    let mut unfit = response();
    unfit.coverage_complete = false;
    unfit.providers[0].coverage_complete = false;
    unfit.providers[0].omissions = vec![SearchOmission {
        reason: SearchOmissionReason::RebuildRequired,
        count: 1,
    }];
    let text = render(&answered(unfit), SessionSearchEnd::Finished);
    assert!(text.contains("bcode session search-rebuild"), "{text}");
    assert!(!text.contains("To bring the search index up to date"));
}

#[test]
fn a_failure_without_provider_report_says_that_nothing_was_searched() {
    let mut response = response();
    response.providers.clear();
    response.query_complete = false;
    response.coverage_complete = false;
    assert_eq!(
        session_search_cli_outcome(&answered(response.clone())),
        "no_eligible_provider"
    );
    response.failures.push(SessionSearchProviderFailure {
        plugin_id: "unavailable".into(),
        error: SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: "offline".into(),
            retryable: true,
        },
        stage: SessionSearchProviderStage::Execution,
        elapsed_ms: 2,
        content: vec![SearchContentKind::ToolOutput],
    });
    let text = render(&answered(response), SessionSearchEnd::Finished);
    assert!(text.starts_with("Nothing was searched."));
    assert!(text.contains("unavailable did not answer fully: offline."));
}

#[test]
fn truncated_preview_is_labeled_and_json_keeps_the_existing_flag() {
    let mut response = response();
    response.hits.push(SessionSearchHit {
        locator: SessionSearchLocator {
            session_id: SessionId::new(),
            sequence: 42,
            record_id: None,
        },
        content_kind: SearchContentKind::UserMessage,
        matched_field: SearchField::Text,
        provider_id: "messages".into(),
        provider_rank: 1,
        provider_score: None,
        preview: Some("bounded preview".into()),
        preview_truncated: true,
    });
    let mut output = Vec::new();
    write_session_search_hit(&mut output, &response.hits[0]).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(text.contains("#42 UserMessage [messages rank 1]: bounded preview [truncated]"));
    let json = session_search_json(&answered(response));
    assert_eq!(json["hits"][0]["preview_truncated"], true);
    assert_eq!(json["hits"][0]["preview"], "bounded preview");
}

#[test]
fn cursor_arguments_are_read_back_and_quoted_for_the_shell() {
    let cursor = SearchCursor {
        provider_id: "messages".into(),
        query_fingerprint: "query".into(),
        value: "it's:next page".into(),
    };
    assert_eq!(
        parse_session_search_cursor(&session_search_cursor_argument(&cursor)),
        Ok(cursor.clone())
    );
    for argument in [
        "",
        "messages",
        "messages:query",
        "messages:query:",
        ":query:x",
    ] {
        assert!(parse_session_search_cursor(argument).is_err(), "{argument}");
    }
    let text = render(&search(vec![cursor], false), SessionSearchEnd::Interrupted);
    assert!(
        text.contains(r"--cursor 'messages:query:it'\''s:next page'"),
        "{text}"
    );
}

#[test]
fn summary_write_errors_propagate() {
    let error = write_session_search_summary(
        &mut std::io::Cursor::new(&mut [0_u8; 0][..]),
        &answered(response()),
        SessionSearchEnd::Finished,
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
}
