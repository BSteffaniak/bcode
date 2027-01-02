use std::collections::BTreeSet;

use bcode_feedback_models::{
    Actor, AdjudicateReportRequest, AdjudicationDecision, AdjudicationStartedRequest,
    AdjudicationTurnEndedRequest, AgentReport, ClearRegressionRequest, DecidedBy,
    DetachOccurrenceRequest, FeedbackChange, FeedbackId, FeedbackQuery, FeedbackStatus,
    FeedbackValidationError, IntakeTurnEnding, LeaseAdjudicationRequest, ListOrder,
    MAX_DISPATCH_BATCH, MAX_TRIAGE_GENERATIONS, Matcher, MergeFeedbackRequest,
    RecordFeedbackRequest, ReportFeedbackRequest, ReportId, ReportPolicy, ReportQuery,
    ReportReceipt, ReportState, Reporter, ReporterKind, SetFeedbackStatusRequest,
    UnmergeFeedbackRequest,
};
use switchy_database::query::FilterableQuery as _;

use crate::database::block_on;
use crate::{FeedbackStore, FeedbackStoreError};

pub(super) const POLICY: ReportPolicy = ReportPolicy {
    max_new_per_session: 3,
    max_new_per_day: 20,
    attach_threshold: 850,
    review_threshold: 350,
    audit_sample: 0,
};

pub(super) fn store() -> (tempfile::TempDir, FeedbackStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = FeedbackStore::open_in_state_dir(dir.path()).expect("open store");
    (dir, store)
}

pub(super) fn request(
    session: &str,
    title: &str,
    what: &str,
    hint: Option<&str>,
) -> ReportFeedbackRequest {
    ReportFeedbackRequest {
        report: AgentReport {
            app: "bcode".into(),
            title: title.into(),
            what_happened: what.into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: hint.map(Into::into),
        },
        reporter: Reporter {
            kind: ReporterKind::Agent,
            session_id: Some(session.into()),
            model: Some("fake/fake-echo".into()),
            profile: Some("build".into()),
            app_version: Some("0.0.1".into()),
            machine: None,
            collected_by: None,
            repository: None,
        },
        delivery_id: None,
        transcript: None,
        reported_at_ms: None,
        imported: false,
        target_origin: None,
        destination_unknown: false,
        session_authority: None,
    }
}

pub(super) fn page_missing(session: &str) -> ReportFeedbackRequest {
    request(
        session,
        "page_create was not offered",
        "The instructions mention page_create, but the tool wasn't in the tool list I received.",
        Some("tool_unavailable:page_create"),
    )
}

pub(super) fn confusing(session: &str, what: &str) -> ReportFeedbackRequest {
    request(
        session,
        "page_list output is confusing",
        what,
        Some("confusing_output:page_list"),
    )
}

pub(super) fn report(
    store: &FeedbackStore,
    request: &ReportFeedbackRequest,
    now: u64,
) -> ReportReceipt {
    store.report(request, &POLICY, now).expect("report")
}

pub(super) fn filed(store: &FeedbackStore, request: &ReportFeedbackRequest) -> FeedbackId {
    let receipt = report(store, request, 1_000);
    assert_eq!(receipt.state, ReportState::Filed, "{receipt:?}");
    receipt.item.expect("item")
}

#[test]
fn reports_are_saved_before_they_are_settled() {
    let (_dir, store) = store();
    let request = page_missing("s-1");
    let id = block_on(async {
        crate::reports::insert_report(&*store.database, &request, None, "-|-", "test-hash", 5).await
    })
    .unwrap();
    let saved = store.stored_report(id).unwrap();
    assert_eq!(saved.state, ReportState::Received);
    assert_eq!(saved.report, request.report);
    // A later pass settles what an interruption left received.
    let receipts = store.settle_received(&POLICY, 10).unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].state, ReportState::Filed);
    assert_eq!(store.stored_report(id).unwrap().state, ReportState::Filed);
}

#[test]
fn novel_reports_file_pre_titled_items_labelled_with_their_reporter() {
    let (_dir, store) = store();
    let item = store.get(filed(&store, &page_missing("s-1"))).unwrap();
    assert_eq!(item.reporter_kind(), ReporterKind::Agent);
    assert_eq!(
        item.reporter.as_ref().unwrap().profile.as_deref(),
        Some("build")
    );
    assert_eq!(item.headline(), "page_create was not offered");
    assert_eq!(
        item.fingerprint
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("tool_unavailable:page_create")
    );
    let summary = item.occurrence_summary.unwrap();
    assert_eq!((summary.count, summary.sessions), (1, 1));
    assert_eq!(item.occurrences[0].matcher, Matcher::Origin);
    // Not queued for routine triage.
    assert!(item.triage_dispatch.is_none());
    assert!(item.history.iter().any(|event| matches!(
        event.change,
        FeedbackChange::Filed {
            reporter: ReporterKind::Agent,
            ..
        }
    )));
}

#[test]
fn exact_duplicates_attach_without_the_intake_agent() {
    let (_dir, store) = store();
    let item = filed(&store, &page_missing("s-1"));
    for session in 2..=6 {
        let receipt = report(&store, &page_missing(&format!("s-{session}")), 2_000);
        assert_eq!(receipt.state, ReportState::Attached);
        assert_eq!(receipt.item, Some(item));
        assert!(receipt.message.contains(&format!("+1 on {item}")));
    }
    let item = store.get(item).unwrap();
    let summary = item.occurrence_summary.unwrap();
    assert_eq!((summary.count, summary.sessions), (6, 6));
    assert!(
        item.occurrences
            .iter()
            .filter(|occurrence| occurrence.matcher != Matcher::Origin)
            .all(|occurrence| occurrence.matcher == Matcher::Fingerprint
                && occurrence.is_automatic())
    );
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.filter_filed, stats.filter_attached, stats.llm_decided),
        (1, 5, 0)
    );
    assert_eq!(stats.pending, 0);
    assert!(
        store
            .lease_adjudication(&lease("d"), 3_000)
            .unwrap()
            .is_none(),
        "nothing reached the intake agent"
    );
}

