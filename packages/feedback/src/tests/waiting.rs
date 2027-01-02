//! Held and delayed work never keeps other work waiting, and failures keep their reason.

use bcode_feedback_models::{
    Actor, AdjudicateReportRequest, AdjudicationDecision, AdjudicationDelivery,
    AdjudicationDeliveryRequest, AdjudicationFailedRequest, AdjudicationStartedRequest,
    AdjudicationTurnEndedRequest, DetachOccurrenceRequest, IntakeTurnEnding,
    MAX_FAILED_TRIAGE_TURNS, MAX_TRIAGE_GENERATIONS, ReportId, ReportPolicy, ReportQuery,
    ReportState, TriageDispatchState,
};

use super::editing::{edit, triaged};
use super::reports::{POLICY, confusing, filed, lease, report, request};
use super::{dispatch, due, ended, failed, record, requested, started, store, submit};
use crate::FeedbackStore;
use crate::database::block_on;

/// A problem of its own, in `session`.
fn problem(session: &str, tool: &str) -> bcode_feedback_models::ReportFeedbackRequest {
    request(
        session,
        &format!("{tool} fails"),
        &format!("{tool} returned an error."),
        Some(&format!("tool_error:{tool}:internal")),
    )
}

fn save(store: &FeedbackStore, request: &bcode_feedback_models::ReportFeedbackRequest) -> ReportId {
    block_on(async {
        crate::reports::insert_report(&*store.database, request, None, "-|-", "test-hash", 2_000)
            .await
    })
    .unwrap()
}

fn stored(store: &FeedbackStore, id: ReportId) -> bcode_feedback_models::StoredReport {
    store.stored_report(id).unwrap()
}

#[test]
fn twenty_held_sessions_do_not_keep_a_free_one_waiting() {
    let (_dir, store) = store();
    let policy = ReportPolicy {
        max_new_per_session: 1,
        max_new_per_day: 1_000,
        ..POLICY
    };
    let mut held = Vec::new();
    for index in 0..20 {
        let session = format!("s-{index}");
        let first = store
            .report(
                &problem(&session, &format!("first.{index}")),
                &policy,
                1_000,
            )
            .unwrap();
        assert_eq!(first.state, ReportState::Filed);
        let second = store
            .report(
                &problem(&session, &format!("second.{index}")),
                &policy,
                1_000,
            )
            .unwrap();
        assert_eq!(second.state, ReportState::Held);
        held.push(second.report);
    }
    // Saved, but not settled, when the process stopped.
    let free = save(&store, &problem("s-free", "third.0"));
    store.settle_received(&policy, 3_000).unwrap();
    assert_eq!(
        stored(&store, free).state,
        ReportState::Filed,
        "the first pass settles the free session's report"
    );
    // The same once it is held behind them, and nothing holds it any longer.
    let late = store
        .report(
            &problem("s-late", "third.1"),
            &ReportPolicy {
                max_new_per_day: 1,
                ..policy
            },
            4_000,
        )
        .unwrap();
    assert_eq!(late.state, ReportState::Held);
    for _ in 0..2 {
        store.settle_received(&policy, 5_000).unwrap();
    }
    assert_eq!(stored(&store, late.report).state, ReportState::Filed);
    for id in held {
        assert_eq!(
            stored(&store, id).state,
            ReportState::Held,
            "the limit of its session still holds"
        );
    }
}

#[test]
fn delayed_triage_does_not_hide_later_items() {
    let (_dir, store) = store();
    for index in 0..120 {
        let id = submit(&store, &format!("problem {index}"), requested(), 1_000);
        assert_eq!(
            store.lease_due_triage(&due("a", false), 1_000).unwrap()[0]
                .item
                .id,
            id
        );
        store
            .triage_failed(&failed(id, "a", 1, true), 1_000)
            .unwrap();
    }
    let next = submit(&store, "a fresh problem", requested(), 1_000);
    let leased = store.lease_due_triage(&due("a", false), 1_000).unwrap();
    assert_eq!(leased.len(), 1);
    assert_eq!(leased[0].item.id, next);
}

/// A report waiting for the intake agent.
fn uncertain(store: &FeedbackStore) -> ReportId {
    filed(
        store,
        &confusing(
            "s-1",
            "The page_list output is ordered strangely and hard to read.",
        ),
    );
    let pending = report(
        store,
        &confusing(
            "s-2",
            "Results from page_list come back in a strange order.",
        ),
        2_000,
    );
    assert_eq!(pending.state, ReportState::Pending);
    pending.report
}

