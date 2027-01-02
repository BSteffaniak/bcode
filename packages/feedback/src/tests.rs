use std::collections::BTreeSet;

use bcode_feedback_models::{
    Actor, ClaimIntakeSessionRequest, Facet, FeedbackId, FeedbackQuery, FeedbackStatus,
    IntakeTurnEnding, LeaseDueTriageRequest, LeaseTriageRequest, LinkFeedbackRequest, LinkKind,
    ListOrder, MAX_FAILED_TRIAGE_TURNS, MAX_TRIAGE_GENERATIONS, RecordFeedbackRequest,
    RecordForTriageRequest, SetFeedbackStatusRequest, StartedTriageQuery, Triage, TriageDispatch,
    TriageDispatchState, TriageFailedRequest, TriageFeedbackRequest, TriageIntent,
    TriageStartedRequest, TriageState, TriageTurnEndedRequest,
};

use crate::dispatch::retry_delay_ms;
use crate::{FeedbackStore, FeedbackStoreError};

fn store() -> (tempfile::TempDir, FeedbackStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = FeedbackStore::open_in_state_dir(dir.path()).expect("open store");
    (dir, store)
}

fn record(store: &FeedbackStore, app: &str, text: &str, facets: Vec<Facet>) -> FeedbackId {
    store
        .record(
            &RecordFeedbackRequest {
                app: app.into(),
                text: text.into(),
                facets,
            },
            1_000,
        )
        .expect("record")
        .id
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
fn search_does_not_tell_whether_a_sensitive_value_matches() {
    let (_dir, store) = store();
    let facet = |value: &str, sensitive| Facet {
        key: "bdata.connection".into(),
        value: value.into(),
        sensitive,
    };
    let hidden = record(&store, "bdata", "slow", vec![facet("hidden", true)]);
    let shown = record(&store, "bdata", "slow", vec![facet("shown", false)]);
    let search = |value: &str| {
        store
            .list(&FeedbackQuery {
                facets: vec![("bdata.connection".into(), value.into())],
                ..FeedbackQuery::default()
            })
            .unwrap()
    };
    // A right guess and a wrong one answer the same.
    assert_eq!(search("hidden"), search("wrong"));
    assert_eq!(search("hidden").items.len(), 0);
    let found: Vec<_> = search("shown").items.iter().map(|item| item.id).collect();
    assert_eq!(found, [shown]);
    assert_ne!(hidden, shown);
}

#[test]
fn recorded_items_read_back_with_facets_and_survive_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let id = {
        let store = FeedbackStore::open_in_state_dir(dir.path()).unwrap();
        record(
            &store,
            "bdata",
            "copy failed with an error",
            vec![
                Facet::new("bdata.dialect", "postgres"),
                Facet {
                    key: "bdata.connection".into(),
                    value: "postgres://u:p@h".into(),
                    sensitive: true,
                },
            ],
        )
    };
    let store = FeedbackStore::open_in_state_dir(dir.path()).unwrap();
    let item = store.get(id).unwrap();
    assert_eq!(item.app, "bdata");
    assert_eq!(item.text, "copy failed with an error");
    assert_eq!(item.status, FeedbackStatus::Open);
    assert_eq!(item.triage_state, TriageState::Pending);
    assert_eq!(item.facets.len(), 2);
    assert!(
        item.facets
            .iter()
            .any(|facet| facet.key == "bdata.connection" && facet.sensitive)
    );
}

#[test]
fn ids_are_distinct_and_increasing() {
    let (_dir, store) = store();
    let first = record(&store, "bmux", "a", Vec::new());
    let second = record(&store, "bmux", "b", Vec::new());
    assert!(second > first);
    assert!(matches!(
        store.get(FeedbackId(999)),
        Err(FeedbackStoreError::NotFound(_))
    ));
}

#[test]
fn listing_filters_by_app_status_facet_tag_and_text_newest_first() {
    let (_dir, store) = store();
    let a = record(
        &store,
        "bdata",
        "Query editor loses cursor",
        vec![Facet::new("bdata.connection", "prod")],
    );
    let b = record(
        &store,
        "bdata",
        "Slow schema browser",
        vec![Facet::new("bdata.connection", "dev")],
    );
    let c = record(&store, "bmux", "Pane split flickers", Vec::new());
    store
        .triage(
            &TriageFeedbackRequest {
                id: b,
                triage: Triage {
                    title: "Schema browser is slow on large catalogs".into(),
                    category: Some("performance".into()),
                    tags: BTreeSet::from(["schema-browser".to_owned()]),
                    ..Triage::default()
                },
            },
            2_000,
        )
        .unwrap();

    let ids = |query: FeedbackQuery| -> Vec<FeedbackId> {
        store
            .list(&query)
            .unwrap()
            .items
            .into_iter()
            .map(|item| item.id)
            .collect()
    };
    assert_eq!(ids(FeedbackQuery::default()), vec![c, b, a]);
    assert_eq!(
        ids(FeedbackQuery {
            app: Some("bdata".into()),
            ..FeedbackQuery::default()
        }),
        vec![b, a]
    );
    assert_eq!(
        ids(FeedbackQuery {
            facets: vec![("bdata.connection".into(), "prod".into())],
            ..FeedbackQuery::default()
        }),
        vec![a]
    );
    assert_eq!(
        ids(FeedbackQuery {
            tags: BTreeSet::from(["schema-browser".to_owned()]),
            ..FeedbackQuery::default()
        }),
        vec![b]
    );
    assert_eq!(
        ids(FeedbackQuery {
            text: Some("LARGE CATALOG".into()),
            ..FeedbackQuery::default()
        }),
        vec![b],
        "text search covers the triage title, case-insensitively"
    );
    assert_eq!(
        ids(FeedbackQuery {
            triage_state: Some(TriageState::Pending),
            ..FeedbackQuery::default()
        }),
        vec![c, a]
    );
    assert_eq!(
        ids(FeedbackQuery {
            statuses: BTreeSet::from([FeedbackStatus::Verified]),
            ..FeedbackQuery::default()
        }),
        Vec::<FeedbackId>::new()
    );
}