#[test]
fn uncertain_reports_wait_for_the_intake_agent_with_a_shortlist() {
    let (_dir, store) = store();
    let item = filed(
        &store,
        &confusing(
            "s-1",
            "The page_list output is ordered strangely and hard to read.",
        ),
    );
    let receipt = report(
        &store,
        &confusing(
            "s-2",
            "Results from page_list come back in a strange order.",
        ),
        2_000,
    );
    assert_eq!(receipt.state, ReportState::Pending, "{receipt:?}");
    assert!(receipt.message.contains("triage will"));
    let batch = store
        .lease_adjudication(&lease("d"), 3_000)
        .unwrap()
        .unwrap();
    assert_eq!(batch.cases.len(), 1);
    assert_eq!(batch.cases[0].report.id, receipt.report);
    assert_eq!(batch.cases[0].candidates[0].item.id, item);
    assert_eq!(batch.generation, 1);
}

#[test]
fn repeats_in_one_session_raise_the_occurrence_count_instead_of_filing() {
    let (_dir, store) = store();
    let item = filed(&store, &page_missing("s-1"));
    let again = report(&store, &page_missing("s-1"), 2_000);
    assert_eq!(again.state, ReportState::Attached);
    assert_eq!(again.item, Some(item));
    let item = store.get(item).unwrap();
    assert_eq!(item.occurrences.len(), 1);
    assert_eq!(item.occurrences[0].repeat_count, 2);
    let summary = item.occurrence_summary.unwrap();
    assert_eq!((summary.count, summary.sessions), (2, 1));
}

#[test]
fn caps_hold_new_items_without_losing_reports() {
    let (_dir, store) = store();
    let policy = ReportPolicy {
        max_new_per_session: 1,
        max_new_per_day: 2,
        ..POLICY
    };
    let first = store.report(&page_missing("s-1"), &policy, 1_000).unwrap();
    assert_eq!(first.state, ReportState::Filed);
    let other = request(
        "s-1",
        "shell.run hangs",
        "shell.run never returned.",
        Some("tool_error:shell.run:timeout"),
    );
    let held = store.report(&other, &policy, 1_000).unwrap();
    assert_eq!(held.state, ReportState::Held);
    assert!(held.message.contains("max_new_per_session"));
    // Over a cap, duplicates still attach.
    let duplicate = store.report(&page_missing("s-1"), &policy, 1_000).unwrap();
    assert_eq!(duplicate.state, ReportState::Attached);
    // The daily cap applies across sessions.
    let second = store
        .report(
            &request(
                "s-2",
                "web.fetch fails",
                "web.fetch errors.",
                Some("tool_error:web.fetch:internal"),
            ),
            &policy,
            1_000,
        )
        .unwrap();
    assert_eq!(second.state, ReportState::Filed);
    let third = store
        .report(
            &request(
                "s-3",
                "git.clone fails",
                "git.clone errors.",
                Some("tool_error:git.clone:internal"),
            ),
            &policy,
            1_000,
        )
        .unwrap();
    assert_eq!(third.state, ReportState::Held);
    assert!(third.message.contains("max_new_per_day"));
    // A day later the daily hold is filed; the session hold stays.
    let settled = store
        .settle_received(&policy, 1_000 + 25 * 60 * 60 * 1000)
        .unwrap();
    let states: BTreeSet<_> = settled
        .iter()
        .map(|receipt| (receipt.report, receipt.state))
        .collect();
    assert!(states.contains(&(third.report, ReportState::Filed)));
    assert!(states.contains(&(held.report, ReportState::Held)));
    assert_eq!(store.stats().unwrap().held, 1);
}

#[test]
fn intake_attach_learns_an_alias_so_the_next_identical_report_skips_it() {
    let (_dir, store) = store();
    let item = filed(
        &store,
        &confusing(
            "s-1",
            "The page_list output is ordered strangely and hard to read.",
        ),
    );
    let uncertain = confusing(
        "s-2",
        "Results from page_list come back in a strange order.",
    );
    let pending = report(&store, &uncertain, 2_000);
    assert_eq!(pending.state, ReportState::Pending);
    let settled = store
        .adjudicate(
            &AdjudicateReportRequest {
                report: pending.report,
                decision: AdjudicationDecision::Attach { item },
                reasoning: "Same listing order problem in page_list.".into(),
            },
            &POLICY,
            3_000,
        )
        .unwrap();
    assert_eq!(
        (settled.state, settled.item),
        (ReportState::Attached, Some(item))
    );
    let stored = store.stored_report(pending.report).unwrap();
    assert_eq!(stored.decided_by, Some(DecidedBy::Llm));
    let history = store.get(item).unwrap().history;
    assert!(history.iter().any(|event| matches!(
        &event.change,
        FeedbackChange::Decided { decision, reasoning, .. }
            if decision == "attach" && reasoning.contains("listing order")
    )));
    // The same report from another session is now settled by the filter.
    let next = report(
        &store,
        &confusing(
            "s-3",
            "Results from page_list come back in a strange order.",
        ),
        4_000,
    );
    assert_eq!((next.state, next.item), (ReportState::Attached, Some(item)));
    let next = store.stored_report(next.report).unwrap();
    assert_eq!(next.decided_by, Some(DecidedBy::Filter));
    let occurrence = store.get(item).unwrap().occurrences[0].clone();
    assert_eq!(occurrence.matcher, Matcher::Alias);
}

#[test]
fn intake_distinct_rulings_stop_the_same_pairing_being_asked_again() {
    let (_dir, store) = store();
    let item = filed(
        &store,
        &confusing(
            "s-1",
            "The page_list output is ordered strangely and hard to read.",
        ),
    );
    let pending = report(
        &store,
        &confusing(
            "s-2",
            "Results from page_list come back in a strange order.",
        ),
        2_000,
    );
    let settled = store
        .adjudicate(
            &AdjudicateReportRequest {
                report: pending.report,
                decision: AdjudicationDecision::Related { items: vec![item] },
                reasoning: "Different ordering bug in the same tool.".into(),
            },
            &POLICY,
            3_000,
        )
        .unwrap();
    assert_eq!(settled.state, ReportState::Filed);
    let new_item = store.get(settled.item.unwrap()).unwrap();
    assert!(new_item.links.iter().any(|link| link.target == item));
    // An identical report is no longer shortlisted against the item ruled distinct; it attaches
    // to the item the intake agent filed for it, by fingerprint.
    let again = report(
        &store,
        &confusing(
            "s-3",
            "Results from page_list come back in a strange order.",
        ),
        4_000,
    );
    assert_ne!(again.item, Some(item));
    assert_ne!(again.state, ReportState::Pending);
}

