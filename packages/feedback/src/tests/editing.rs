use std::collections::BTreeSet;

use bcode_feedback_models::{
    Actor, AnswerFeedbackRequest, DetachFeedbackRequest, EditFeedbackRequest, Facet,
    FeedbackChange, FeedbackId, FeedbackStatus, FeedbackValidationError, IntakeTurnEnding,
    LinkFeedbackRequest, LinkKind, MAX_EVENTS, NoteFeedbackRequest, REDACTED_VALUE, Severity,
    Triage, TriageDispatchState, TriageFeedbackRequest, TriageField, TriageIntent, TriageOverrides,
    TriageState, UpdateFeedbackRequest,
};

use super::{
    attach_request, dispatch, due, ended, record, requested, started, status, store, submit,
};
use crate::{FeedbackStore, FeedbackStoreError};

fn triage(store: &FeedbackStore, id: FeedbackId, title: &str, questions: &[&str], now: u64) {
    store
        .triage(
            &TriageFeedbackRequest {
                id,
                triage: Triage {
                    title: title.into(),
                    category: Some("bug".into()),
                    severity: Some(Severity::Low),
                    tags: BTreeSet::from(["sidebar".to_owned()]),
                    open_questions: questions.iter().map(|&question| question.into()).collect(),
                    ..Triage::default()
                },
            },
            now,
        )
        .unwrap();
}

/// An item that was submitted for triage and triaged.
pub(super) fn triaged(store: &FeedbackStore, questions: &[&str]) -> FeedbackId {
    let id = submit(store, "the sidebar flickers", requested(), 1_000);
    store.lease_due_triage(&due("a", false), 1_000).unwrap();
    store
        .triage_started(&started(id, "a", 1, "t1"), 1_000)
        .unwrap();
    triage(store, id, "Sidebar flickers", questions, 2_000);
    id
}

pub(super) fn edit(id: FeedbackId, text: &str, retriage: Option<bool>) -> EditFeedbackRequest {
    EditFeedbackRequest {
        id,
        text: text.into(),
        retriage,
    }
}

fn changes(store: &FeedbackStore, id: FeedbackId) -> Vec<FeedbackChange> {
    store
        .get(id)
        .unwrap()
        .history
        .into_iter()
        .map(|event| event.change)
        .collect()
}

#[test]
fn edits_keep_every_wording_and_show_the_latest() {
    let (_dir, store) = store();
    let id = record(&store, "bmux", "first wording", Vec::new());
    store
        .edit(&edit(id, "second wording", None), 2_000)
        .unwrap();
    let item = store.edit(&edit(id, "third wording", None), 3_000).unwrap();
    assert_eq!(item.text, "third wording");
    assert_eq!(item.updated_at_ms, 3_000);
    assert_eq!(
        changes(&store, id),
        vec![
            FeedbackChange::Edited {
                previous: "first wording".into(),
                text: "second wording".into(),
            },
            FeedbackChange::Edited {
                previous: "second wording".into(),
                text: "third wording".into(),
            },
        ]
    );
    assert_eq!(store.get(id).unwrap().history[0].by, Actor::User);
    // The same text again changes nothing.
    let unchanged = store.edit(&edit(id, "third wording", None), 4_000).unwrap();
    assert_eq!(unchanged.updated_at_ms, 3_000);
    assert_eq!(unchanged.history.len(), 2);
}

#[test]
fn editing_a_triaged_item_triages_it_again_in_a_new_round() {
    let (_dir, store) = store();
    let id = triaged(&store, &[]);
    let item = store
        .edit(&edit(id, "the sidebar flickers every second", None), 3_000)
        .unwrap();
    assert_eq!(item.triage_state, TriageState::Pending);
    // The earlier triage stays visible until the new one replaces it.
    assert_eq!(item.triage.as_ref().unwrap().title, "Sidebar flickers");
    let request = item.triage_dispatch.unwrap();
    assert_eq!(
        (request.state, request.generation, request.attempts),
        (TriageDispatchState::Queued, 2, 0)
    );
    assert!(
        changes(&store, id).contains(&FeedbackChange::RetriageRequested {
            reason: "the text was edited".into(),
        })
    );
    // The turn limit counts this round only: two turns may end untriaged before blocking.
    let mut now = 3_000;
    for (generation, turn) in [(2, "t2"), (3, "t3")] {
        store.lease_due_triage(&due("a", true), now).unwrap();
        store
            .triage_started(&started(id, "a", generation, turn), now)
            .unwrap();
        store
            .triage_turn_ended(
                &ended(id, generation, turn, IntakeTurnEnding::Untriaged),
                now,
            )
            .unwrap();
        assert_eq!(dispatch(&store, id).state, TriageDispatchState::Queued);
        now += 1;
    }
    store.lease_due_triage(&due("a", true), now).unwrap();
    store
        .triage_started(&started(id, "a", 4, "t4"), now)
        .unwrap();
    store
        .triage_turn_ended(&ended(id, 4, "t4", IntakeTurnEnding::Untriaged), now)
        .unwrap();
    assert_eq!(dispatch(&store, id).state, TriageDispatchState::Blocked);
}