#[test]
fn pages_continue_without_repeating_or_skipping() {
    let (_dir, store) = store();
    let ids: Vec<FeedbackId> = (0..7)
        .map(|n| record(&store, "bmux", &format!("item {n}"), Vec::new()))
        .collect();
    let mut seen = Vec::new();
    let mut query = FeedbackQuery {
        limit: 3,
        ..FeedbackQuery::default()
    };
    loop {
        let page = store.list(&query).unwrap();
        seen.extend(page.items.iter().map(|item| item.id));
        match page.next_before {
            Some(before) => query.before = Some(before),
            None => break,
        }
    }
    let mut expected = ids;
    expected.reverse();
    assert_eq!(seen, expected);
}

#[test]
fn a_list_says_that_it_goes_on_only_when_it_does() {
    let (_dir, store) = store();
    let ids: Vec<FeedbackId> = (0..4)
        .map(|n| record(&store, "bmux", &format!("item {n}"), Vec::new()))
        .collect();
    for order in [
        ListOrder::Newest,
        ListOrder::Occurrences,
        ListOrder::LastSeen,
    ] {
        let list = |limit, offset| {
            let page = store
                .list(&FeedbackQuery {
                    limit,
                    order,
                    offset,
                    ..FeedbackQuery::default()
                })
                .unwrap();
            (page.items.len(), page.next_before, page.next_offset)
        };
        assert_eq!(list(4, None), (4, None, None), "{order:?}");
        let more = if order == ListOrder::Newest {
            (3, Some(ids[1]), None)
        } else {
            assert_eq!(list(2, Some(2)), (2, None, None), "{order:?}");
            (3, None, Some(3))
        };
        assert_eq!(list(3, None), more, "{order:?}");
    }
}

