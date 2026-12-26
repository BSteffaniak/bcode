//! Undoing merges, in any order.

use std::collections::{BTreeMap, BTreeSet};

use bcode_feedback_models::{
    Actor, FeedbackChange, FeedbackId, FeedbackItem, FeedbackLink, FeedbackStatus,
    LeaseTriageRequest, LinkFeedbackRequest, LinkKind, MergeFeedbackRequest, NoteFeedbackRequest,
    OccurrenceSummary, StatusChange, UnmergeFeedbackRequest,
};

use super::reports::{filed, report, request};
use super::{due, record, requested, status, store, submit};
use crate::{FeedbackStore, FeedbackStoreError};

/// What a merge changes on an item and its undo must bring back.
#[derive(Debug, Clone, PartialEq)]
struct State {
    status: FeedbackStatus,
    status_change: Option<StatusChange>,
    merged_into: Option<FeedbackId>,
    links: Vec<FeedbackLink>,
    summary: Option<OccurrenceSummary>,
    /// Each occurrence, with the item it was moved from.
    occurrences: BTreeMap<u64, Option<FeedbackId>>,
    notes: BTreeSet<String>,
}

fn state(item: FeedbackItem) -> State {
    State {
        status: item.status,
        status_change: item.status_change,
        merged_into: item.merged_into,
        links: item.links,
        summary: item.occurrence_summary,
        occurrences: item
            .occurrences
            .iter()
            .map(|occurrence| (occurrence.id, occurrence.moved_from))
            .collect(),
        notes: item
            .history
            .into_iter()
            .filter_map(|event| match event.change {
                FeedbackChange::Note { text } => Some(text),
                _ => None,
            })
            .collect(),
    }
}

fn states(store: &FeedbackStore, items: &[FeedbackId]) -> BTreeMap<FeedbackId, State> {
    items
        .iter()
        .map(|&id| (id, state(store.get(id).unwrap())))
        .collect()
}

fn note(store: &FeedbackStore, id: FeedbackId, text: &str) {
    store
        .note(
            &NoteFeedbackRequest {
                id,
                actor: Actor::User,
                text: text.into(),
                retriage: false,
            },
            1_500,
        )
        .unwrap();
}

/// `count` items that share nothing, each with two occurrences and a note.
fn items(store: &FeedbackStore, count: usize) -> Vec<FeedbackId> {
    (0..count)
        .map(|index| {
            let tool = format!("tool_{}", char::from(b'a' + u8::try_from(index).unwrap()));
            let problem = |session: &str| {
                request(
                    session,
                    &format!("{tool} was not offered"),
                    &format!("{tool} was absent."),
                    Some(&format!("tool_unavailable:{tool}")),
                )
            };
            let id = filed(store, &problem(&format!("s-{index}")));
            let again = report(store, &problem("s-shared"), 1_200);
            assert_eq!(again.item, Some(id));
            note(store, id, &format!("first on {id}"));
            id
        })
        .collect()
}

fn merge(store: &FeedbackStore, loser: FeedbackId, survivor: FeedbackId) {
    store
        .merge(
            &MergeFeedbackRequest {
                survivor,
                loser,
                reasoning: "The same missing tool.".into(),
            },
            Actor::User,
            3_000,
        )
        .unwrap();
}

fn undo(store: &FeedbackStore, item: FeedbackId) {
    store
        .unmerge(
            &UnmergeFeedbackRequest { item, reason: None },
            Actor::User,
            4_000,
        )
        .unwrap();
}

#[test]
fn a_chain_of_two_merges_is_undone_in_either_order() {
    let (_dir, store) = store();
    let ids = items(&store, 3);
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    let before = states(&store, &ids);
    for order in [[a, b], [b, a]] {
        merge(&store, a, b);
        merge(&store, b, c);
        assert_eq!(state(store.get(c).unwrap()).occurrences.len(), 6);
        assert_eq!(state(store.get(c).unwrap()).notes.len(), 3);
        undo(&store, order[0]);
        if order[0] == b {
            // A is still merged into B, so its entries go there.
            assert_eq!(state(store.get(b).unwrap()).occurrences.len(), 4);
            assert_eq!(state(store.get(b).unwrap()).notes.len(), 2);
        } else {
            assert_eq!(state(store.get(a).unwrap()), before[&a]);
            assert_eq!(state(store.get(c).unwrap()).occurrences.len(), 4);
        }
        undo(&store, order[1]);
        assert_eq!(states(&store, &ids), before, "undone as {order:?}");
    }
}

#[test]
fn what_an_item_gains_while_merged_into_stays_with_it() {
    let (_dir, store) = store();
    let ids = items(&store, 3);
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    merge(&store, a, b);
    note(&store, b, "said of B while it held A");
    merge(&store, b, c);
    note(&store, c, "said of C while it held both");
    undo(&store, a);
    undo(&store, b);
    let after = states(&store, &ids);
    assert_eq!(after[&a].notes, BTreeSet::from([format!("first on {a}")]));
    assert_eq!(
        after[&b].notes,
        BTreeSet::from([
            format!("first on {b}"),
            "said of B while it held A".to_owned()
        ])
    );
    assert_eq!(
        after[&c].notes,
        BTreeSet::from([
            format!("first on {c}"),
            "said of C while it held both".to_owned()
        ])
    );
}