#[test]
fn the_reason_of_a_failed_delivery_is_kept_until_one_succeeds() {
    let (_dir, store) = store();
    let id = uncertain(&store);
    let batch = store
        .lease_adjudication(&lease("d"), 3_000)
        .unwrap()
        .unwrap();
    store
        .adjudication_failed(
            &AdjudicationFailedRequest {
                key: batch.key,
                holder: "d".into(),
                reason: "the intake session is unavailable".into(),
                retry: true,
            },
            &POLICY,
            3_000,
        )
        .unwrap();
    let listed = store
        .reports(&ReportQuery {
            id: Some(id),
            ..ReportQuery::default()
        })
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].last_error.as_deref(),
        Some("the intake session is unavailable")
    );
    let batch = store
        .lease_adjudication(&lease("d"), 3_000_000)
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
    assert_eq!(stored(&store, id).last_error, None, "it was delivered");
    store
        .adjudication_turn_ended(
            &AdjudicationTurnEndedRequest {
                key: batch.key,
                turn_id: "t-1".into(),
                ending: IntakeTurnEnding::Failed,
                tokens: None,
                detail: Some("the provider refused the request".into()),
                session_authority: None,
            },
            &POLICY,
            3_000_000,
        )
        .unwrap();
    assert!(
        stored(&store, id)
            .last_error
            .is_some_and(|reason| reason.contains("the provider refused the request"))
    );
    store
        .adjudicate(
            &AdjudicateReportRequest {
                report: id,
                decision: AdjudicationDecision::New,
                reasoning: "Another problem.".into(),
            },
            &POLICY,
            3_000_000,
        )
        .unwrap();
    assert_eq!(stored(&store, id).last_error, None, "it was decided");
}

#[test]
fn the_area_counts_when_duplicates_are_searched() {
    let (_dir, store) = store();
    let mut first = confusing(
        "s-1",
        "The page_list output is ordered strangely and hard to read.",
    );
    first.report.area = Some("Pages".into());
    filed(&store, &first);
    let mut second = confusing(
        "s-2",
        "Results from page_list come back in a strange order.",
    );
    second.report.area = Some("page".into());
    report(&store, &second, 2_000);
    let batch = store
        .lease_adjudication(&lease("d"), 3_000)
        .unwrap()
        .unwrap();
    let candidate = &batch.cases[0].candidates[0];
    assert!(
        candidate.signals.iter().any(|signal| signal == "area"),
        "{:?}",
        candidate.signals
    );
}

#[test]
fn text_that_starts_with_blank_lines_still_has_a_headline() {
    let (_dir, store) = store();
    let id = record(
        &store,
        "bmux",
        "\n  \n the sidebar flickers\nand more",
        Vec::new(),
    );
    assert_eq!(store.get(id).unwrap().headline(), "the sidebar flickers");
}

#[test]
fn asking_for_triage_again_works_without_changing_the_text() {
    let (_dir, store) = store();
    let id = triaged(&store, &[]);
    let same = store.get(id).unwrap().text;
    store.edit(&edit(id, &same, None), 3_000).unwrap();
    assert_eq!(
        store.lease_due_triage(&due("a", false), 3_000).unwrap(),
        Vec::new()
    );
    let item = store.edit(&edit(id, &same, Some(true)), 4_000).unwrap();
    assert_eq!(item.text, same);
    let leased = store.lease_due_triage(&due("a", false), 4_000).unwrap();
    assert_eq!(leased.len(), 1);
    assert_eq!(leased[0].item.id, id);
}

#[test]
fn a_detached_report_starts_without_an_old_reason() {
    let (_dir, store) = store();
    let id = uncertain(&store);
    let item = store
        .list(&bcode_feedback_models::FeedbackQuery::default())
        .unwrap()
        .items[0]
        .id;
    store
        .adjudicate(
            &AdjudicateReportRequest {
                report: id,
                decision: AdjudicationDecision::Attach { item },
                reasoning: "The same order problem.".into(),
            },
            &POLICY,
            3_000,
        )
        .unwrap();
    let occurrence = store
        .get(item)
        .unwrap()
        .occurrences
        .iter()
        .find(|occurrence| occurrence.report == Some(id))
        .unwrap()
        .id;
    store
        .detach_occurrence(
            &DetachOccurrenceRequest {
                item,
                occurrence,
                reason: None,
            },
            Actor::User,
            &POLICY,
            4_000,
        )
        .unwrap();
    let report = stored(&store, id);
    assert_eq!(
        (report.state, report.last_error),
        (ReportState::Pending, None)
    );
}