#[test]
fn agents_resolve_but_only_people_verify_or_dismiss() {
    let (_dir, store) = store();
    let id = record(&store, "bmux", "copy fails", Vec::new());

    let resolved = store
        .set_status(
            &SetFeedbackStatusRequest {
                note: Some("Fixed by handling symlinks".into()),
                commits: vec!["abc123".into()],
                ..status(id, FeedbackStatus::AgentResolved, Actor::Agent)
            },
            5,
        )
        .unwrap();
    assert_eq!(resolved.status, FeedbackStatus::AgentResolved);
    let change = resolved.status_change.unwrap();
    assert_eq!(change.by, Actor::Agent);
    assert_eq!(change.commits, vec!["abc123".to_owned()]);

    assert!(matches!(
        store.set_status(&status(id, FeedbackStatus::Verified, Actor::Agent), 6),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    assert!(matches!(
        store.set_status(&status(id, FeedbackStatus::Dismissed, Actor::Agent), 6),
        Err(FeedbackStoreError::Forbidden(_))
    ));

    let verified = store
        .set_status(&status(id, FeedbackStatus::Verified, Actor::User), 7)
        .unwrap();
    assert_eq!(verified.status, FeedbackStatus::Verified);
    assert!(
        matches!(
            store.set_status(&status(id, FeedbackStatus::Open, Actor::Agent), 8),
            Err(FeedbackStoreError::Forbidden(_))
        ),
        "agents cannot reopen what a person verified"
    );
    let reopened = store
        .set_status(&status(id, FeedbackStatus::Open, Actor::User), 9)
        .unwrap();
    assert_eq!(reopened.status, FeedbackStatus::Open);
}

#[test]
fn links_are_idempotent_and_reject_missing_or_self_targets() {
    let (_dir, store) = store();
    let a = record(&store, "bmux", "a", Vec::new());
    let b = record(&store, "bmux", "b", Vec::new());
    let link = LinkFeedbackRequest {
        from: b,
        to: a,
        kind: LinkKind::Duplicate,
    };
    store.link(&link, 1).unwrap();
    let item = store.link(&link, 2).unwrap();
    assert_eq!(item.links.len(), 1);
    assert_eq!(item.links[0].target, a);
    assert!(
        store
            .link(&LinkFeedbackRequest { to: b, ..link }, 3)
            .is_err()
    );
    assert!(matches!(
        store.link(
            &LinkFeedbackRequest {
                to: FeedbackId(404),
                ..link
            },
            3
        ),
        Err(FeedbackStoreError::NotFound(_))
    ));
}

#[test]
fn intake_session_claims_are_compare_and_set() {
    let (_dir, store) = store();
    assert_eq!(store.intake_session().unwrap().session_id, None);
    let first = store
        .claim_intake_session(&ClaimIntakeSessionRequest {
            expected: None,
            session_id: "s1".into(),
        })
        .unwrap();
    assert_eq!(first.session_id.as_deref(), Some("s1"));
    let lost = store
        .claim_intake_session(&ClaimIntakeSessionRequest {
            expected: None,
            session_id: "s2".into(),
        })
        .unwrap();
    assert_eq!(
        lost.session_id.as_deref(),
        Some("s1"),
        "a stale claim adopts the winner"
    );
    let replaced = store
        .claim_intake_session(&ClaimIntakeSessionRequest {
            expected: Some("s1".into()),
            session_id: "s3".into(),
        })
        .unwrap();
    assert_eq!(replaced.session_id.as_deref(), Some("s3"));
}

#[test]
fn unknown_schema_versions_are_refused_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::database_path(dir.path());
    drop(FeedbackStore::open_at(&path).unwrap());
    {
        let database = crate::database::open(&path, std::time::Duration::from_secs(1)).unwrap();
        crate::database::block_on(async {
            use switchy_database::{Database as _, query::FilterableQuery as _};
            database
                .update("feedback_meta")
                .where_eq("id", 1)
                .value("version", 99)
                .execute(&database)
                .await
        })
        .unwrap();
    }
    assert!(matches!(
        FeedbackStore::open_at(&path),
        Err(FeedbackStoreError::UnsupportedSchema(99))
    ));
}

fn attach_request(
    id: FeedbackId,
    source: &std::path::Path,
    name: &str,
) -> bcode_feedback_models::AttachFeedbackRequest {
    bcode_feedback_models::AttachFeedbackRequest {
        id,
        source: source.to_string_lossy().into_owned(),
        name: name.into(),
        media_type: "application/x-bmux-recording".into(),
        description: Some("the pane around the feedback".into()),
        sensitive: false,
    }
}

#[test]
fn files_and_directory_trees_are_copied_into_the_store_and_read_back() {
    use bcode_feedback_models::AttachmentKind;
    let (dir, store) = store();
    let id = record(&store, "bmux", "flicker", Vec::new());
    let sources = tempfile::tempdir().unwrap();
    let file = sources.path().join("clip.txt");
    std::fs::write(&file, b"MARKER-B\n").unwrap();
    let tree = sources.path().join("cut");
    std::fs::create_dir_all(tree.join("nested")).unwrap();
    std::fs::write(tree.join("manifest.json"), b"{}").unwrap();
    std::fs::write(tree.join("nested").join("events_0.bin"), b"12345").unwrap();

    store
        .attach(&attach_request(id, &file, "clip.txt"), 10)
        .unwrap();
    let item = store.attach(&attach_request(id, &tree, "cut"), 11).unwrap();

    assert_eq!(item.attachments.len(), 2);
    let (text, cut) = (&item.attachments[0], &item.attachments[1]);
    assert_eq!(
        (text.ordinal, text.kind, text.bytes),
        (1, AttachmentKind::File, 9)
    );
    assert_eq!(
        (cut.ordinal, cut.kind, cut.bytes),
        (2, AttachmentKind::Directory, 7)
    );
    assert!(
        cut.path
            .starts_with(&dir.path().to_string_lossy().into_owned())
    );
    assert_eq!(std::fs::read(&text.path).unwrap(), b"MARKER-B\n");
    assert_eq!(
        std::fs::read(std::path::Path::new(&cut.path).join("nested/events_0.bin")).unwrap(),
        b"12345"
    );
    drop(sources);
    assert!(
        std::path::Path::new(&cut.path)
            .join("manifest.json")
            .exists(),
        "the store keeps its own copy after the source is gone"
    );
    assert_eq!(store.get(id).unwrap().attachments, item.attachments);
}

#[cfg(unix)]
#[test]
fn symbolic_links_and_missing_sources_are_refused_without_leaving_copies() {
    let (dir, store) = store();
    let id = record(&store, "bmux", "flicker", Vec::new());
    let sources = tempfile::tempdir().unwrap();
    let secret = sources.path().join("secret");
    std::fs::write(&secret, b"key").unwrap();
    let tree = sources.path().join("cut");
    std::fs::create_dir(&tree).unwrap();
    std::os::unix::fs::symlink(&secret, tree.join("link")).unwrap();
    let link = sources.path().join("direct-link");
    std::os::unix::fs::symlink(&secret, &link).unwrap();

    for (source, name) in [
        (tree.as_path(), "cut"),
        (link.as_path(), "link"),
        (sources.path().join("missing").as_path(), "missing"),
    ] {
        assert!(matches!(
            store.attach(&attach_request(id, source, name), 1),
            Err(FeedbackStoreError::AttachmentRejected(_))
        ));
    }
    assert_eq!(store.get(id).unwrap().attachments, Vec::new());
    let stored = dir.path().join("feedback/attachments").join(id.to_string());
    assert!(
        !stored.exists() || std::fs::read_dir(&stored).unwrap().next().is_none(),
        "nothing is left behind"
    );
}

#[test]
fn items_hold_a_bounded_number_of_attachments() {
    let (_dir, store) = store();
    let id = record(&store, "bmux", "flicker", Vec::new());
    let sources = tempfile::tempdir().unwrap();
    let file = sources.path().join("clip.txt");
    std::fs::write(&file, b"x").unwrap();
    for n in 0..bcode_feedback_models::MAX_ATTACHMENTS {
        store
            .attach(&attach_request(id, &file, &format!("clip-{n}.txt")), 1)
            .unwrap();
    }
    assert!(matches!(
        store.attach(&attach_request(id, &file, "one-more.txt"), 1),
        Err(FeedbackStoreError::AttachmentRejected(_))
    ));
}

fn submit(store: &FeedbackStore, text: &str, triage: TriageIntent, now: u64) -> FeedbackId {
    store
        .record_for_triage(
            &RecordForTriageRequest {
                item: RecordFeedbackRequest {
                    app: "bmux".into(),
                    text: text.into(),
                    facets: Vec::new(),
                },
                triage,
            },
            now,
        )
        .expect("record for triage")
        .id
}

fn requested() -> TriageIntent {
    TriageIntent::Requested {
        instructions: Some("bmux.capture_recording cuts the pane recording.".into()),
    }
}

fn due(holder: &str, ignore_retry_delay: bool) -> LeaseDueTriageRequest {
    LeaseDueTriageRequest {
        holder: holder.into(),
        lease_ms: 60_000,
        limit: 8,
        ignore_retry_delay,
    }
}

fn dispatch(store: &FeedbackStore, id: FeedbackId) -> TriageDispatch {
    store
        .get(id)
        .unwrap()
        .triage_dispatch
        .expect("triage request")
}

fn started(id: FeedbackId, holder: &str, generation: u32, turn: &str) -> TriageStartedRequest {
    TriageStartedRequest {
        id,
        holder: holder.into(),
        generation,
        session_id: "intake".into(),
        turn_id: turn.into(),
        session_authority: None,
    }
}

fn failed(id: FeedbackId, holder: &str, generation: u32, retry: bool) -> TriageFailedRequest {
    TriageFailedRequest {
        id,
        holder: holder.into(),
        generation,
        reason: "intake session unavailable".into(),
        retry,
    }
}

fn ended(
    id: FeedbackId,
    generation: u32,
    turn: &str,
    ending: IntakeTurnEnding,
) -> TriageTurnEndedRequest {
    TriageTurnEndedRequest {
        id,
        generation,
        turn_id: turn.into(),
        ending,
        detail: "Completed".into(),
        session_authority: None,
    }
}

#[test]
fn requested_triage_is_saved_with_the_item_and_skipped_triage_is_never_delivered() {
    let (_dir, store) = store();
    let queued = submit(&store, "the pane froze", requested(), 1_000);
    let skipped = submit(&store, "just noting", TriageIntent::Skipped, 1_000);
    let plain = record(&store, "bmux", "agent recorded", Vec::new());

    let request = dispatch(&store, queued);
    assert_eq!(request.state, TriageDispatchState::Queued);
    assert_eq!((request.generation, request.attempts), (1, 0));
    assert_eq!(request.next_attempt_at_ms, Some(1_000));
    assert_eq!(
        dispatch(&store, skipped).state,
        TriageDispatchState::Skipped
    );
    assert_eq!(store.get(plain).unwrap().triage_dispatch, None);

    let leases = store.lease_due_triage(&due("a", true), 1_000).unwrap();
    assert_eq!(
        leases.iter().map(|lease| lease.item.id).collect::<Vec<_>>(),
        vec![queued],
        "only the requested item is delivered"
    );
    assert_eq!(
        leases[0].instructions.as_deref(),
        Some("bmux.capture_recording cuts the pane recording.")
    );
    let lease = LeaseTriageRequest {
        id: skipped,
        holder: "a".into(),
        lease_ms: 60_000,
    };
    assert_eq!(store.lease_triage(&lease, 1_000).unwrap(), None);
}

#[test]
fn one_dispatcher_at_a_time_holds_an_item_until_its_lease_ends() {
    let (_dir, store) = store();
    let id = submit(&store, "flicker", requested(), 1_000);
    let lease = |holder: &str| LeaseTriageRequest {
        id,
        holder: holder.into(),
        lease_ms: 60_000,
    };
    assert!(
        store
            .lease_triage(&lease("bridge"), 1_000)
            .unwrap()
            .is_some()
    );
    assert_eq!(store.lease_triage(&lease("daemon"), 2_000).unwrap(), None);
    assert_eq!(
        store
            .lease_due_triage(&due("daemon", true), 2_000)
            .unwrap()
            .len(),
        0
    );
    // A dispatcher that died mid-delivery frees the item when its lease ends.
    let taken = store
        .lease_triage(&lease("daemon"), 61_001)
        .unwrap()
        .unwrap();
    assert_eq!(taken.generation, 1);
    // The previous holder can no longer record an outcome for it.
    assert!(matches!(
        store.triage_failed(&failed(id, "bridge", 1, true), 61_002),
        Err(FeedbackStoreError::Conflict(_))
    ));
}

#[test]
fn transient_failures_back_off_and_permanent_ones_block_with_their_reason() {
    let (_dir, store) = store();
    let id = submit(&store, "flicker", requested(), 1_000);
    assert_eq!(
        store
            .lease_due_triage(&due("a", false), 1_000)
            .unwrap()
            .len(),
        1
    );
    store
        .triage_failed(&failed(id, "a", 1, true), 1_000)
        .unwrap();
    let request = dispatch(&store, id);
    assert_eq!(request.state, TriageDispatchState::Queued);
    assert_eq!(request.attempts, 1);
    assert!(request.is_retrying());
    assert_eq!(request.next_attempt_at_ms, Some(1_000 + retry_delay_ms(1)));
    assert_eq!(
        request.last_error.as_deref(),
        Some("intake session unavailable")
    );

    // Not due before the delay, unless a just-started dispatcher ignores it.
    assert_eq!(
        store
            .lease_due_triage(&due("a", false), 2_000)
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .lease_due_triage(&due("a", true), 2_000)
            .unwrap()
            .len(),
        1
    );
    store
        .triage_failed(&failed(id, "a", 1, true), 2_000)
        .unwrap();
    assert_eq!(
        dispatch(&store, id).next_attempt_at_ms,
        Some(2_000 + retry_delay_ms(2))
    );
    assert!(retry_delay_ms(2) > retry_delay_ms(1));
    assert_eq!(
        retry_delay_ms(100),
        retry_delay_ms(30),
        "the delay is capped"
    );

    let later = 2_000 + retry_delay_ms(2);
    assert_eq!(
        store
            .lease_due_triage(&due("a", false), later)
            .unwrap()
            .len(),
        1
    );
    store
        .triage_failed(&failed(id, "a", 1, false), later)
        .unwrap();
    let request = dispatch(&store, id);
    assert_eq!(request.state, TriageDispatchState::Blocked);
    assert_eq!(
        request.blocked_reason.as_deref(),
        Some("intake session unavailable")
    );
    assert_eq!(
        store
            .lease_due_triage(&due("a", true), later)
            .unwrap()
            .len(),
        0
    );

    // A person asks again: delivery resumes with a fresh generation.
    store.request_triage(id, later + 1).unwrap();
    let request = dispatch(&store, id);
    assert_eq!(request.state, TriageDispatchState::Queued);
    assert_eq!((request.generation, request.attempts), (2, 0));
    assert_eq!(request.blocked_reason, None);
}

#[test]
fn repeated_starts_of_one_generation_are_idempotent_and_triage_completes_the_request() {
    let (_dir, store) = store();
    let id = submit(&store, "flicker", requested(), 1_000);
    let lease = store
        .lease_due_triage(&due("a", false), 1_000)
        .unwrap()
        .remove(0);
    assert_eq!(lease.idempotency_key(), "feedback:fb-1");
    store
        .triage_started(&started(id, "a", 1, "t1"), 1_000)
        .unwrap();
    // A second dispatcher that delivered the same generation (and got the same turn back)
    // records nothing new.
    store
        .triage_started(&started(id, "b", 1, "t1"), 1_100)
        .unwrap();
    let request = dispatch(&store, id);
    assert_eq!(request.state, TriageDispatchState::Started);
    assert_eq!(request.turn_id.as_deref(), Some("t1"));
    assert_eq!(
        store
            .started_triages(&StartedTriageQuery {
                limit: 8,
                session_authority: None,
            })
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        store.triage_started(&started(id, "a", 2, "t2"), 1_200),
        Err(FeedbackStoreError::Conflict(_))
    ));

    store
        .triage(
            &TriageFeedbackRequest {
                id,
                triage: Triage {
                    title: "Pane flickers".into(),
                    ..Triage::default()
                },
            },
            2_000,
        )
        .unwrap();
    assert_eq!(dispatch(&store, id).state, TriageDispatchState::Completed);
    assert_eq!(
        store
            .started_triages(&StartedTriageQuery {
                limit: 8,
                session_authority: None,
            })
            .unwrap()
            .len(),
        0
    );
    // A late report that the turn ended changes nothing.
    store
        .triage_turn_ended(&ended(id, 1, "t1", IntakeTurnEnding::Untriaged), 3_000)
        .unwrap();
    assert_eq!(dispatch(&store, id).state, TriageDispatchState::Completed);
    // Asking again for a triaged item triages it anew as a new turn.
    let again = store.request_triage(id, 3_000).unwrap();
    assert_eq!(again.triage_state, TriageState::Pending);
    let request = again.triage_dispatch.unwrap();
    assert_eq!(
        (request.state, request.generation),
        (TriageDispatchState::Queued, 2)
    );
}

