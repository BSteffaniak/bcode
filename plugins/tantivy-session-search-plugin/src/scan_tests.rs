//! Compares every search option with a simple scan over a few hundred sessions.

use crate::tests::{config, index_records, record, request_with_mode, service_code};
use crate::*;
use bcode_session_models::{
    CURRENT_SESSION_EVENT_SCHEMA_VERSION, ClientId, SessionEvent, SessionEventKind,
    SessionInspectionCategory, SessionTraceEvent, SessionTracePayload, SessionTracePhase,
    ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage, ToolInvocationResultRecord,
    TurnAdmissionMetadata,
};
use bcode_session_search::projection::{EventProjection, SearchProjectionPolicy, project_event};
use bcode_session_search::{
    SearchMessageRole, SessionSearchFilters, SessionSearchQuery, SessionSearchRecord,
    SessionSearchSort,
};
use std::cmp::Reverse;
use std::sync::atomic::{AtomicUsize, Ordering};

const SESSIONS: u64 = 300;
/// Smaller than most results, so that a search takes several pages.
const PAGE: usize = 37;

struct Corpus {
    _root: tempfile::TempDir,
    config: ProviderConfig,
    provider: TantivySearch,
    records: Vec<SessionSearchRecord>,
}

/// Four events of a session: two messages, a tool that did not succeed, and a trace.
fn events(number: u64) -> [SessionEventKind; 4] {
    let word = ["lock", "locking", "unlock", "clock"][(number % 4) as usize];
    let text = |sequence| format!("Database {word} lock{number} w{sequence}");
    let is_even = number.is_multiple_of(2);
    [
        SessionEventKind::UserMessage {
            client_id: ClientId::new(),
            text: text(1),
            admission: TurnAdmissionMetadata::default(),
        },
        SessionEventKind::AssistantMessage { text: text(2) },
        if is_even {
            SessionEventKind::ToolInvocationResultRecorded {
                record: ToolInvocationResultRecord {
                    invocation_id: "call".to_owned(),
                    model_output: text(3),
                    is_error: true,
                    presentation: None,
                    result: None,
                    content: Vec::new(),
                },
            }
        } else {
            SessionEventKind::ToolInvocationLifecycle {
                event: ToolInvocationLifecycleEvent {
                    invocation_id: "call".to_owned(),
                    stage: ToolInvocationLifecycleStage::Cancelled,
                    sequence: 1,
                    message: Some(text(3)),
                    metadata: serde_json::Value::Null,
                },
            }
        },
        SessionEventKind::TraceEvent {
            trace: Box::new(SessionTraceEvent {
                timestamp_ms: 0,
                turn_id: None,
                phase: SessionTracePhase::ToolInvocationStarted,
                payload: if is_even {
                    SessionTracePayload::ModelRequestBuilt {
                        provider: format!("provider-{}", number % 4),
                        model: format!("model-{}", number % 4),
                        agent_id: format!("agent-{}", number % 4),
                        message_count: 1,
                        tool_count: 1,
                        system_prompt_chars: 1,
                        prompt_cache_mode: String::new(),
                        conversation_reuse_mode: String::new(),
                        uses_previous_provider_response: false,
                        metadata: BTreeMap::new(),
                        request: None,
                    }
                } else {
                    SessionTracePayload::ToolInvocationStarted {
                        tool_call_id: "call".to_owned(),
                        plugin_id: "plugin".to_owned(),
                        tool_name: format!("tool-{}", number % 4),
                        side_effect: String::new(),
                        requires_permission: false,
                        arguments: None,
                    }
                },
            }),
        },
    ]
}