#[test]
fn reports_must_be_pending_to_be_adjudicated() {
    let (_dir, store) = store();
    let filed = report(&store, &page_missing("s-1"), 1_000);
    let error = store
        .adjudicate(
            &AdjudicateReportRequest {
                report: filed.report,
                decision: AdjudicationDecision::New,
                reasoning: "x".into(),
            },
            &POLICY,
            2_000,
        )
        .unwrap_err();
    assert!(matches!(error, FeedbackStoreError::Forbidden(_)));
}

/// Two page-tool items, the second with a note and a second occurrence, merged.
fn merged_page_tools(
    store: &FeedbackStore,
) -> (FeedbackId, FeedbackId, bcode_feedback_models::FeedbackItem) {
    let survivor = filed(store, &page_missing("s-1"));
    let loser = filed(
        store,
        &request(
            "s-2",
            "page tools missing",
            "page_update was absent.",
            Some("tool_unavailable:page_update"),
        ),
    );
    report(
        store,
        &request(
            "s-3",
            "page tools missing",
            "page_update was absent.",
            Some("tool_unavailable:page_update"),
        ),
        2_000,
    );
    store
        .note(
            &bcode_feedback_models::NoteFeedbackRequest {
                id: loser,
                actor: Actor::Agent,
                text: "Both come from the profile's build_tools.".into(),
                retriage: false,
            },
            2_500,
        )
        .unwrap();
    let merged = store
        .merge(
            &MergeFeedbackRequest {
                survivor,
                loser,
                reasoning: "Both are page tools missing from build_tools.".into(),
            },
            Actor::Agent,
            3_000,
        )
        .unwrap();
    (survivor, loser, merged)
}

#[test]
fn merges_move_occurrences_and_notes_to_the_survivor() {
    let (_dir, store) = store();
    let (survivor, loser, merged) = merged_page_tools(&store);
    assert_eq!(merged.occurrence_summary.unwrap().count, 3);
    assert!(
        merged
            .occurrences
            .iter()
            .any(|occurrence| occurrence.moved_from == Some(loser))
    );
    assert!(merged.history.iter().any(|event| matches!(&event.change, FeedbackChange::Note { text } if text.contains("build_tools"))));
    let gone = store.get(loser).unwrap();
    assert_eq!(
        (gone.status, gone.merged_into),
        (FeedbackStatus::Merged, Some(survivor))
    );
    let listed: Vec<_> = store
        .list(&FeedbackQuery::default())
        .unwrap()
        .items
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(listed, [survivor], "merged items are hidden by default");
    let with_merged = store
        .list(&FeedbackQuery {
            statuses: BTreeSet::from([FeedbackStatus::Merged]),
            ..FeedbackQuery::default()
        })
        .unwrap();
    assert_eq!(with_merged.items.len(), 1);
    // A later duplicate of the loser lands on the survivor.
    let later = report(
        &store,
        &request(
            "s-4",
            "page tools missing",
            "page_update was absent.",
            Some("tool_unavailable:page_update"),
        ),
        3_500,
    );
    assert_eq!(later.item, Some(survivor));
    // Status changes cannot touch a merged item.
    assert!(matches!(
        store.set_status(
            &SetFeedbackStatusRequest {
                id: loser,
                status: FeedbackStatus::Open,
                actor: Actor::User,
                note: None,
                session_id: None,
                commits: Vec::new()
            },
            3_600
        ),
        Err(FeedbackStoreError::Forbidden(_))
    ));
}

#[test]
fn undoing_a_merge_moves_exactly_what_it_moved_back() {
    let (_dir, store) = store();
    let (survivor, loser, _) = merged_page_tools(&store);
    let restored = store
        .unmerge(
            &UnmergeFeedbackRequest {
                item: loser,
                reason: None,
            },
            Actor::User,
            4_000,
        )
        .unwrap();
    assert_eq!(
        (restored.status, restored.merged_into),
        (FeedbackStatus::Open, None)
    );
    assert_eq!(restored.occurrence_summary.unwrap().count, 2);
    assert!(restored.history.iter().any(|event| matches!(&event.change, FeedbackChange::Note { text } if text.contains("build_tools"))));
    let survivor = store.get(survivor).unwrap();
    assert_eq!(survivor.occurrence_summary.unwrap().count, 1);
    assert!(!survivor.links.iter().any(|link| link.target == loser));
    let stats = store.stats().unwrap();
    assert_eq!((stats.merges, stats.merges_undone), (1, 1));
}

#[test]
fn detaching_requeues_the_report_and_unlearns_the_match() {
    let (_dir, store) = store();
    let item = filed(&store, &page_missing("s-1"));
    let attached = report(&store, &page_missing("s-2"), 2_000);
    let occurrence = store
        .get(item)
        .unwrap()
        .occurrences
        .into_iter()
        .find(|occurrence| occurrence.report == Some(attached.report))
        .unwrap();
    let item_after = store
        .detach_occurrence(
            &DetachOccurrenceRequest {
                item,
                occurrence: occurrence.id,
                reason: Some("different cause".into()),
            },
            Actor::User,
            &POLICY,
            3_000,
        )
        .unwrap();
    assert_eq!(item_after.occurrence_summary.unwrap().count, 1);
    assert_eq!(
        store.stored_report(attached.report).unwrap().state,
        ReportState::Pending
    );
    let batch = store
        .lease_adjudication(&lease("d"), 4_000)
        .unwrap()
        .unwrap();
    assert_eq!(batch.cases[0].report.id, attached.report);
    assert!(
        batch.cases[0]
            .candidates
            .iter()
            .all(|candidate| candidate.item.id != item)
    );
    // Reports of the same shape no longer match the item automatically.
    let again = report(&store, &page_missing("s-3"), 5_000);
    assert_ne!(again.item, Some(item));
    let stats = store.stats().unwrap();
    assert_eq!((stats.automatic_attaches, stats.automatic_detached), (1, 1));
    // The occurrence that created an item cannot be detached.
    let origin = item_after.occurrences[0].id;
    assert!(matches!(
        store.detach_occurrence(
            &DetachOccurrenceRequest {
                item,
                occurrence: origin,
                reason: None
            },
            Actor::User,
            &POLICY,
            6_000
        ),
        Err(FeedbackStoreError::Forbidden(_))
    ));
}