#[test]
fn turns_that_end_without_triage_are_delivered_again_then_block() {
    let (_dir, store) = store();
    let id = submit(&store, "flicker", requested(), 1_000);
    let mut now = 1_000;
    // A failed turn (such as an unavailable provider) is delivered again as a new turn.
    store.lease_due_triage(&due("a", false), now).unwrap();
    store
        .triage_started(&started(id, "a", 1, "t1"), now)
        .unwrap();
    store
        .triage_turn_ended(&ended(id, 1, "t1", IntakeTurnEnding::Failed), now)
        .unwrap();
    let request = dispatch(&store, id);
    assert_eq!(request.state, TriageDispatchState::Queued);
    assert_eq!(request.generation, 2);
    // An end report for a turn that is no longer current is ignored.
    store
        .triage_turn_ended(&ended(id, 1, "t1", IntakeTurnEnding::Cancelled), now)
        .unwrap();
    assert_eq!(dispatch(&store, id).state, TriageDispatchState::Queued);

    for generation in 2..=MAX_TRIAGE_GENERATIONS {
        now += retry_delay_ms(10);
        let lease = store
            .lease_due_triage(&due("a", false), now)
            .unwrap()
            .remove(0);
        assert_eq!(lease.generation, generation);
        assert_eq!(
            lease.idempotency_key(),
            format!("feedback:fb-1:{generation}")
        );
        let turn = format!("t{generation}");
        store
            .triage_started(&started(id, "a", generation, &turn), now)
            .unwrap();
        store
            .triage_turn_ended(
                &ended(id, generation, &turn, IntakeTurnEnding::Untriaged),
                now,
            )
            .unwrap();
    }
    let request = dispatch(&store, id);
    assert_eq!(request.state, TriageDispatchState::Blocked);
    assert!(
        request
            .blocked_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("without triaging")),
        "{request:?}"
    );
}