/// Index the records of the events of each session, in an order that has nothing to do with their time.
fn corpus() -> Corpus {
    let root = tempfile::tempdir().expect("root");
    let mut config = config(root.path());
    config
        .sensitive_content
        .insert(SearchContentKind::TraceMetadata);
    let policy = SearchProjectionPolicy::for_content_kinds(&config.allowed_content());
    let mut records = Vec::new();
    for number in 0..SESSIONS {
        let session_id = SessionId::new();
        for (sequence, kind) in (1..).zip(events(number)) {
            let event = SessionEvent {
                schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence,
                // Many records share a time.
                timestamp_ms: (number * 7919) % 101,
                session_id,
                provenance: None,
                kind,
            };
            let EventProjection::Records(projected) =
                project_event(&event, &policy).expect("projection")
            else {
                panic!("event {sequence} has no records");
            };
            for mut record in projected {
                // The host knows these from the session.
                for (name, value) in [
                    ("working_directory", format!("/work/{}", number % 3)),
                    ("source", format!("source-{}", number % 5)),
                ] {
                    record.attributes.insert(name.to_owned(), value);
                }
                records.push(record);
            }
        }
    }
    let provider = TantivySearch::default();
    let engine = provider.ready_engine(&config).expect("engine");
    // Several commits make several segments.
    for part in records.chunks(records.len() / 4) {
        index_records(&engine, part);
    }
    assert!(engine.reader.searcher().segment_readers().len() > 1);
    Corpus {
        _root: root,
        config,
        provider,
        records,
    }
}

impl Corpus {
    fn search(&self, request: &SessionSearchRequest) -> author::Result<SessionSearchResponse> {
        self.provider
            .search(&self.config, request, &ServiceCancellation::default())
    }

    /// Follow the pages of a search to their end.
    fn all_hits(&self, mut request: SessionSearchRequest) -> Vec<SessionSearchHit> {
        request.limit = PAGE;
        let mut hits = Vec::new();
        loop {
            let page = self.search(&request).expect("page");
            assert_eq!(page.outcome, ProviderSearchOutcome::Complete);
            assert!(page.hits.len() == PAGE || page.next_cursor.is_none());
            hits.extend(page.hits);
            request.cursor = page.next_cursor;
            if request.cursor.is_none() {
                return hits;
            }
        }
    }

    /// Search with `request` and compare all pages with the records that `matches` selects.
    fn assert_finds(
        &self,
        name: &str,
        request: SessionSearchRequest,
        matches: impl Fn(&SessionSearchRecord) -> bool,
    ) {
        let hits = self.all_hits(request);
        let found = hits.iter().map(|hit| hit.locator.clone());
        let expected = self
            .records
            .iter()
            .filter(|record| matches(record))
            .map(|record| record.locator.clone())
            .collect::<BTreeSet<_>>();
        assert!(!expected.is_empty(), "{name} selects nothing");
        assert!(expected.len() < self.records.len(), "{name} selects all");
        assert_eq!(found.clone().count(), expected.len(), "{name}");
        assert_eq!(found.collect::<BTreeSet<_>>(), expected, "{name}");
    }
}

fn request(text: &str, mode: TextMatchMode) -> SessionSearchRequest {
    SessionSearchRequest {
        filters: SessionSearchFilters::default(),
        ..request_with_mode(text, mode)
    }
}

fn words(record: &SessionSearchRecord) -> Vec<String> {
    let text = record.text.as_deref().expect("text").to_lowercase();
    text.split_whitespace().map(str::to_owned).collect()
}

fn says_database(record: &SessionSearchRecord) -> bool {
    words(record)[0] == "database"
}

#[test]
fn every_match_mode_finds_what_a_scan_finds() {
    let corpus = corpus();
    corpus.assert_finds(
        "terms",
        request("clock lock7", TextMatchMode::Terms),
        |record| {
            words(record)
                .iter()
                .any(|word| word == "clock" || word == "lock7")
        },
    );
    corpus.assert_finds(
        "phrase",
        request("DATABASE lock", TextMatchMode::Phrase),
        |record| words(record)[..2] == ["database", "lock"],
    );
    corpus.assert_finds(
        "prefix",
        request("lock1", TextMatchMode::Prefix),
        |record| words(record).iter().any(|word| word.starts_with("lock1")),
    );
    // The last word stands for more words than Tantivy expands on its own.
    corpus.assert_finds(
        "prefix of several words",
        request("Locking lock", TextMatchMode::Prefix),
        |record| words(record)[1] == "locking",
    );
    corpus.assert_finds(
        "regex",
        request("lock[0-9]", TextMatchMode::Regex),
        |record| {
            words(record)
                .iter()
                .any(|word| word.len() == 5 && word.starts_with("lock"))
        },
    );
    corpus.assert_finds(
        "fuzzy",
        request("lokcing", TextMatchMode::Fuzzy),
        |record| words(record)[1] == "locking",
    );
    corpus.assert_finds(
        "not",
        SessionSearchRequest {
            query: SessionSearchQuery::Not {
                clause: Box::new(request("unlock", TextMatchMode::Terms).query),
            },
            ..request("unused", TextMatchMode::Terms)
        },
        |record| words(record)[1] != "unlock",
    );
}