#[test]
fn recurrence_reopens_agent_resolutions_and_flags_verified_items() {
    let (_dir, store) = store();
    let resolved = filed(&store, &page_missing("s-1"));
    store
        .set_status(
            &status(resolved, FeedbackStatus::AgentResolved, Actor::Agent),
            1_500,
        )
        .unwrap();
    report(&store, &page_missing("s-2"), 2_000);
    let reopened = store.get(resolved).unwrap();
    assert_eq!(reopened.status, FeedbackStatus::Open);
    assert!(
        reopened
            .status_change
            .unwrap()
            .note
            .unwrap()
            .contains("recurred")
    );

    let verified = filed(
        &store,
        &request(
            "s-3",
            "shell.run hangs",
            "shell.run never returned.",
            Some("tool_error:shell.run:timeout"),
        ),
    );
    store
        .set_status(
            &status(verified, FeedbackStatus::Verified, Actor::User),
            2_500,
        )
        .unwrap();
    report(
        &store,
        &request(
            "s-4",
            "shell.run hangs",
            "shell.run never returned.",
            Some("tool_error:shell.run:timeout"),
        ),
        3_000,
    );
    let flagged = store.get(verified).unwrap();
    assert_eq!(
        flagged.status,
        FeedbackStatus::Verified,
        "verified items are not reopened"
    );
    assert!(flagged.suspected_regression);
    assert!(
        flagged
            .history
            .iter()
            .any(|event| matches!(event.change, FeedbackChange::RegressionSuspected { .. }))
    );
    let cleared = store
        .clear_regression(&ClearRegressionRequest { item: verified }, 4_000)
        .unwrap();
    assert!(!cleared.suspected_regression);
}

#[test]
fn lists_filter_by_reporter_and_sort_by_occurrences_or_last_seen() {
    let (_dir, store) = store();
    let person = store
        .record(
            &RecordFeedbackRequest {
                app: "bcode".into(),
                text: "colors are off".into(),
                facets: Vec::new(),
            },
            500,
        )
        .unwrap()
        .id;
    let busy = filed(&store, &page_missing("s-1"));
    let quiet = filed(
        &store,
        &request(
            "s-2",
            "shell.run hangs",
            "shell.run never returned.",
            Some("tool_error:shell.run:timeout"),
        ),
    );
    for session in 3..=5 {
        report(&store, &page_missing(&format!("s-{session}")), 2_000);
    }
    report(
        &store,
        &request(
            "s-9",
            "shell.run hangs",
            "shell.run never returned.",
            Some("tool_error:shell.run:timeout"),
        ),
        9_000,
    );
    let ids = |query: FeedbackQuery| -> Vec<FeedbackId> {
        store
            .list(&query)
            .unwrap()
            .items
            .into_iter()
            .map(|item| item.id)
            .collect()
    };
    assert_eq!(
        ids(FeedbackQuery {
            reporter: Some(ReporterKind::Person),
            ..FeedbackQuery::default()
        }),
        [person]
    );
    assert_eq!(
        ids(FeedbackQuery {
            reporter: Some(ReporterKind::Agent),
            ..FeedbackQuery::default()
        }),
        [quiet, busy]
    );
    assert_eq!(
        ids(FeedbackQuery {
            order: ListOrder::Occurrences,
            ..FeedbackQuery::default()
        })[..2],
        [busy, quiet]
    );
    assert_eq!(
        ids(FeedbackQuery {
            order: ListOrder::LastSeen,
            ..FeedbackQuery::default()
        })[..2],
        [quiet, busy]
    );
    let first = store
        .list(&FeedbackQuery {
            order: ListOrder::Occurrences,
            limit: 1,
            ..FeedbackQuery::default()
        })
        .unwrap();
    assert_eq!(first.next_offset, Some(1));
    let second = store
        .list(&FeedbackQuery {
            order: ListOrder::Occurrences,
            limit: 1,
            offset: first.next_offset,
            ..FeedbackQuery::default()
        })
        .unwrap();
    assert_eq!(second.items[0].id, quiet);
}

#[test]
fn undecided_batches_are_delivered_again_then_kept_separate() {
    let (_dir, store) = store();
    filed(
        &store,
        &confusing(
            "s-1",
            "The page_list output is ordered strangely and hard to read.",
        ),
    );
    let pending = report(
        &store,
        &confusing(
            "s-2",
            "Results from page_list come back in a strange order.",
        ),
        2_000,
    );
    for generation in 1..=MAX_TRIAGE_GENERATIONS {
        let batch = store
            .lease_adjudication(&lease("d"), 3_000)
            .unwrap()
            .unwrap();
        assert_eq!(batch.generation, generation);
        // Every attempt of a generation is the same turn.
        assert_eq!(
            batch.idempotency_key(),
            format!("feedback-reports:r-{}:{generation}", pending.report.0)
        );
        store
            .adjudication_started(&AdjudicationStartedRequest {
                key: batch.key.clone(),
                holder: "d".into(),
                session_id: "intake".into(),
                turn_id: format!("t-{generation}"),
                session_authority: None,
            })
            .unwrap();
        assert_eq!(
            store
                .started_adjudications(&bcode_feedback_models::StartedTriageQuery {
                    limit: 8,
                    session_authority: None,
                })
                .unwrap()
                .len(),
            1
        );
        let ended = AdjudicationTurnEndedRequest {
            key: batch.key,
            turn_id: format!("t-{generation}"),
            ending: IntakeTurnEnding::Untriaged,
            tokens: Some(100),
            detail: None,
            session_authority: None,
        };
        store
            .adjudication_turn_ended(&ended, &POLICY, 3_000)
            .unwrap();
        // Ending the same turn again changes nothing.
        store
            .adjudication_turn_ended(&ended, &POLICY, 3_000)
            .unwrap();
    }
    let settled = store.stored_report(pending.report).unwrap();
    assert_eq!(
        settled.state,
        ReportState::Filed,
        "unresolved reports are kept separate"
    );
    assert!(settled.signals.contains(&"review_unresolved".to_owned()));
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.llm_turns, stats.llm_tokens),
        (u64::from(MAX_TRIAGE_GENERATIONS), 300)
    );
}