#[test]
fn a_cancelled_intake_turn_blocks_delivery() {
    let (_dir, store) = store();
    let id = submit(&store, "flicker", requested(), 1_000);
    store.lease_due_triage(&due("a", false), 1_000).unwrap();
    store
        .triage_started(&started(id, "a", 1, "t1"), 1_000)
        .unwrap();
    store
        .triage_turn_ended(&ended(id, 1, "t1", IntakeTurnEnding::Cancelled), 2_000)
        .unwrap();
    assert_eq!(dispatch(&store, id).state, TriageDispatchState::Blocked);
}

#[test]
fn repeatedly_failing_intake_turns_back_off_then_block_with_the_reason() {
    let (_dir, store) = store();
    let id = submit(&store, "flicker", requested(), 1_000);
    let mut now = 1_000;
    let mut delays = Vec::new();
    for generation in 1..=MAX_FAILED_TRIAGE_TURNS {
        let lease = store
            .lease_due_triage(&due("a", false), now)
            .unwrap()
            .remove(0);
        assert_eq!(lease.generation, generation);
        let turn = format!("t{generation}");
        store
            .triage_started(&started(id, "a", generation, &turn), now)
            .unwrap();
        let ended_at = now;
        let request = store
            .triage_turn_ended(
                &TriageTurnEndedRequest {
                    detail: "ProviderUnavailable".into(),
                    ..ended(id, generation, &turn, IntakeTurnEnding::Failed)
                },
                ended_at,
            )
            .unwrap()
            .triage_dispatch
            .unwrap();
        if generation < MAX_FAILED_TRIAGE_TURNS {
            assert_eq!(request.state, TriageDispatchState::Queued);
            let next = request.next_attempt_at_ms.unwrap();
            delays.push(next - ended_at);
            // Not due again before its delay.
            assert_eq!(
                store
                    .lease_due_triage(&due("a", false), next - 1)
                    .unwrap()
                    .len(),
                0
            );
            now = next;
        } else {
            assert_eq!(request.state, TriageDispatchState::Blocked, "{request:?}");
            let reason = request.blocked_reason.unwrap();
            assert!(reason.contains("intake turns failed"), "{reason}");
            assert!(reason.contains("ProviderUnavailable"), "{reason}");
        }
    }
    assert!(
        delays.windows(2).all(|pair| pair[0] < pair[1]),
        "{delays:?}"
    );
    // Blocked delivery is not leased again until a person asks.
    assert_eq!(
        store
            .lease_due_triage(&due("a", true), now + retry_delay_ms(20))
            .unwrap()
            .len(),
        0
    );
    let requeued = store
        .request_triage(id, now)
        .unwrap()
        .triage_dispatch
        .unwrap();
    assert_eq!(requeued.state, TriageDispatchState::Queued);
}