#[test]
fn stores_written_before_reasons_were_kept_gain_them_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::database_path(dir.path());
    let id = uncertain(&FeedbackStore::open_at(&path).unwrap());
    {
        let database = crate::database::open(&path, std::time::Duration::from_secs(1)).unwrap();
        block_on(async {
            for (table, column) in [
                (crate::reports::schema::REPORTS, "last_error"),
                (crate::reports::schema::MERGES, "added_link"),
                (crate::reports::schema::REPORTS, "uncounted"),
                (crate::dispatch::TABLE, "uncounted"),
            ] {
                switchy_database::schema::alter_table(table)
                    .drop_column(column.into())
                    .execute(&database)
                    .await
                    .unwrap();
            }
        });
    }
    let store = FeedbackStore::open_at(&path).unwrap();
    let report = stored(&store, id);
    assert_eq!(
        (report.state, report.last_error),
        (ReportState::Pending, None)
    );
}

/// Admit the next due batch at `now` as turn `t-{generation}` and end that turn; returns the
/// batch's key and generation.
fn turn_of_batch(store: &FeedbackStore, ending: IntakeTurnEnding, now: u64) -> (String, u32) {
    let batch = store
        .lease_adjudication(&lease("d"), now)
        .unwrap()
        .expect("a due batch");
    let turn_id = format!("t-{}", batch.generation);
    store
        .adjudication_started(&AdjudicationStartedRequest {
            key: batch.key.clone(),
            holder: "d".into(),
            session_id: "intake".into(),
            turn_id: turn_id.clone(),
            session_authority: None,
        })
        .unwrap();
    store
        .adjudication_turn_ended(
            &AdjudicationTurnEndedRequest {
                key: batch.key.clone(),
                turn_id,
                ending,
                tokens: None,
                detail: None,
                session_authority: None,
            },
            &POLICY,
            now,
        )
        .unwrap();
    (batch.key, batch.generation)
}

/// Longer than any retry delay.
const LATER: u64 = 3_600_000;

#[test]
fn turns_of_a_batch_that_never_started_do_not_count() {
    let (_dir, store) = store();
    let id = uncertain(&store);
    let mut now = LATER;
    let releases = MAX_TRIAGE_GENERATIONS * 2 + 1;
    for generation in 1..=releases {
        let (_, delivered) = turn_of_batch(&store, IntakeTurnEnding::NotStarted, now);
        assert_eq!(delivered, generation, "each delivery is a new turn");
        let report = stored(&store, id);
        assert_eq!(report.state, ReportState::Pending);
        assert_eq!(
            report.last_error.as_deref(),
            Some("the intake turn never started")
        );
        assert_eq!(
            store.lease_adjudication(&lease("d"), now).unwrap(),
            None,
            "it is delivered again after a delay"
        );
        now += LATER;
    }
    assert_eq!(store.stats().unwrap().llm_turns, 0);
    // The turns that do start still run out, also with another release between them.
    for turn in 1..=MAX_TRIAGE_GENERATIONS {
        assert_eq!(stored(&store, id).state, ReportState::Pending, "{turn}");
        if turn == 2 {
            turn_of_batch(&store, IntakeTurnEnding::NotStarted, now);
            now += LATER;
        }
        turn_of_batch(&store, IntakeTurnEnding::Untriaged, now);
        now += LATER;
    }
    assert_eq!(stored(&store, id).state, ReportState::Filed);
    assert_eq!(
        store.stats().unwrap().llm_turns,
        u64::from(MAX_TRIAGE_GENERATIONS)
    );
}

#[test]
fn turns_of_an_item_that_never_started_do_not_count() {
    let (_dir, store) = store();
    let id = submit(&store, "flicker", requested(), 1_000);
    let mut now = LATER;
    let mut generation = 0;
    let mut turn = |ending| {
        generation += 1;
        let leased = store.lease_due_triage(&due("a", false), now).unwrap();
        assert_eq!(leased[0].generation, generation);
        let name = format!("t{generation}");
        store
            .triage_started(&started(id, "a", generation, &name), now)
            .unwrap();
        store
            .triage_turn_ended(&ended(id, generation, &name, ending), now)
            .unwrap();
        now += LATER;
        dispatch(&store, id)
    };
    for _ in 0..=MAX_FAILED_TRIAGE_TURNS {
        let request = turn(IntakeTurnEnding::NotStarted);
        assert_eq!(request.state, TriageDispatchState::Queued);
        assert!(
            request
                .last_error
                .is_some_and(|reason| reason.contains("never started"))
        );
    }
    for _ in 1..MAX_TRIAGE_GENERATIONS {
        assert_eq!(
            turn(IntakeTurnEnding::Untriaged).state,
            TriageDispatchState::Queued
        );
    }
    let request = turn(IntakeTurnEnding::Untriaged);
    assert_eq!(request.state, TriageDispatchState::Blocked);
    assert!(
        request
            .blocked_reason
            .is_some_and(|reason| reason.starts_with("3 intake turns"))
    );
}