#[test]
fn notices_tell_the_reporting_session_once() {
    let (_dir, store) = store();
    let item = filed(&store, &page_missing("s-1"));
    // A repeat in the same session is silent.
    report(&store, &page_missing("s-1"), 1_500);
    report(&store, &page_missing("s-2"), 2_000);
    let notices = store
        .pending_notices(&bcode_feedback_models::NoticeQuery {
            limit: 16,
            session_authority: None,
        })
        .unwrap();
    let texts: Vec<_> = notices
        .iter()
        .map(|notice| (notice.session_id.as_str(), notice.text.as_str()))
        .collect();
    assert_eq!(
        texts,
        [
            (
                "s-1",
                format!("Filed {item}: page_create was not offered").as_str()
            ),
            (
                "s-2",
                format!("+1 on {item}: page_create was not offered").as_str()
            ),
        ]
    );
    let reports: Vec<ReportId> = notices.iter().map(|notice| notice.report).collect();
    store
        .notices_shown(&bcode_feedback_models::NoticesShownRequest {
            reports,
            session_authority: None,
        })
        .unwrap();
    assert_eq!(
        store
            .pending_notices(&bcode_feedback_models::NoticeQuery {
                limit: 16,
                session_authority: None,
            })
            .unwrap(),
        Vec::new()
    );
}

#[test]
fn audits_record_the_intake_agents_verdict_without_changing_the_decision() {
    let (_dir, store) = store();
    let policy = ReportPolicy {
        audit_sample: 1000,
        ..POLICY
    };
    let item = store
        .report(&page_missing("s-1"), &policy, 1_000)
        .unwrap()
        .item
        .unwrap();
    let attached = store.report(&page_missing("s-2"), &policy, 2_000).unwrap();
    let batch = store
        .lease_adjudication(&lease("d"), 3_000)
        .unwrap()
        .unwrap();
    assert!(batch.cases[0].audit);
    store
        .adjudicate(
            &AdjudicateReportRequest {
                report: attached.report,
                decision: AdjudicationDecision::New,
                reasoning: "Looks different to me.".into(),
            },
            &policy,
            4_000,
        )
        .unwrap();
    let stored = store.stored_report(attached.report).unwrap();
    assert_eq!(
        (stored.state, stored.item),
        (ReportState::Attached, Some(item))
    );
    let stats = store.stats().unwrap();
    assert_eq!((stats.audits, stats.audit_disagreements), (1, 1));
}

#[test]
fn statuses_from_newer_builds_are_listed_and_never_changed() {
    let (_dir, store) = store();
    let id = store
        .record(
            &RecordFeedbackRequest {
                app: "bcode".into(),
                text: "x".into(),
                facets: Vec::new(),
            },
            1,
        )
        .unwrap()
        .id;
    block_on(async {
        store
            .database
            .update("feedback_items")
            .where_eq("id", 1)
            .value("status", "archived_by_a_newer_build")
            .execute(&*store.database)
            .await
    })
    .unwrap();
    let item = store.get(id).unwrap();
    assert_eq!(item.status, FeedbackStatus::Unrecognized);
    assert_eq!(
        store.list(&FeedbackQuery::default()).unwrap().items.len(),
        1
    );
    assert!(matches!(
        store.set_status(&status(id, FeedbackStatus::Open, Actor::User), 2),
        Err(FeedbackStoreError::Invalid(_))
    ));
}

#[test]
fn listing_reports_uses_the_report_limit() {
    let (_dir, store) = store();
    let report = |limit| ReportQuery {
        limit,
        ..ReportQuery::default()
    };
    assert_eq!(
        store.reports(&report(MAX_DISPATCH_BATCH)).unwrap(),
        Vec::new()
    );
    assert!(matches!(
        store.reports(&report(MAX_DISPATCH_BATCH + 1)),
        Err(FeedbackStoreError::Invalid(
            FeedbackValidationError::InvalidReportLimit
        ))
    ));
}

#[test]
fn detector_and_agent_reports_can_be_turned_away_but_people_cannot_be_impersonated() {
    let (_dir, store) = store();
    let mut impersonating = page_missing("s-1");
    impersonating.reporter.kind = ReporterKind::Person;
    assert!(matches!(
        store.report(&impersonating, &POLICY, 1),
        Err(FeedbackStoreError::Invalid(_))
    ));
}

/// Opens a copy of a real feedback database named by `BCODE_FEEDBACK_MIGRATION_DB`, upgrades it,
/// and checks every existing item still reads. Skipped when the variable is unset.
#[test]
fn upgrading_a_copy_of_an_existing_store_keeps_every_item() {
    let Ok(source) = std::env::var("BCODE_FEEDBACK_MIGRATION_DB") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("feedback.db");
    std::fs::copy(&source, &copy).unwrap();
    let store = FeedbackStore::open_at(&copy).unwrap();
    let mut before = None;
    let mut count = 0;
    loop {
        let page = store
            .list(&FeedbackQuery {
                before,
                limit: 100,
                statuses: [
                    FeedbackStatus::Open,
                    FeedbackStatus::AgentResolved,
                    FeedbackStatus::Verified,
                    FeedbackStatus::Dismissed,
                    FeedbackStatus::Merged,
                ]
                .into(),
                ..FeedbackQuery::default()
            })
            .unwrap();
        for item in &page.items {
            store.get(item.id).unwrap();
            count += 1;
        }
        match page.next_before {
            Some(next) => before = Some(next),
            None => break,
        }
    }
    // Opening again finds everything in place.
    drop(store);
    FeedbackStore::open_at(&copy).unwrap();
    println!("upgraded a copy of {source}: {count} items read back");
}