#[test]
fn stores_written_before_triage_requests_gain_them_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::database_path(dir.path());
    let legacy = {
        let store = FeedbackStore::open_at(&path).unwrap();
        record(&store, "bmux", "saved before triage requests", Vec::new())
    };
    {
        let database = crate::database::open(&path, std::time::Duration::from_secs(1)).unwrap();
        crate::database::block_on(
            switchy_database::schema::drop_table(crate::dispatch::TABLE).execute(&database),
        )
        .unwrap();
    }
    let store = FeedbackStore::open_at(&path).unwrap();
    assert_eq!(store.get(legacy).unwrap().triage_dispatch, None);
    let queued = store.request_triage(legacy, 5_000).unwrap();
    assert_eq!(
        queued.triage_dispatch.map(|dispatch| dispatch.state),
        Some(TriageDispatchState::Queued)
    );
}

#[test]
fn session_authority_is_durable_unique_and_migrates_legacy_databases() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let path_a = crate::database_path(dir_a.path());
    let path_b = crate::database_path(dir_b.path());

    let auth_a1 = FeedbackStore::open_at(&path_a)
        .unwrap()
        .session_authority()
        .unwrap();
    let auth_a2 = FeedbackStore::open_at(&path_a)
        .unwrap()
        .session_authority()
        .unwrap();
    let auth_b = FeedbackStore::open_at(&path_b)
        .unwrap()
        .session_authority()
        .unwrap();

    assert!(auth_a1.starts_with("store-"));
    assert_eq!(auth_a1, auth_a2, "authority must persist across reopen");
    assert_ne!(
        auth_a1, auth_b,
        "independent state dirs must generate distinct authorities"
    );

    // Simulate a pre-upgrade store lacking the additive session authority columns and indexes.
    {
        let database = crate::database::open(&path_b, std::time::Duration::from_secs(1)).unwrap();
        crate::database::block_on(async {
            for (index, table) in [
                ("feedback_triage_requests_authority", crate::dispatch::TABLE),
                (
                    "feedback_reports_intake_authority",
                    crate::reports::schema::REPORTS,
                ),
                (
                    "feedback_reports_notice_authority",
                    crate::reports::schema::REPORTS,
                ),
            ] {
                switchy_database::schema::drop_index(index, table)
                    .if_exists()
                    .execute(&database)
                    .await
                    .unwrap();
            }
            for (table, column) in [
                ("feedback_meta", "session_authority"),
                (crate::dispatch::TABLE, "session_authority"),
                (crate::reports::schema::REPORTS, "session_authority"),
                (crate::reports::schema::REPORTS, "intake_session_authority"),
            ] {
                switchy_database::schema::alter_table(table)
                    .drop_column(column.into())
                    .execute(&database)
                    .await
                    .unwrap();
            }
        });
    }
    let reopened = FeedbackStore::open_at(&path_b).unwrap();
    let migrated_1 = reopened.session_authority().unwrap();
    let migrated_2 = reopened.session_authority().unwrap();
    assert!(migrated_1.starts_with("store-"));
    assert_eq!(migrated_1, migrated_2);
}

fn test_report_with_authority(
    session: &str,
    title: &str,
    what: &str,
    fingerprint: Option<&str>,
    session_authority: Option<String>,
) -> bcode_feedback_models::ReportFeedbackRequest {
    bcode_feedback_models::ReportFeedbackRequest {
        report: bcode_feedback_models::AgentReport {
            app: "bcode".into(),
            title: title.into(),
            what_happened: what.into(),
            expected: None,
            impact: None,
            evidence: None,
            area: None,
            fingerprint: fingerprint.map(str::to_owned),
        },
        reporter: bcode_feedback_models::Reporter {
            session_id: Some(session.into()),
            ..bcode_feedback_models::Reporter::new(bcode_feedback_models::ReporterKind::Agent)
        },
        delivery_id: None,
        transcript: None,
        reported_at_ms: None,
        imported: false,
        target_origin: None,
        destination_unknown: false,
        session_authority,
    }
}

#[test]
fn bounded_started_triage_reads_do_not_starve_target_owner() {
    use bcode_feedback_models::MAX_DISPATCH_BATCH;

    let (_dir, store) = store();
    let foreign = Some("store-foreign".to_owned());
    let target = Some("store-target".to_owned());

    for index in 0..(MAX_DISPATCH_BATCH + 10) {
        let id = submit(
            &store,
            &format!("foreign triage {index}"),
            requested(),
            1_000,
        );
        let lease = store
            .lease_triage(
                &LeaseTriageRequest {
                    id,
                    holder: "foreign".into(),
                    lease_ms: 60_000,
                },
                1_000,
            )
            .unwrap()
            .unwrap();
        store
            .triage_started(
                &TriageStartedRequest {
                    session_authority: foreign.clone(),
                    ..started(id, &lease.holder, lease.generation, &format!("ft-{index}"))
                },
                1_000,
            )
            .unwrap();
    }
    let mut target_items = Vec::new();
    for index in 0..2 {
        let id = submit(
            &store,
            &format!("target triage {index}"),
            requested(),
            2_000,
        );
        let lease = store
            .lease_triage(
                &LeaseTriageRequest {
                    id,
                    holder: "target".into(),
                    lease_ms: 60_000,
                },
                2_000,
            )
            .unwrap()
            .unwrap();
        store
            .triage_started(
                &TriageStartedRequest {
                    session_authority: target.clone(),
                    ..started(id, &lease.holder, lease.generation, &format!("tt-{index}"))
                },
                2_000,
            )
            .unwrap();
        target_items.push(id);
    }
    let found_triages = store
        .started_triages(&StartedTriageQuery {
            limit: 8,
            session_authority: target.clone(),
        })
        .unwrap();
    let found_ids: Vec<_> = found_triages.iter().map(|item| item.id).collect();
    assert_eq!(found_ids, target_items);
    assert!(
        found_triages
            .iter()
            .all(|item| item.session_authority == target)
    );
}