#[test]
fn a_batch_generation_is_awaited_until_its_turn_is_over() {
    let (_dir, store) = store();
    let id = uncertain(&store);
    let delivery = |key: &str, generation| {
        store
            .adjudication_delivery(&AdjudicationDeliveryRequest {
                key: key.into(),
                generation,
            })
            .unwrap()
    };
    let own = id.to_string();
    let queued = Some(AdjudicationDelivery { turn_id: None });
    assert_eq!(delivery(&own, 1), queued, "no batch has taken it yet");
    let batch = store
        .lease_adjudication(&lease("d"), LATER)
        .unwrap()
        .unwrap();
    assert_eq!(batch.key, own);
    assert_eq!(delivery(&own, 1), queued);
    assert_eq!(delivery(&own, 2), None);
    assert_eq!(delivery("r-99", 1), None, "no report refers to it");
    store
        .adjudication_started(&AdjudicationStartedRequest {
            key: batch.key,
            holder: "d".into(),
            session_id: "intake".into(),
            turn_id: "t-1".into(),
            session_authority: None,
        })
        .unwrap();
    let admitted = Some(AdjudicationDelivery {
        turn_id: Some("t-1".into()),
    });
    assert_eq!(delivery(&own, 1), admitted);
    store
        .adjudicate(
            &AdjudicateReportRequest {
                report: id,
                decision: AdjudicationDecision::New,
                reasoning: "Another problem.".into(),
            },
            &POLICY,
            LATER,
        )
        .unwrap();
    assert_eq!(delivery(&own, 1), admitted, "its turn still runs");
    store
        .adjudication_turn_ended(
            &AdjudicationTurnEndedRequest {
                key: own.clone(),
                turn_id: "t-1".into(),
                ending: IntakeTurnEnding::Untriaged,
                tokens: None,
                detail: None,
                session_authority: None,
            },
            &POLICY,
            LATER,
        )
        .unwrap();
    assert_eq!(delivery(&own, 1), None);
}

/// The key of an earlier turn may be cancelled, so a new review needs a new one, with all of
/// its turns, also for reports that share its batch.
#[test]
fn a_detached_report_is_reviewed_in_new_turns() {
    let (_dir, store) = store();
    let id = uncertain(&store);
    for _ in 0..2 {
        turn_of_batch(&store, IntakeTurnEnding::Untriaged, LATER);
    }
    // Waits for its first batch.
    let joined = report(
        &store,
        &confusing(
            "s-3",
            "Results from page_list come back in a strange order.",
        ),
        LATER,
    );
    assert_eq!(joined.state, ReportState::Pending);
    let item = store
        .list(&bcode_feedback_models::FeedbackQuery::default())
        .unwrap()
        .items[0]
        .id;
    store
        .adjudicate(
            &AdjudicateReportRequest {
                report: id,
                decision: AdjudicationDecision::Attach { item },
                reasoning: "The same order problem.".into(),
            },
            &POLICY,
            LATER,
        )
        .unwrap();
    let occurrence = store
        .get(item)
        .unwrap()
        .occurrences
        .iter()
        .find(|occurrence| occurrence.report == Some(id))
        .unwrap()
        .id;
    store
        .detach_occurrence(
            &DetachOccurrenceRequest {
                item,
                occurrence,
                reason: None,
            },
            Actor::User,
            &POLICY,
            LATER,
        )
        .unwrap();
    for turn in 1..=MAX_TRIAGE_GENERATIONS {
        for report in [id, joined.report] {
            assert_eq!(stored(&store, report).state, ReportState::Pending, "{turn}");
        }
        let (_, generation) = turn_of_batch(&store, IntakeTurnEnding::Untriaged, LATER);
        assert_eq!(generation, 3 + turn);
    }
    for report in [id, joined.report] {
        assert_eq!(stored(&store, report).state, ReportState::Filed);
    }
}