#[test]
fn every_filter_finds_what_a_scan_finds() {
    fn has(record: &SessionSearchRecord, name: &str, value: &str) -> bool {
        record.attributes.get(name).is_some_and(|own| own == value)
    }

    let corpus = corpus();
    let search = |text, filters| SessionSearchRequest {
        filters,
        ..request(text, TextMatchMode::Terms)
    };
    let database = |filters| search("database", filters);
    let one = |value: &str| BTreeSet::from([value.to_owned()]);
    let sessions = BTreeSet::from([
        corpus.records[0].locator.session_id,
        corpus.records[600].locator.session_id,
    ]);
    corpus.assert_finds(
        "sessions",
        database(SessionSearchFilters {
            session_ids: sessions.clone(),
            ..Default::default()
        }),
        |record| sessions.contains(&record.locator.session_id) && says_database(record),
    );
    corpus.assert_finds(
        "working directory",
        database(SessionSearchFilters {
            working_directory: Some(PathBuf::from("/work/1")),
            ..Default::default()
        }),
        |record| has(record, "working_directory", "/work/1") && says_database(record),
    );
    corpus.assert_finds(
        "time",
        database(SessionSearchFilters {
            after_timestamp_ms: Some(20),
            before_timestamp_ms: Some(40),
            ..Default::default()
        }),
        |record| (20..=40).contains(&record.timestamp_ms) && says_database(record),
    );
    corpus.assert_finds(
        "content",
        database(SessionSearchFilters {
            content_kinds: BTreeSet::from([SearchContentKind::ToolError]),
            ..Default::default()
        }),
        |record| record.content_kind == SearchContentKind::ToolError,
    );
    corpus.assert_finds(
        "role",
        database(SessionSearchFilters {
            roles: BTreeSet::from([SearchMessageRole::Assistant]),
            ..Default::default()
        }),
        |record| record.content_kind == SearchContentKind::AssistantMessage,
    );
    corpus.assert_finds(
        "tool status",
        database(SessionSearchFilters {
            tool_statuses: one("failed"),
            ..Default::default()
        }),
        |record| has(record, "tool_status", "failed"),
    );
    corpus.assert_finds(
        "tool name",
        search(
            "invocation",
            SessionSearchFilters {
                tool_names: one("tool-1"),
                ..Default::default()
            },
        ),
        |record| has(record, "tool_name", "tool-1"),
    );
    corpus.assert_finds(
        "provider, model and agent",
        search(
            "request",
            SessionSearchFilters {
                providers: one("provider-2"),
                models: one("model-2"),
                agents: one("agent-2"),
                ..Default::default()
            },
        ),
        |record| has(record, "model", "model-2"),
    );
    corpus.assert_finds(
        "source",
        database(SessionSearchFilters {
            sources: one("source-3"),
            ..Default::default()
        }),
        |record| has(record, "source", "source-3") && says_database(record),
    );
}

#[test]
fn every_order_holds_over_the_whole_index() {
    let corpus = corpus();
    let sorted = |sort| {
        corpus.all_hits(SessionSearchRequest {
            sort,
            ..request("database", TextMatchMode::Terms)
        })
    };
    let locators = |hits: &[SessionSearchHit]| {
        hits.iter()
            .map(|hit| hit.locator.clone())
            .collect::<Vec<_>>()
    };
    let times = corpus
        .records
        .iter()
        .filter(|record| says_database(record))
        .map(|record| (record.locator.clone(), record.timestamp_ms))
        .collect::<BTreeMap<_, _>>();
    let mut expected = times.keys().cloned().collect::<Vec<_>>();
    assert_eq!(
        locators(&sorted(SessionSearchSort::SessionThenSequence)),
        expected
    );

    let keys = |hits: &[SessionSearchHit]| {
        assert_eq!(
            locators(hits).into_iter().collect::<BTreeSet<_>>().len(),
            times.len(),
            "each record is found once"
        );
        hits.iter()
            .map(|hit| (times[&hit.locator], hit.locator.sequence))
            .collect::<Vec<_>>()
    };
    expected.sort_by_key(|locator| (times[locator], locator.sequence));
    let mut expected = expected
        .iter()
        .map(|locator| (times[locator], locator.sequence))
        .collect::<Vec<_>>();
    assert_eq!(keys(&sorted(SessionSearchSort::OldestFirst)), expected);
    expected.sort_by_key(|key| Reverse(*key));
    assert_eq!(keys(&sorted(SessionSearchSort::NewestFirst)), expected);
    keys(&sorted(SessionSearchSort::ProviderRelevance));
}