pub(super) fn lease(holder: &str) -> LeaseAdjudicationRequest {
    LeaseAdjudicationRequest {
        holder: holder.into(),
        lease_ms: 60_000,
        limit: 8,
        ignore_retry_delay: false,
    }
}

fn status(id: FeedbackId, status: FeedbackStatus, actor: Actor) -> SetFeedbackStatusRequest {
    SetFeedbackStatusRequest {
        id,
        status,
        actor,
        note: None,
        session_id: None,
        commits: Vec::new(),
    }
}

#[test]
fn a_batch_turn_that_decided_everything_is_still_reconciled_and_counted() {
    let (_dir, store) = store();
    let item = filed(
        &store,
        &confusing(
            "s-1",
            "The page_list output is ordered strangely and hard to read.",
        ),
    );
    let pending = report(
        &store,
        &confusing(
            "s-2",
            "Results from page_list come back in a strange order.",
        ),
        2_000,
    );
    let batch = store
        .lease_adjudication(&lease("d"), 3_000)
        .unwrap()
        .unwrap();
    store
        .adjudication_started(&AdjudicationStartedRequest {
            key: batch.key.clone(),
            holder: "d".into(),
            session_id: "intake".into(),
            turn_id: "t-1".into(),
            session_authority: None,
        })
        .unwrap();
    store
        .adjudicate(
            &AdjudicateReportRequest {
                report: pending.report,
                decision: AdjudicationDecision::Attach { item },
                reasoning: "same".into(),
            },
            &POLICY,
            3_500,
        )
        .unwrap();
    let started = store
        .started_adjudications(&bcode_feedback_models::StartedTriageQuery {
            limit: 8,
            session_authority: None,
        })
        .unwrap();
    assert_eq!(started.len(), 1, "the turn still needs reconciling");
    store
        .adjudication_turn_ended(
            &AdjudicationTurnEndedRequest {
                key: batch.key,
                turn_id: "t-1".into(),
                ending: IntakeTurnEnding::Untriaged,
                tokens: Some(42),
                detail: None,
                session_authority: None,
            },
            &POLICY,
            4_000,
        )
        .unwrap();
    assert_eq!(
        store
            .started_adjudications(&bcode_feedback_models::StartedTriageQuery {
                limit: 8,
                session_authority: None,
            })
            .unwrap(),
        Vec::new()
    );
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.llm_turns, stats.llm_tokens, stats.llm_attached),
        (1, 42, 1)
    );
    assert_eq!(
        store.stored_report(pending.report).unwrap().state,
        ReportState::Attached,
        "ending the turn does not refile decided reports"
    );
}

#[test]
fn two_machines_reporting_the_same_problem_give_one_item_with_two_occurrences() {
    use bcode_feedback_models::{GetTranscriptRequest, OccurrenceTranscript};

    let (_dir, store) = store();
    let mut from_a = page_missing("s-1");
    from_a.reporter.machine = Some("vm-a".into());
    from_a.reporter.repository = Some("BSteffaniak/bcode".into());
    from_a.reporter.app_version = Some("0.9.0".into());
    from_a.delivery_id = Some("vm-a:r-1".into());
    from_a.transcript = Some(OccurrenceTranscript::new(
        "user: create page\nassistant: tool missing".into(),
        false,
        Some(2),
    ));

    let mut from_b = page_missing("s-1");
    from_b.reporter.machine = Some("vm-b".into());
    from_b.reporter.repository = Some("BSteffaniak/bcode".into());
    from_b.reporter.app_version = Some("0.9.1".into());
    from_b.delivery_id = Some("vm-b:r-1".into());
    from_b.transcript = Some(OccurrenceTranscript::new(
        "user: open page\nassistant: page_create unavailable".into(),
        true,
        Some(3),
    ));

    let first = report(&store, &from_a, 1_000);
    assert_eq!(first.state, ReportState::Filed);
    let item_id = first.item.expect("filed item");

    let second = report(&store, &from_b, 2_000);
    assert_eq!(second.state, ReportState::Attached);
    assert_eq!(second.item, Some(item_id));

    let item = store.get(item_id).unwrap();
    let summary = item.occurrence_summary.unwrap();
    assert_eq!((summary.count, summary.sessions), (2, 2));
    assert_eq!(item.occurrences.len(), 2);

    // Newest first: vm-b then vm-a.
    let occ_b = &item.occurrences[0];
    let occ_a = &item.occurrences[1];
    assert_eq!(occ_b.reporter.machine.as_deref(), Some("vm-b"));
    assert_eq!(occ_b.reporter.session_id.as_deref(), Some("s-1"));
    assert_eq!(
        occ_b.reporter.repository.as_deref(),
        Some("BSteffaniak/bcode")
    );
    assert_eq!(occ_b.reporter.app_version.as_deref(), Some("0.9.1"));
    assert!(occ_b.has_transcript);
    assert!(occ_b.transcript_truncated);

    assert_eq!(occ_a.reporter.machine.as_deref(), Some("vm-a"));
    assert_eq!(occ_a.reporter.session_id.as_deref(), Some("s-1"));
    assert_eq!(occ_a.reporter.app_version.as_deref(), Some("0.9.0"));
    assert!(occ_a.has_transcript);
    assert!(!occ_a.transcript_truncated);

    let transcript_a = store
        .get_transcript(&GetTranscriptRequest {
            item: item_id,
            occurrence: occ_a.id,
        })
        .unwrap();
    assert!(transcript_a.text.contains("create page"));
    assert!(!transcript_a.truncated);
    assert_eq!(transcript_a.events, Some(2));

    let transcript_b = store
        .get_transcript(&GetTranscriptRequest {
            item: item_id,
            occurrence: occ_b.id,
        })
        .unwrap();
    assert!(transcript_b.text.contains("page_create unavailable"));
    assert!(transcript_b.truncated);
    assert_eq!(transcript_b.events, Some(3));
}