#[test]
fn undoing_a_merge_keeps_a_duplicate_link_that_was_there_before() {
    let (_dir, store) = store();
    let ids = items(&store, 2);
    store
        .link(
            &LinkFeedbackRequest {
                from: ids[0],
                to: ids[1],
                kind: LinkKind::Duplicate,
            },
            2_000,
        )
        .unwrap();
    let before = states(&store, &ids);
    assert_eq!(before[&ids[0]].links.len(), 1);
    merge(&store, ids[0], ids[1]);
    undo(&store, ids[0]);
    assert_eq!(states(&store, &ids), before);
}

/// Xorshift: the same orders on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(bound).unwrap()).unwrap()
    }
}

/// An item's occurrences, with where each was moved from, and its notes.
type Entries = (BTreeMap<u64, Option<FeedbackId>>, BTreeSet<String>);

/// What each item must look like when `parents` are the merges in force.
fn expected(
    before: &BTreeMap<FeedbackId, State>,
    parents: &BTreeMap<FeedbackId, FeedbackId>,
) -> BTreeMap<FeedbackId, Entries> {
    let mut expected: BTreeMap<_, Entries> =
        before.keys().map(|&id| (id, Entries::default())).collect();
    for (&home, state) in before {
        let (mut holder, mut from) = (home, None);
        while let Some(&parent) = parents.get(&holder) {
            (holder, from) = (parent, Some(holder));
        }
        let entries = expected.get_mut(&holder).unwrap();
        entries.0.extend(
            state
                .occurrences
                .keys()
                .map(|&occurrence| (occurrence, from)),
        );
        entries.1.extend(state.notes.iter().cloned());
    }
    expected
}

/// Merge and undo at random, checking every item after each step, then undo what is left.
fn random_orders(seed: u64, rounds: usize, steps: usize) {
    let (_dir, store) = store();
    let ids = items(&store, 7);
    let mut random = Random(seed);
    let before = states(&store, &ids);
    for round in 0..rounds {
        let mut parents: BTreeMap<FeedbackId, FeedbackId> = BTreeMap::new();
        let mut trace = Vec::new();
        for step in 0..steps {
            let merged: Vec<_> = parents.keys().copied().collect();
            let free: Vec<_> = ids
                .iter()
                .copied()
                .filter(|id| !parents.contains_key(id))
                .collect();
            // Merges are likelier, so that long chains form.
            if free.len() > 1 && (merged.is_empty() || random.below(5) < 3) {
                let loser = free[random.below(free.len())];
                let others: Vec<_> = free.into_iter().filter(|id| *id != loser).collect();
                let survivor = others[random.below(others.len())];
                merge(&store, loser, survivor);
                parents.insert(loser, survivor);
                trace.push(format!("{loser}>{survivor}"));
            } else {
                let item = merged[random.below(merged.len())];
                undo(&store, item);
                parents.remove(&item);
                trace.push(format!("undo {item}"));
            }
            let entries: BTreeMap<_, _> = states(&store, &ids)
                .into_iter()
                .map(|(id, state)| (id, (state.occurrences, state.notes)))
                .collect();
            assert_eq!(
                entries,
                expected(&before, &parents),
                "seed {seed}, round {round}, step {step}: {trace:?}"
            );
        }
        while !parents.is_empty() {
            let merged: Vec<_> = parents.keys().copied().collect();
            let item = merged[random.below(merged.len())];
            undo(&store, item);
            parents.remove(&item);
            trace.push(format!("undo {item}"));
        }
        assert_eq!(
            states(&store, &ids),
            before,
            "seed {seed}, round {round}: {trace:?}"
        );
    }
}

#[test]
fn any_order_of_merges_and_undos_gives_back_the_state_before() {
    // Separate stores, so that the orders are checked side by side.
    std::thread::scope(|scope| {
        for seed in [1, 0x9e37_79b9, 0xdead_beef, 0x0123_4567_89ab_cdef] {
            scope.spawn(move || random_orders(seed, 6, 14));
        }
    });
}

#[test]
fn a_merged_item_waits_for_triage_until_its_merge_is_undone() {
    let (_dir, store) = store();
    let survivor = record(&store, "bmux", "the sidebar flickers", Vec::new());
    let merged = submit(&store, "sidebar flicker", requested(), 1_000);
    let other = submit(&store, "the clock is slow", requested(), 1_000);
    merge(&store, merged, survivor);
    let leased: Vec<_> = store
        .lease_due_triage(&due("a", true), 2_000)
        .unwrap()
        .into_iter()
        .map(|lease| lease.item.id)
        .collect();
    assert_eq!(leased, [other], "a merged item costs no model turn");
    assert!(
        store
            .lease_triage(
                &LeaseTriageRequest {
                    id: merged,
                    holder: "a".into(),
                    lease_ms: 60_000,
                },
                2_000
            )
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        store.request_triage(merged, 2_000),
        Err(FeedbackStoreError::Forbidden(_))
    ));
    undo(&store, merged);
    let leased: Vec<_> = store
        .lease_due_triage(&due("b", false), 5_000)
        .unwrap()
        .into_iter()
        .map(|lease| lease.item.id)
        .collect();
    assert_eq!(leased, [merged], "the undone item is triaged after all");
}

#[test]
fn undoing_a_merge_brings_back_the_status_a_person_set() {
    let (_dir, store) = store();
    let ids = items(&store, 2);
    store
        .set_status(
            &status(ids[0], FeedbackStatus::Verified, Actor::User),
            2_000,
        )
        .unwrap();
    let before = states(&store, &ids);
    merge(&store, ids[0], ids[1]);
    undo(&store, ids[0]);
    assert_eq!(states(&store, &ids), before);
}