#[test]
fn filters_on_facts_that_no_searched_record_carries_are_refused() {
    let root = tempfile::tempdir().expect("root");
    let config = config(root.path());
    let provider = TantivySearch::default();
    let refusal = |filters| {
        let request = SessionSearchRequest {
            filters,
            ..request("database", TextMatchMode::Terms)
        };
        let answer = provider.search(&config, &request, &ServiceCancellation::default());
        assert_eq!(service_code(&answer), Some("unsupported_query"));
        answer.expect_err("refused").to_string()
    };
    let one = |value: &str| BTreeSet::from([value.to_owned()]);
    assert!(
        refusal(SessionSearchFilters {
            inspection_categories: BTreeSet::from([SessionInspectionCategory::FailedToolCalls]),
            ..Default::default()
        })
        .contains("inspection categories")
    );
    assert!(
        refusal(SessionSearchFilters {
            roles: BTreeSet::from([SearchMessageRole::User, SearchMessageRole::Reasoning]),
            ..Default::default()
        })
        .contains("assistant reasoning")
    );
    assert!(
        refusal(SessionSearchFilters {
            models: one("model"),
            ..Default::default()
        })
        .contains("trace summaries")
    );
    assert!(
        refusal(SessionSearchFilters {
            tool_names: one("filesystem.read"),
            ..Default::default()
        })
        .contains("tool arguments")
    );
    assert!(
        refusal(SessionSearchFilters {
            tool_statuses: one("completed"),
            ..Default::default()
        })
        .contains("deep search")
    );
    assert!(
        refusal(SessionSearchFilters {
            content_kinds: BTreeSet::from([SearchContentKind::ShellCommand]),
            tool_statuses: one("failed"),
            ..Default::default()
        })
        .contains("tool errors")
    );
    // Shell commands name their tool and tool errors have a status, but only shell output has both.
    assert!(
        refusal(SessionSearchFilters {
            tool_names: one("shell.run"),
            tool_statuses: one("failed"),
            ..Default::default()
        })
        .contains("only shell output")
    );
    // Trace summaries name a tool or a model, but none names both.
    let mut traced = config;
    traced
        .sensitive_content
        .insert(SearchContentKind::TraceMetadata);
    let request = SessionSearchRequest {
        filters: SessionSearchFilters {
            tool_names: one("filesystem.read"),
            models: one("model"),
            ..Default::default()
        },
        ..request("database", TextMatchMode::Terms)
    };
    let answer = provider.search(&traced, &request, &ServiceCancellation::default());
    assert_eq!(service_code(&answer), Some("unsupported_query"));
}

#[test]
fn a_commit_hash_is_found() {
    let root = tempfile::tempdir().expect("root");
    let config = config(root.path());
    let provider = TantivySearch::default();
    let hash = "4f260eb22c0de5a1d8e3b9f7a6c5d4e3f2a1b0c9";
    let session_id = SessionId::new();
    index_records(
        &provider.ready_engine(&config).expect("engine"),
        &[
            record(session_id, 1, &format!("Revert {}", hash.to_uppercase())),
            record(session_id, 2, "Revert something else"),
        ],
    );
    for (text, mode) in [
        (hash.to_owned(), TextMatchMode::Terms),
        (format!("revert {hash}"), TextMatchMode::Phrase),
        (hash[..9].to_owned(), TextMatchMode::Prefix),
    ] {
        let answer = provider.search(
            &config,
            &request(&text, mode),
            &ServiceCancellation::default(),
        );
        let found = answer.expect("search").hits;
        assert_eq!(found.len(), 1, "{mode:?}");
        assert_eq!(found[0].locator.sequence, 1);
    }
}