#[test]
fn duplicate_delivery_id_is_idempotent_without_bumping_repeat_count() {
    let (_dir, store) = store();
    let mut req = page_missing("s-1");
    req.reporter.machine = Some("vm-a".into());
    req.delivery_id = Some("delivery-42".into());

    let first = report(&store, &req, 1_000);
    let replay = report(&store, &req, 5_000);
    assert!(!first.replayed);
    assert!(replay.replayed);
    assert_eq!(replay.report, first.report);
    assert_eq!(replay.item, first.item);
    assert_eq!(replay.state, first.state);
    assert_eq!(replay.state, ReportState::Filed);

    let item = store.get(first.item.unwrap()).unwrap();
    assert_eq!(item.occurrences.len(), 1);
    assert_eq!(item.occurrences[0].repeat_count, 1);
    assert_eq!(item.occurrence_summary.unwrap().count, 1);
    assert_eq!(store.stats().unwrap().reports, 1);

    // Another machine using the same local delivery id is scoped separately.
    let mut other = page_missing("s-1");
    other.reporter.machine = Some("vm-b".into());
    other.delivery_id = Some("delivery-42".into());
    let second = report(&store, &other, 6_000);
    assert_ne!(second.report, first.report);
    assert_eq!(second.item, first.item);
    assert_eq!(store.get(first.item.unwrap()).unwrap().occurrences.len(), 2);
}

#[test]
fn caps_count_per_machine_session_and_across_all_machines_per_day() {
    let (_dir, store) = store();
    let policy = ReportPolicy {
        max_new_per_session: 1,
        max_new_per_day: 2,
        ..POLICY
    };
    let make = |machine: &str, session: &str, tool: &str| {
        let mut r = request(
            session,
            &format!("{tool} failed"),
            &format!("{tool} broke in session"),
            Some(&format!("tool_error:{tool}:internal")),
        );
        r.reporter.machine = Some(machine.into());
        r
    };
    assert_eq!(
        store
            .report(&make("vm-a", "s-1", "a.one"), &policy, 1_000)
            .unwrap()
            .state,
        ReportState::Filed
    );
    // Same machine + session hits max_new_per_session.
    assert_eq!(
        store
            .report(&make("vm-a", "s-1", "a.two"), &policy, 1_000)
            .unwrap()
            .state,
        ReportState::Held
    );
    // Different machine (even with same session id) gets its own session allowance,
    // and fills the shared max_new_per_day across all machines.
    assert_eq!(
        store
            .report(&make("vm-b", "s-1", "b.one"), &policy, 1_000)
            .unwrap()
            .state,
        ReportState::Filed
    );
    // Third machine hits the shared max_new_per_day cap across all machines together.
    let held = store
        .report(&make("vm-c", "s-9", "c.one"), &policy, 1_000)
        .unwrap();
    assert_eq!(held.state, ReportState::Held);
    assert!(held.message.contains("max_new_per_day"));
}

#[test]
fn outbox_and_export_preserve_reports_and_transcripts_idempotently() {
    use bcode_feedback_models::{ExportReportsRequest, OccurrenceTranscript};

    let (_dir, store) = store();
    let mut queued = page_missing("s-offline");
    queued.reporter.machine = Some("vm-offline".into());
    queued.delivery_id = Some("offline-1".into());
    queued.transcript = Some(OccurrenceTranscript::new(
        "offline transcript".into(),
        false,
        Some(1),
    ));

    let entry = store
        .enqueue_outbox_for_target(&queued, Some("https://a.example"), 1_000)
        .unwrap();
    // Re-enqueuing the same (target, machine, delivery_id) with identical content is idempotent.
    let same = store
        .enqueue_outbox_for_target(&queued, Some("https://a.example"), 2_000)
        .unwrap();
    assert_eq!(entry.id, same.id);
    assert_eq!(store.outbox_count().unwrap(), 1);

    // Conflicting content for the same (target, machine, delivery_id) returns DeliveryConflict.
    let mut conflicting = queued;
    conflicting.report.what_happened = "completely different problem".into();
    assert!(matches!(
        store.enqueue_outbox_for_target(&conflicting, Some("https://a.example"), 2_000),
        Err(FeedbackStoreError::DeliveryConflict(_))
    ));

    // Export includes outbox entries too.
    let exported = store
        .export_reports(&ExportReportsRequest {
            limit: 10,
            ..ExportReportsRequest::default()
        })
        .unwrap();
    assert_eq!(exported.reports.len(), 1);
    assert!(!exported.has_more);
    assert_eq!(
        exported.reports[0].delivery_id.as_deref(),
        Some("offline-1")
    );
    assert_eq!(
        exported.reports[0]
            .transcript
            .as_ref()
            .map(|t| t.text.as_str()),
        Some("offline transcript")
    );

    let next_at = store
        .mark_outbox_retry(entry.id, "connection refused", 10_000)
        .unwrap();
    assert!(next_at > 10_000);
    // Not due before backoff expires.
    assert_eq!(
        store
            .pending_outbox_for_target("https://a.example", Some("vm-offline"), next_at - 1, 10)
            .unwrap(),
        Vec::new()
    );
    // Due once backoff expires, and invisible to a different target origin.
    assert_eq!(
        store
            .pending_outbox_for_target("https://b.example", Some("vm-offline"), next_at, 10)
            .unwrap(),
        Vec::new()
    );
    let due = store
        .pending_outbox_for_target("https://a.example", Some("vm-offline"), next_at, 10)
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].attempts, 1);
    assert_eq!(due[0].last_error.as_deref(), Some("connection refused"));

    store.mark_outbox_sent(entry.id).unwrap();
    assert_eq!(store.outbox_count().unwrap(), 0);
}

#[test]
fn conflicting_duplicate_delivery_id_returns_conflict_in_store() {
    let (_dir, store) = store();
    let mut first = page_missing("s-1");
    first.reporter.machine = Some("vm-a".into());
    first.delivery_id = Some("dup-1".into());
    let receipt = store.report(&first, &POLICY, 1_000).unwrap();
    assert_eq!(receipt.state, ReportState::Filed);

    // Identical replay succeeds idempotently.
    let replay = store.report(&first, &POLICY, 2_000).unwrap();
    assert_eq!(replay.report, receipt.report);

    // Different content with the same (machine, delivery_id) fails with DeliveryConflict.
    let mut changed = first.clone();
    changed.report.title = "different title".into();
    assert!(matches!(
        store.report(&changed, &POLICY, 3_000),
        Err(FeedbackStoreError::DeliveryConflict(_))
    ));

    // Different transcript with the same (machine, delivery_id) also fails with DeliveryConflict.
    let mut changed_tx = first;
    changed_tx.transcript = Some(bcode_feedback_models::OccurrenceTranscript::new(
        "extra transcript".into(),
        false,
        Some(1),
    ));
    assert!(matches!(
        store.report(&changed_tx, &POLICY, 4_000),
        Err(FeedbackStoreError::DeliveryConflict(_))
    ));
}