#[test]
fn edits_triage_again_only_when_triage_was_wanted_or_asked_for() {
    let (_dir, store) = store();
    let skipped = submit(&store, "just noting", TriageIntent::Skipped, 1_000);
    let item = store
        .edit(&edit(skipped, "noting more", None), 2_000)
        .unwrap();
    assert_eq!(
        item.triage_dispatch.unwrap().state,
        TriageDispatchState::Skipped
    );

    let id = triaged(&store, &[]);
    let item = store
        .edit(&edit(id, "typo fixed", Some(false)), 3_000)
        .unwrap();
    assert_eq!(item.triage_state, TriageState::Triaged);
    assert_eq!(
        item.triage_dispatch.unwrap().state,
        TriageDispatchState::Completed
    );

    let asked = store
        .edit(&edit(skipped, "please look", Some(true)), 4_000)
        .unwrap();
    assert_eq!(
        asked.triage_dispatch.unwrap().state,
        TriageDispatchState::Queued
    );
}

#[test]
fn answers_close_questions_one_at_a_time_and_triage_again() {
    let (_dir, store) = store();
    let id = triaged(&store, &["Which tab?", "Since when?"]);
    let answer = |question: Option<u32>, text: &str| AnswerFeedbackRequest {
        id,
        question,
        answer: text.into(),
        retriage: None,
    };
    assert!(matches!(
        store.answer(&answer(None, "tab 2"), 3_000),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    assert!(matches!(
        store.answer(&answer(Some(3), "tab 2"), 3_000),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    let item = store
        .answer(&answer(Some(2), "since Monday"), 3_000)
        .unwrap();
    assert_eq!(item.unanswered_questions(), vec!["Which tab?"]);
    assert_eq!(item.answers.len(), 1);
    assert_eq!(item.answers[0].question, "Since when?");
    assert_eq!(item.triage_state, TriageState::Pending);
    // With one question left, it need not be chosen.
    let item = store.answer(&answer(None, "tab 2"), 4_000).unwrap();
    assert_eq!(item.unanswered_questions().len(), 0);
    assert!(matches!(
        store.answer(&answer(None, "more"), 5_000),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    // Answers are listed with items too, not only when one item is read.
    let listed = store
        .list(&bcode_feedback_models::FeedbackQuery::default())
        .unwrap();
    assert_eq!(listed.items[0].answers.len(), 2);
    assert_eq!(listed.items[0].history.len(), 0);
}

#[test]
fn fields_a_person_sets_win_over_later_triage_until_cleared() {
    let (_dir, store) = store();
    let id = triaged(&store, &[]);
    let mut update = UpdateFeedbackRequest::new(id);
    update.set = TriageOverrides {
        title: Some("Sidebar loses agent state".into()),
        severity: Some(Severity::High),
        ..TriageOverrides::default()
    };
    update.add_tags = BTreeSet::from(["agents".to_owned()]);
    let item = store.update(&update, 3_000).unwrap();
    let effective = item.triage.clone().unwrap();
    assert_eq!(effective.title, "Sidebar loses agent state");
    assert_eq!(effective.severity, Some(Severity::High));
    assert_eq!(effective.category.as_deref(), Some("bug"));
    assert_eq!(
        effective.tags,
        BTreeSet::from(["agents".to_owned(), "sidebar".to_owned()])
    );
    assert_eq!(
        item.overrides.fields(),
        BTreeSet::from([TriageField::Title, TriageField::Severity, TriageField::Tags])
    );
    // Setting fields does not triage again unless asked.
    assert_eq!(item.triage_state, TriageState::Triaged);

    triage(&store, id, "Agent triage title", &[], 4_000);
    let item = store.get(id).unwrap();
    assert_eq!(
        item.triage.as_ref().unwrap().title,
        "Sidebar loses agent state"
    );
    assert_eq!(item.triage.as_ref().unwrap().severity, Some(Severity::High));

    let mut clear = UpdateFeedbackRequest::new(id);
    clear.clear = BTreeSet::from([TriageField::Title]);
    let item = store.update(&clear, 5_000).unwrap();
    assert_eq!(item.triage.as_ref().unwrap().title, "Agent triage title");
    assert_eq!(item.triage.as_ref().unwrap().severity, Some(Severity::High));

    let mut remove = UpdateFeedbackRequest::new(id);
    remove.remove_tags = BTreeSet::from(["sidebar".to_owned()]);
    let item = store.update(&remove, 6_000).unwrap();
    assert_eq!(
        item.triage.unwrap().tags,
        BTreeSet::from(["agents".to_owned()])
    );
    assert!(matches!(
        store.update(&UpdateFeedbackRequest::new(id), 7_000),
        Err(FeedbackStoreError::Forbidden(_))
    ));
}

#[test]
fn a_title_set_before_triage_shows_without_triage() {
    let (_dir, store) = store();
    let id = record(&store, "bmux", "slow", Vec::new());
    let mut update = UpdateFeedbackRequest::new(id);
    update.set.title = Some("Startup is slow".into());
    let item = store.update(&update, 2_000).unwrap();
    assert_eq!(item.headline(), "Startup is slow");
    assert_eq!(item.triage_state, TriageState::Pending);
}

#[test]
fn facets_are_set_replaced_and_removed_and_sensitive_values_stay_out_of_model_history() {
    let (_dir, store) = store();
    let id = record(
        &store,
        "bmux",
        "slow",
        vec![
            Facet::new("bmux.tab", "tab-1"),
            Facet::new("bmux.pane", "1"),
        ],
    );
    let mut update = UpdateFeedbackRequest::new(id);
    update.set_facets = vec![
        Facet::new("bmux.tab", "tab-2"),
        Facet {
            key: "bmux.token".into(),
            value: "secret".into(),
            sensitive: true,
        },
    ];
    update.remove_facets = BTreeSet::from(["bmux.pane".to_owned(), "bmux.absent".to_owned()]);
    let item = store.update(&update, 2_000).unwrap();
    let facets: Vec<_> = item
        .facets
        .iter()
        .map(|facet| (facet.key.as_str(), facet.value.as_str()))
        .collect();
    assert_eq!(
        facets,
        vec![("bmux.tab", "tab-2"), ("bmux.token", "secret")]
    );
    // Only facets that existed are recorded as removed.
    let removed = item
        .history
        .iter()
        .filter(|event| matches!(event.change, FeedbackChange::FacetRemoved { .. }))
        .count();
    assert_eq!(removed, 1);
    let redacted = item.redacted();
    assert!(redacted.history.iter().any(|event| matches!(
        &event.change,
        FeedbackChange::FacetSet { facet } if facet.value == REDACTED_VALUE
    )));
}

#[test]
fn notes_record_their_author_and_triage_again_only_when_asked() {
    let (_dir, store) = store();
    let id = triaged(&store, &[]);
    let note = |actor, retriage| NoteFeedbackRequest {
        id,
        actor,
        text: "it happens after resume".into(),
        retriage,
    };
    let item = store.note(&note(Actor::User, false), 3_000).unwrap();
    assert_eq!(item.triage_state, TriageState::Triaged);
    let item = store.note(&note(Actor::Agent, true), 4_000).unwrap();
    assert_eq!(item.triage_state, TriageState::Pending);
    let authors: Vec<Actor> = item
        .history
        .iter()
        .filter(|event| matches!(event.change, FeedbackChange::Note { .. }))
        .map(|event| event.by)
        .collect();
    assert_eq!(authors, vec![Actor::User, Actor::Agent]);
}

#[test]
fn people_remove_attachments_and_their_stored_copies() {
    let (dir, store) = store();
    let id = record(&store, "bmux", "see the clip", Vec::new());
    let source = dir.path().join("clip.gif");
    std::fs::write(&source, b"GIF89a").unwrap();
    let item = store
        .attach_as(
            &attach_request(id, &source, "clip.gif"),
            Actor::Agent,
            2_000,
        )
        .unwrap();
    let stored = std::path::PathBuf::from(&item.attachments[0].path);
    assert!(stored.exists());
    let detach = |actor, ordinal| DetachFeedbackRequest { id, ordinal, actor };
    assert!(matches!(
        store.detach(&detach(Actor::Agent, 1), 3_000),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    assert!(matches!(
        store.detach(&detach(Actor::User, 9), 3_000),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    let item = store.detach(&detach(Actor::User, 1), 3_000).unwrap();
    assert_eq!(item.attachments.len(), 0);
    assert!(!stored.exists());
    let events: Vec<(Actor, FeedbackChange)> = item
        .history
        .into_iter()
        .map(|event| (event.by, event.change))
        .collect();
    assert_eq!(
        events,
        vec![
            (
                Actor::Agent,
                FeedbackChange::Attached {
                    ordinal: 1,
                    name: "clip.gif".into(),
                },
            ),
            (
                Actor::User,
                FeedbackChange::Detached {
                    ordinal: 1,
                    name: "clip.gif".into(),
                },
            ),
        ]
    );
}

#[test]
fn status_changes_links_and_triage_are_part_of_history() {
    let (_dir, store) = store();
    let id = triaged(&store, &[]);
    let other = record(&store, "bmux", "related", Vec::new());
    store
        .link_as(
            &LinkFeedbackRequest {
                from: id,
                to: other,
                kind: LinkKind::Related,
            },
            Actor::Agent,
            3_000,
        )
        .unwrap();
    let mut verify = status(id, FeedbackStatus::Verified, Actor::User);
    verify.note = Some("fixed".into());
    store.set_status(&verify, 4_000).unwrap();
    let events: Vec<(Actor, FeedbackChange)> = store
        .get(id)
        .unwrap()
        .history
        .into_iter()
        .map(|event| (event.by, event.change))
        .collect();
    assert_eq!(
        events,
        vec![
            (
                Actor::Agent,
                FeedbackChange::Triaged {
                    title: "Sidebar flickers".into(),
                },
            ),
            (
                Actor::Agent,
                FeedbackChange::Linked {
                    kind: LinkKind::Related,
                    target: other,
                },
            ),
            (
                Actor::User,
                FeedbackChange::StatusChanged {
                    from: FeedbackStatus::Open,
                    to: FeedbackStatus::Verified,
                    note: Some("fixed".into()),
                },
            ),
        ]
    );
}

#[test]
fn an_item_holds_a_bounded_history() {
    let (_dir, store) = store();
    let id = record(&store, "bmux", "busy item", Vec::new());
    let note = NoteFeedbackRequest {
        id,
        actor: Actor::User,
        text: "again".into(),
        retriage: false,
    };
    // Fill the history in one transaction; one note per change would make this test slow.
    crate::database::block_on(async {
        use switchy_database::TransactionMode;
        let tx = store
            .database
            .begin_transaction_with_mode(TransactionMode::Immediate)
            .await
            .unwrap();
        let change = FeedbackChange::Note {
            text: "again".into(),
        };
        for now in 0..MAX_EVENTS as u64 {
            crate::log(&*tx, id, Actor::User, &change, 2_000 + now)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    });
    assert!(matches!(
        store.note(&note, 9_000),
        Err(FeedbackStoreError::Invalid(
            FeedbackValidationError::HistoryFull
        ))
    ));
}

#[test]
fn stores_written_before_history_gain_it_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::database_path(dir.path());
    let id = {
        let store = FeedbackStore::open_at(&path).unwrap();
        submit(&store, "saved before history", requested(), 1_000)
    };
    {
        let database = crate::database::open(&path, std::time::Duration::from_secs(1)).unwrap();
        for table in [crate::EVENTS, crate::OVERRIDES, crate::dispatch::TABLE] {
            crate::database::block_on(
                switchy_database::schema::drop_table(table).execute(&database),
            )
            .unwrap();
        }
    }
    let store = FeedbackStore::open_at(&path).unwrap();
    let item = store.get(id).unwrap();
    assert_eq!(item.history.len(), 0);
    assert_eq!(
        item.overrides,
        bcode_feedback_models::TriageOverrides::default()
    );
    let item = store
        .edit(&edit(id, "edited after the upgrade", Some(true)), 2_000)
        .unwrap();
    assert_eq!(item.history.len(), 2);
    assert_eq!(
        item.triage_dispatch.map(|dispatch| dispatch.state),
        Some(TriageDispatchState::Queued)
    );
}