fn start_adjudication_report(
    store: &FeedbackStore,
    policy: &bcode_feedback_models::ReportPolicy,
    session: &str,
    holder: &str,
    turn_id: &str,
    authority: Option<String>,
    now_ms: u64,
) -> String {
    use bcode_feedback_models::{
        AdjudicationStartedRequest, LeaseAdjudicationRequest, ReportState,
    };

    let receipt = store
        .report(
            &test_report_with_authority(
                session,
                "page_list ordering confusion",
                "Results from page_list come back in a strange order.",
                None,
                authority.clone(),
            ),
            policy,
            now_ms,
        )
        .unwrap();
    assert_eq!(receipt.state, ReportState::Pending);
    let batch = store
        .lease_adjudication(
            &LeaseAdjudicationRequest {
                holder: holder.into(),
                lease_ms: 60_000,
                limit: 1,
                ignore_retry_delay: true,
            },
            now_ms,
        )
        .unwrap()
        .unwrap();
    store
        .adjudication_started(&AdjudicationStartedRequest {
            key: batch.key.clone(),
            holder: batch.holder,
            session_id: format!("{holder}-intake"),
            turn_id: turn_id.into(),
            session_authority: authority,
        })
        .unwrap();
    batch.key
}

fn start_triage_item(
    store: &FeedbackStore,
    text: &str,
    holder: &str,
    turn_id: &str,
    authority: Option<String>,
    now_ms: u64,
) -> FeedbackId {
    let id = submit(store, text, requested(), now_ms);
    let lease = store
        .lease_triage(
            &LeaseTriageRequest {
                id,
                holder: holder.into(),
                lease_ms: 60_000,
            },
            now_ms,
        )
        .unwrap()
        .unwrap();
    store
        .triage_started(
            &TriageStartedRequest {
                session_authority: authority,
                ..started(id, &lease.holder, lease.generation, turn_id)
            },
            now_ms,
        )
        .unwrap();
    id
}

#[test]
fn bounded_started_adjudication_reads_do_not_starve_target_owner() {
    use bcode_feedback_models::{ReportPolicy, ReportState};

    let (_dir, store) = store();
    let foreign = Some("store-foreign".to_owned());
    let target = Some("store-target".to_owned());
    let policy = ReportPolicy {
        max_new_per_session: 500,
        max_new_per_day: 500,
        ..ReportPolicy::default()
    };
    let anchor = store
        .report(
            &test_report_with_authority(
                "s-anchor",
                "page_list output ordering bug",
                "The page_list output is ordered strangely and hard to read.",
                None,
                foreign.clone(),
            ),
            &policy,
            1_000,
        )
        .unwrap();
    assert_eq!(anchor.state, ReportState::Filed);

    for index in 0..70 {
        start_adjudication_report(
            &store,
            &policy,
            &format!("s-f-adj-{index}"),
            "foreign",
            &format!("fa-turn-{index}"),
            foreign.clone(),
            2_000 + index,
        );
    }
    let target_key = start_adjudication_report(
        &store,
        &policy,
        "s-t-adj-1",
        "target",
        "ta-turn-1",
        target.clone(),
        5_000,
    );
    let found_batches = store
        .started_adjudications(&StartedTriageQuery {
            limit: 8,
            session_authority: target.clone(),
        })
        .unwrap();
    assert_eq!(found_batches.len(), 1);
    assert_eq!(found_batches[0].key, target_key);
    assert_eq!(found_batches[0].session_authority, target);
}

#[test]
fn bounded_notice_reads_do_not_starve_target_owner() {
    use bcode_feedback_models::{NoticeQuery, ReportPolicy, ReportState};

    let (_dir, store) = store();
    let foreign = Some("store-foreign".to_owned());
    let target = Some("store-target".to_owned());
    let policy = ReportPolicy {
        max_new_per_session: 500,
        max_new_per_day: 500,
        ..ReportPolicy::default()
    };

    for index in 0..32 {
        let req = test_report_with_authority(
            &format!("s-fn-{index}"),
            &format!("foreign unique failure {index}"),
            &format!("foreign unique detail {index}"),
            Some(&format!("tool_error:foreign_notice:{index}")),
            foreign.clone(),
        );
        assert_eq!(
            store.report(&req, &policy, 6_000 + index).unwrap().state,
            ReportState::Filed
        );
    }
    for index in 0..16 {
        let req = test_report_with_authority(
            &format!("s-ln-{index}"),
            &format!("legacy unique failure {index}"),
            &format!("legacy unique detail {index}"),
            Some(&format!("tool_error:legacy_notice:{index}")),
            None,
        );
        assert_eq!(
            store.report(&req, &policy, 7_000 + index).unwrap().state,
            ReportState::Filed
        );
    }
    let mut target_reports = Vec::new();
    for index in 0..2 {
        let req = test_report_with_authority(
            &format!("s-tn-{index}"),
            &format!("target unique failure {index}"),
            &format!("target unique detail {index}"),
            Some(&format!("tool_error:target_notice:{index}")),
            target.clone(),
        );
        let receipt = store.report(&req, &policy, 8_000 + index).unwrap();
        assert_eq!(receipt.state, ReportState::Filed);
        target_reports.push(receipt.report);
    }
    let found_notices = store
        .pending_notices(&NoticeQuery {
            limit: 8,
            session_authority: target.clone(),
        })
        .unwrap();
    let notice_ids: Vec<_> = found_notices.iter().map(|n| n.report).collect();
    assert_eq!(notice_ids, target_reports);
    assert!(
        found_notices
            .iter()
            .all(|notice| notice.session_authority == target)
    );
}