#[test]
fn export_reports_pages_beyond_limit_and_includes_all_outbox_rows() {
    use bcode_feedback_models::{ExportReportsRequest, OccurrenceTranscript};

    let (_dir, store) = store();
    let policy = ReportPolicy {
        max_new_per_session: 50,
        max_new_per_day: 50,
        ..POLICY
    };
    // Insert 5 stored reports + 3 outbox rows (including one quarantined), and page with limit=2.
    for i in 1..=5u32 {
        let mut r = request(
            &format!("s-{i}"),
            &format!("stored issue {i}"),
            &format!("details {i}"),
            Some(&format!("tool_error:tool_{i}:internal")),
        );
        r.reporter.machine = Some("vm-page".into());
        r.delivery_id = Some(format!("stored-{i}"));
        store.report(&r, &policy, 1_000 + u64::from(i)).unwrap();
    }
    for i in 1..=3u32 {
        let mut r = request(
            &format!("o-{i}"),
            &format!("outbox issue {i}"),
            &format!("queued {i}"),
            Some(&format!("tool_error:outbox_{i}:internal")),
        );
        r.reporter.machine = Some("vm-page".into());
        r.delivery_id = Some(format!("outbox-{i}"));
        r.transcript = Some(OccurrenceTranscript::new(
            format!("transcript-{i}"),
            false,
            Some(1),
        ));
        let entry = store
            .enqueue_outbox_for_target(&r, Some("https://a.example"), 2_000 + u64::from(i))
            .unwrap();
        if i == 2 {
            store
                .mark_outbox_quarantined(entry.id, "invalid_request")
                .unwrap();
        }
    }

    let mut all = Vec::new();
    let mut req = ExportReportsRequest {
        limit: 2,
        after_report_id: None,
        after_outbox_id: None,
    };
    loop {
        let page = store.export_reports(&req).unwrap();
        all.extend(page.reports);
        if !page.has_more {
            break;
        }
        req.after_report_id = page.next_report_id;
        req.after_outbox_id = page.next_outbox_id;
    }

    assert_eq!(all.len(), 8);
    let ids: Vec<&str> = all
        .iter()
        .filter_map(|e| e.delivery_id.as_deref())
        .collect();
    assert_eq!(
        ids,
        vec![
            "stored-1", "stored-2", "stored-3", "stored-4", "stored-5", "outbox-1", "outbox-2",
            "outbox-3"
        ]
    );
    assert_eq!(
        all[7].transcript.as_ref().map(|t| t.text.as_str()),
        Some("transcript-3")
    );
    assert_eq!(all[7].target_origin.as_deref(), Some("https://a.example"));
}

#[test]
fn export_reports_preserves_conflicting_deliveries_on_one_page_and_across_pages() {
    use bcode_feedback_models::ExportReportsRequest;

    let (_dir, source) = store();
    let mut stored_req = request(
        "s-stored",
        "stored payload",
        "first distinct report",
        Some("tool_error:alpha:one"),
    );
    stored_req.reporter.machine = Some("vm-a".into());
    stored_req.delivery_id = Some("shared-id".into());
    source.report(&stored_req, &POLICY, 1_000).unwrap();

    let mut outbox_a = request(
        "s-a",
        "outbox payload A",
        "second distinct report for service A",
        Some("tool_error:beta:two"),
    );
    outbox_a.reporter.machine = Some("vm-a".into());
    outbox_a.delivery_id = Some("shared-id".into());
    source
        .enqueue_outbox_for_target(&outbox_a, Some("https://a.example"), 2_000)
        .unwrap();

    let mut outbox_b = request(
        "s-b",
        "outbox payload B",
        "third distinct report for service B",
        Some("tool_error:gamma:three"),
    );
    outbox_b.reporter.machine = Some("vm-a".into());
    outbox_b.delivery_id = Some("shared-id".into());
    source
        .enqueue_outbox_for_target(&outbox_b, Some("https://b.example"), 3_000)
        .unwrap();

    // One single mixed page must export every distinct row instead of dropping by key alone.
    let single_page = source
        .export_reports(&ExportReportsRequest {
            limit: 10,
            after_report_id: None,
            after_outbox_id: None,
        })
        .unwrap();
    assert!(!single_page.has_more);
    assert_eq!(single_page.reports.len(), 3);
    let titles: Vec<&str> = single_page
        .reports
        .iter()
        .map(|r| r.report.title.as_str())
        .collect();
    assert_eq!(
        titles,
        vec!["stored payload", "outbox payload A", "outbox payload B"]
    );
    let targets: Vec<Option<&str>> = single_page
        .reports
        .iter()
        .map(|r| r.target_origin.as_deref())
        .collect();
    assert_eq!(
        targets,
        vec![None, Some("https://a.example"), Some("https://b.example")]
    );

    // Paging across a 1-row page boundary must emit the exact same 3 distinct rows.
    let mut paged = Vec::new();
    let mut req = ExportReportsRequest {
        limit: 1,
        after_report_id: None,
        after_outbox_id: None,
    };
    loop {
        let page = source.export_reports(&req).unwrap();
        paged.extend(page.reports);
        if !page.has_more {
            break;
        }
        req.after_report_id = page.next_report_id;
        req.after_outbox_id = page.next_outbox_id;
    }
    assert_eq!(paged, single_page.reports);

    // Importing differing payloads with the same (machine, delivery_id) into a destination store
    // surfaces DeliveryConflict explicitly rather than discarding the second report.
    let (_dest_dir, dest) = store();
    dest.report(&stored_req, &POLICY, 4_000).unwrap();
    assert!(matches!(
        dest.report(&outbox_a, &POLICY, 5_000),
        Err(FeedbackStoreError::DeliveryConflict(_))
    ));
}