#[test]
fn a_word_that_is_too_long_to_be_indexed_is_refused() {
    let corpus = corpus();
    let text = format!("clock {}", "a".repeat(UNINDEXED_WORD_BYTES));
    for mode in [
        TextMatchMode::Terms,
        TextMatchMode::Phrase,
        TextMatchMode::Prefix,
        TextMatchMode::Fuzzy,
    ] {
        let answer = corpus.search(&request(&text, mode));
        assert_eq!(service_code(&answer), Some("unsupported_query"), "{mode:?}");
    }
    let longest = "a".repeat(UNINDEXED_WORD_BYTES - 1);
    let answer = corpus.search(&request(&longest, TextMatchMode::Terms));
    assert_eq!(answer.expect("search").hits, []);
}

/// Search with time for `checks` looks at the clock, and count the looks.
fn search_for(
    corpus: &Corpus,
    request: &SessionSearchRequest,
    checks: usize,
) -> (SessionSearchResponse, usize) {
    let looks = Arc::new(AtomicUsize::new(0));
    let clock = Arc::clone(&looks);
    let time = SearchTime::until(
        move || clock.fetch_add(1, Ordering::Relaxed) >= checks,
        &ServiceCancellation::default(),
    );
    let answer = corpus
        .provider
        .search_within(&corpus.config, request, &time)
        .expect("bounded answer");
    (answer, looks.load(Ordering::Relaxed))
}

#[test]
fn a_search_that_runs_out_of_time_goes_on_from_there_without_a_gap() {
    let corpus = corpus();
    for (text, mode) in [
        ("clock", TextMatchMode::Terms),
        ("clock lock", TextMatchMode::Prefix),
    ] {
        let mut request = request(text, mode);
        request.limit = PAGE;
        let expected = corpus.all_hits(request.clone());
        let locators = |hits: &[SessionSearchHit]| {
            hits.iter()
                .map(|hit| hit.locator.clone())
                .collect::<Vec<_>>()
        };
        let (whole, needed) = search_for(&corpus, &request, usize::MAX);
        assert_eq!(whole.outcome, ProviderSearchOutcome::Complete);

        // The last looks at the clock come before each hit that is loaded.
        let partly_loaded = needed - PAGE / 2;
        for checks in (0..partly_loaded).step_by(97).chain([partly_loaded]) {
            let (late, _) = search_for(&corpus, &request, checks);
            assert_eq!(late.outcome, ProviderSearchOutcome::TimedOut);
            assert!(!late.query_complete);
            assert!(late.hits.len() < PAGE);
            assert_eq!(late.hits.is_empty(), checks != partly_loaded, "{checks}");
            let rest = corpus.all_hits(SessionSearchRequest {
                cursor: late.next_cursor,
                ..request.clone()
            });
            let mut all = locators(&late.hits);
            all.extend(locators(&rest));
            assert_eq!(all, locators(&expected), "{checks}");
        }
    }
}

#[test]
fn a_late_search_stops_within_an_index_segment() {
    let corpus = corpus();
    let engine = corpus
        .provider
        .ready_engine(&corpus.config)
        .expect("engine");
    let segments = engine.reader.searcher().segment_readers().len();
    // The first segment alone has more matches than this.
    let (late, looks) = search_for(&corpus, &request("database", TextMatchMode::Terms), 20);
    assert_eq!(late.outcome, ProviderSearchOutcome::TimedOut);
    assert!(looks <= 20 + segments + 2, "{looks}");
}

#[test]
fn a_deadline_and_a_cancellation_end_a_search() {
    let corpus = corpus();
    let mut request = request("clock", TextMatchMode::Terms);
    request.deadline_ms = Some(0);
    let late = corpus.search(&request).expect("bounded answer");
    assert_eq!(late.outcome, ProviderSearchOutcome::TimedOut);
    assert_eq!(late.hits, []);

    let cancellation = ServiceCancellation::default();
    cancellation.cancel();
    let answer = corpus
        .provider
        .search(&corpus.config, &request, &cancellation);
    assert_eq!(service_code(&answer), Some("cancelled"));
}

#[test]
fn unreadable_query_syntax_is_an_invalid_request() {
    let corpus = corpus();
    for (text, mode) in [
        ("unknown_field:text", TextMatchMode::Terms),
        ("lock(", TextMatchMode::Regex),
    ] {
        let answer = corpus.search(&request(text, mode));
        assert_eq!(service_code(&answer), Some("invalid_request"), "{text}");
    }
}