#[test]
fn triage_authority_fences_reject_stale_foreign_and_legacy_null_mutations() {
    let (_dir, store) = store();
    let auth_a = Some("store-owner-a".to_owned());
    let auth_b = Some("store-owner-b".to_owned());

    let item_a = start_triage_item(&store, "owner A item", "a", "ta-1", auth_a.clone(), 1_000);
    assert!(matches!(
        store.triage_started(
            &TriageStartedRequest {
                session_authority: auth_b.clone(),
                ..started(item_a, "a", 1, "ta-1")
            },
            1_100,
        ),
        Err(FeedbackStoreError::Conflict(_))
    ));
    assert!(matches!(
        store.triage_turn_ended(
            &TriageTurnEndedRequest {
                session_authority: auth_b.clone(),
                ..ended(item_a, 1, "ta-1", IntakeTurnEnding::Failed)
            },
            1_200,
        ),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    assert_eq!(dispatch(&store, item_a).state, TriageDispatchState::Started);

    let item_legacy = start_triage_item(&store, "legacy null item", "legacy", "tl-1", None, 1_000);
    assert!(matches!(
        store.triage_turn_ended(
            &TriageTurnEndedRequest {
                session_authority: auth_a.clone(),
                ..ended(item_legacy, 1, "tl-1", IntakeTurnEnding::Failed)
            },
            1_200,
        ),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    assert!(matches!(
        store.triage_turn_ended_local(
            &TriageTurnEndedRequest {
                session_authority: auth_b,
                ..ended(item_a, 1, "ta-1", IntakeTurnEnding::Failed)
            },
            1_200,
        ),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    store
        .triage_turn_ended_local(
            &TriageTurnEndedRequest {
                session_authority: auth_a,
                ..ended(item_legacy, 1, "tl-1", IntakeTurnEnding::Failed)
            },
            1_300,
        )
        .unwrap();
    assert_eq!(
        dispatch(&store, item_legacy).state,
        TriageDispatchState::Queued
    );
}

#[test]
fn adjudication_authority_fence_rejects_foreign_turn_end() {
    use bcode_feedback_models::{
        AdjudicationStartedRequest, AdjudicationTurnEndedRequest, LeaseAdjudicationRequest,
        ReportPolicy, ReportState,
    };

    let (_dir, store) = store();
    let auth_a = Some("store-owner-a".to_owned());
    let auth_b = Some("store-owner-b".to_owned());
    let policy = ReportPolicy::default();

    store
        .report(
            &test_report_with_authority(
                "s-a",
                "page_list output ordering bug",
                "The page_list output is ordered strangely and hard to read.",
                None,
                auth_a.clone(),
            ),
            &policy,
            1_000,
        )
        .unwrap();
    let rep_pending = store
        .report(
            &test_report_with_authority(
                "s-p",
                "page_list ordering confusion",
                "Results from page_list come back in a strange order.",
                None,
                auth_a.clone(),
            ),
            &policy,
            1_100,
        )
        .unwrap();
    assert_eq!(rep_pending.state, ReportState::Pending);
    let batch = store
        .lease_adjudication(
            &LeaseAdjudicationRequest {
                holder: "a".into(),
                lease_ms: 60_000,
                limit: 8,
                ignore_retry_delay: true,
            },
            1_100,
        )
        .unwrap()
        .unwrap();
    store
        .adjudication_started(&AdjudicationStartedRequest {
            key: batch.key.clone(),
            holder: batch.holder,
            session_id: "intake-a".into(),
            turn_id: "adj-a-1".into(),
            session_authority: auth_a,
        })
        .unwrap();
    assert!(matches!(
        store.adjudication_turn_ended(
            &AdjudicationTurnEndedRequest {
                key: batch.key,
                turn_id: "adj-a-1".into(),
                ending: IntakeTurnEnding::Failed,
                tokens: Some(99),
                detail: Some("wrong owner".into()),
                session_authority: auth_b,
            },
            &policy,
            1_200,
        ),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    assert_eq!(store.stats().unwrap().llm_turns, 0);
}

#[test]
fn notice_authority_fence_rejects_foreign_legacy_null_and_mixed_batches_atomically() {
    use bcode_feedback_models::{NoticeQuery, NoticesShownRequest, ReportPolicy};

    let (_dir, store) = store();
    let auth_a = Some("store-owner-a".to_owned());
    let auth_b = Some("store-owner-b".to_owned());
    let policy = ReportPolicy::default();

    let rep_a = store
        .report(
            &test_report_with_authority(
                "s-a",
                "owner A failure",
                "distinct error for owner A notice test",
                Some("tool_error:owner_a:notice"),
                auth_a.clone(),
            ),
            &policy,
            1_000,
        )
        .unwrap();
    let rep_b = store
        .report(
            &test_report_with_authority(
                "s-b",
                "owner B failure",
                "distinct error for owner B notice test",
                Some("tool_error:owner_b:notice"),
                auth_b.clone(),
            ),
            &policy,
            1_050,
        )
        .unwrap();
    let rep_null = store
        .report(
            &test_report_with_authority(
                "s-null",
                "legacy unattributed report",
                "distinct legacy report with no authority",
                Some("tool_error:legacy:notice"),
                None,
            ),
            &policy,
            1_060,
        )
        .unwrap();

    assert!(matches!(
        store.notices_shown(&NoticesShownRequest {
            reports: vec![rep_a.report],
            session_authority: auth_b,
        }),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    assert!(matches!(
        store.notices_shown(&NoticesShownRequest {
            reports: vec![rep_null.report],
            session_authority: auth_a.clone(),
        }),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    assert!(matches!(
        store.notices_shown(&NoticesShownRequest {
            reports: vec![rep_a.report, rep_b.report],
            session_authority: auth_a.clone(),
        }),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    let still_pending = store
        .pending_notices(&NoticeQuery {
            limit: 16,
            session_authority: auth_a,
        })
        .unwrap();
    assert_eq!(still_pending.len(), 1);
    assert_eq!(still_pending[0].report, rep_a.report);
}

mod editing;
mod merges;
mod reports;
mod waiting;
