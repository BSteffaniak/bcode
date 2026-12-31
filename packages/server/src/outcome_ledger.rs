//! Durable outcome ledger of a coordinator session.
//!
//! The coordinator records the outcomes the user asked for through `harness.ledger` (the native
//! delegation `ledger` operation) and keeps their states current. The ledger is durable state of
//! the session: each change appends one canonical `outcome_ledger_changed` event holding the
//! whole bounded ledger, and the current ledger is the latest such event, found through the
//! event-type index without replaying history. Queue tasks link items through their
//! `ledger_refs`; linking a task here adds the item to that task in the queue.
//!
//! The host stores and summarizes; it never changes an item's state on its own. Open items keep
//! the session's turn from ending ([`super::open_work`]). Settled-turn reviewers receive
//! [`review_summary`] when they ask for orchestration context.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex as StdMutex};

use bcode_plugin_sdk::settled_turn::OrchestrationReview;
use bcode_session_models::delegation::{MAX_LANE_FACT_ITEMS, NativeLaneFacts};
use bcode_session_models::delegation_queue::DelegationTaskState;
use bcode_session_models::outcome_ledger::{
    LedgerItem, LedgerSummaryItem, MAX_LEDGER_CHILDREN, MAX_LEDGER_EVIDENCE, MAX_LEDGER_ITEMS,
    NativeLedgerChange, NativeLedgerItemView, NativeLedgerRequest, NativeLedgerResponse,
    NativeLedgerSkipped, NativeLedgerTaskLink, OutcomeLedger, OutcomeState,
};
use bcode_session_models::{SessionEventKind, SessionId};

use crate::ServerState;
use crate::native_delegation::{self, Caller, Failure};

/// Canonical event kind holding the ledger.
const LEDGER_EVENT: &str = "outcome_ledger_changed";
/// Most active children counted for a review.
const REVIEW_CHILDREN_BOUND: u32 = 64;

/// Daemon-memory serialization of ledger changes. The ledger itself is durable.
#[derive(Debug, Default)]
pub struct Ledgers {
    locks: StdMutex<BTreeMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
}

impl Ledgers {
    fn lock_for(&self, session: SessionId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(session)
                .or_default(),
        )
    }
}

fn invalid(message: impl Into<String>) -> Failure {
    Failure::new("native_delegation_invalid_request", message)
}

fn damaged() -> Failure {
    Failure::new(
        "native_delegation_ledger_unavailable",
        "the session's outcome ledger could not be read",
    )
}

/// The session's current ledger: the latest ledger event.
pub async fn load(
    state: &ServerState,
    session: SessionId,
) -> Result<Option<OutcomeLedger>, Failure> {
    let event = state
        .sessions
        .latest_event_of_type(session, LEDGER_EVENT)
        .await
        .map_err(|error| native_delegation::session_failure(&error))?;
    let Some(event) = event else {
        return Ok(None);
    };
    let SessionEventKind::OutcomeLedgerChanged { ledger } = event.kind else {
        return Err(damaged());
    };
    ledger.validate().map_err(|_| damaged())?;
    Ok(Some(*ledger))
}

async fn persist(
    state: &ServerState,
    session: SessionId,
    ledger: &OutcomeLedger,
) -> Result<(), Failure> {
    ledger
        .validate()
        .map_err(|message| Failure::new("native_delegation_ledger_full", message))?;
    let event = state
        .sessions
        .append_event(
            session,
            SessionEventKind::OutcomeLedgerChanged {
                ledger: Box::new(ledger.clone()),
            },
        )
        .await
        .map_err(|error| native_delegation::session_failure(&error))?;
    crate::publish_session_event(state, &event).await;
    Ok(())
}

fn item_mut<'a>(ledger: &'a mut OutcomeLedger, id: &str) -> Result<&'a mut LedgerItem, Failure> {
    ledger
        .items
        .iter_mut()
        .find(|item| item.id == id)
        .ok_or_else(|| invalid(format!("no ledger item has the id {id:?}")))
}

/// Apply one change. Returns whether the ledger changed.
fn apply(ledger: &mut OutcomeLedger, change: &NativeLedgerChange) -> Result<bool, Failure> {
    match change {
        NativeLedgerChange::Add {
            id,
            text,
            state,
            reason,
        } => {
            if let Some(existing) = ledger.item(id) {
                // An identical retry finds its item already recorded.
                return if existing.text == *text {
                    Ok(false)
                } else {
                    Err(Failure::new(
                        "native_delegation_conflict",
                        format!("the ledger already has an item {id:?} with other text"),
                    ))
                };
            }
            if ledger.items.len() >= MAX_LEDGER_ITEMS {
                return Err(Failure::new(
                    "native_delegation_ledger_full",
                    format!(
                        "the ledger holds at most {MAX_LEDGER_ITEMS} items; remove items recorded by mistake"
                    ),
                ));
            }
            ledger.items.push(LedgerItem {
                id: id.clone(),
                text: text.clone(),
                state: state.unwrap_or_default(),
                reason: reason.clone(),
                evidence: Vec::new(),
                children: Vec::new(),
                order: ledger.next_order,
            });
            ledger.next_order = ledger.next_order.saturating_add(1);
            Ok(true)
        }
        NativeLedgerChange::Update {
            id,
            state,
            reason,
            evidence,
            text,
        } => {
            let item = item_mut(ledger, id)?;
            let before = item.clone();
            if let Some(state) = state {
                item.state = *state;
                item.reason = (*state == OutcomeState::Blocked)
                    .then(|| reason.clone())
                    .flatten();
            }
            if let Some(text) = text {
                item.text.clone_from(text);
            }
            for entry in evidence {
                if !item.evidence.contains(entry) {
                    item.evidence.push(entry.clone());
                }
            }
            let excess = item.evidence.len().saturating_sub(MAX_LEDGER_EVIDENCE);
            item.evidence.drain(..excess);
            Ok(*item != before)
        }
        NativeLedgerChange::Link { id, children, .. } => {
            let item = item_mut(ledger, id)?;
            let before = item.children.len();
            for child in children {
                if !item.children.contains(child) {
                    item.children.push(*child);
                }
            }
            if item.children.len() > MAX_LEDGER_CHILDREN {
                return Err(invalid(format!(
                    "an item links at most {MAX_LEDGER_CHILDREN} children"
                )));
            }
            Ok(item.children.len() != before)
        }
        NativeLedgerChange::Remove { id } => {
            let before = ledger.items.len();
            ledger.items.retain(|item| item.id != *id);
            Ok(ledger.items.len() != before)
        }
    }
}

/// Every child a link names must be a delegated child of `session`.
async fn verify_children(
    state: &ServerState,
    session: SessionId,
    changes: &[NativeLedgerChange],
) -> Result<(), Failure> {
    for change in changes {
        let NativeLedgerChange::Link { children, .. } = change else {
            continue;
        };
        for child in children {
            let parent = native_delegation::delegation_intent(state, *child)
                .await
                .ok()
                .flatten()
                .map(|(parent, _)| parent);
            if parent != Some(session) {
                return Err(invalid(format!(
                    "{child} is not a delegated child of this session"
                )));
            }
        }
    }
    Ok(())
}

/// `harness.ledger`: apply the changes (all or none) to the calling session's ledger, link the
/// named queue tasks, and return the ledger.
pub async fn ledger(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    input: NativeLedgerRequest,
) -> Result<NativeLedgerResponse, Failure> {
    input.validate().map_err(invalid)?;
    let session = caller.session_id;
    verify_children(state, session, &input.changes).await?;
    let lock = state.outcome_ledgers.lock_for(session);
    let held = lock.lock().await;
    let mut ledger = load(state, session).await?.unwrap_or_default();
    let mut changed = false;
    // Compare the committed states, not intermediate edits in the atomic batch.
    let previous = ledger
        .items
        .iter()
        .filter(|item| item.state == OutcomeState::Blocked)
        .map(|item| (item.id.clone(), (item.order, item.reason.clone())))
        .collect::<BTreeMap<_, _>>();
    for change in &input.changes {
        changed |= apply(&mut ledger, change)?;
    }
    if changed {
        persist(state, session, &ledger).await?;
    }
    let mut skipped = Vec::new();
    for change in &input.changes {
        if let NativeLedgerChange::Link { id, tasks, .. } = change
            && !tasks.is_empty()
            && ledger.item(id).is_some()
        {
            for (task, reason) in
                crate::delegation_queue::link_ledger_item(state, session, id, tasks).await?
            {
                skipped.push(NativeLedgerSkipped {
                    id: id.clone(),
                    task,
                    reason,
                });
            }
        }
    }
    drop(held);
    let mut response = view(state, session, &ledger).await;
    if changed {
        response.verify_blockers = ledger
            .items
            .iter()
            .filter(|item| {
                item.state == OutcomeState::Blocked
                    && previous.get(&item.id).is_none_or(|(order, reason)| {
                        *order != item.order || *reason != item.reason
                    })
            })
            .map(|item| item.id.clone())
            .collect();
    }
    response.skipped = skipped;
    response.delegated_worker = delegated_worker(state, session).await;
    Ok(response)
}

/// Whether `session` is a delegated child without delegated work of its own: no active children
/// and no tasks in its queue. Unreadable state is not reported as a worker.
async fn delegated_worker(state: &ServerState, session: SessionId) -> bool {
    if !matches!(
        native_delegation::delegation_intent(state, session).await,
        Ok(Some(_))
    ) {
        return false;
    }
    let queued = match crate::delegation_queue::load(state, session).await {
        Ok(queue) => queue.is_some_and(|queue| !queue.tasks.is_empty()),
        Err(_) => return false,
    };
    !queued
        && native_delegation::active_children(state, session, session, 1)
            .await
            .is_ok_and(|active| active == 0)
}

/// The ledger as the tools present it, with each item's linked queue tasks.
async fn view(
    state: &ServerState,
    session: SessionId,
    ledger: &OutcomeLedger,
) -> NativeLedgerResponse {
    let queue = crate::delegation_queue::load(state, session)
        .await
        .ok()
        .flatten();
    let items = ledger
        .items
        .iter()
        .map(|item| NativeLedgerItemView {
            id: item.id.clone(),
            text: item.text.clone(),
            state: item.state,
            reason: item.reason.clone(),
            evidence: item.evidence.clone(),
            children: item.children.clone(),
            tasks: queue
                .iter()
                .flat_map(|queue| queue.tasks.iter())
                .filter(|task| task.ledger_refs.contains(&item.id))
                .take(MAX_LEDGER_CHILDREN)
                .map(|task| NativeLedgerTaskLink {
                    task_id: task.task_id,
                    key: task.key.clone(),
                    state: task.state,
                })
                .collect(),
        })
        .collect();
    NativeLedgerResponse {
        items,
        counts: ledger.summary().counts,
        skipped: Vec::new(),
        delegated_worker: false,
        verify_blockers: Vec::new(),
    }
}

/// Most active children counted for lane facts.
const LANE_CHILDREN_BOUND: u32 = 64;

/// Bounded lane facts of `session` for refill cues in wait answers and notifications: active
/// children (not counting `excluding`, a child whose turn just ended), queued tasks, and the
/// actionable ledger items that no active child or open task covers. `None` when the session
/// keeps neither a queue nor a ledger, or when any part cannot be read.
pub async fn lane_facts(
    state: &ServerState,
    session: SessionId,
    excluding: SessionId,
) -> Option<NativeLaneFacts> {
    let ledger = load(state, session).await.ok()?;
    let queue = crate::delegation_queue::load(state, session).await.ok()?;
    if ledger.is_none() && queue.is_none() {
        return None;
    }
    let active =
        native_delegation::active_child_ids(state, session, excluding, LANE_CHILDREN_BOUND)
            .await
            .ok()?;
    let tasks = queue
        .as_ref()
        .map_or(&[][..], |queue| queue.tasks.as_slice());
    // Items a running lane or an open task works on.
    let covered: BTreeSet<&str> = tasks
        .iter()
        .filter(|task| {
            task.state.is_open()
                || (task.state == DelegationTaskState::Started && active.contains(&task.task_id))
        })
        .flat_map(|task| task.ledger_refs.iter().map(String::as_str))
        .collect();
    let actionable = ledger
        .iter()
        .flat_map(|ledger| ledger.items.iter())
        .filter(|item| item.state.is_actionable())
        .collect::<Vec<_>>();
    let uncovered = actionable
        .iter()
        .filter(|item| {
            !covered.contains(item.id.as_str())
                && !item.children.iter().any(|child| active.contains(child))
        })
        .collect::<Vec<_>>();
    let count = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
    Some(NativeLaneFacts {
        running_children: count(active.len()),
        queued_tasks: count(
            tasks
                .iter()
                .filter(|task| task.state == DelegationTaskState::Queued)
                .count(),
        ),
        queue_paused: queue.as_ref().is_some_and(|queue| queue.paused),
        target_concurrency: queue.as_ref().map(|queue| queue.target_concurrency),
        actionable: count(actionable.len()),
        uncovered: count(uncovered.len()),
        uncovered_items: uncovered
            .iter()
            .take(MAX_LANE_FACT_ITEMS)
            .map(|item| LedgerSummaryItem::from(**item))
            .collect(),
    })
}

/// Bounded orchestration state for a settled-turn review: the ledger summary, queued tasks
/// and running children. `None` when any part could not be read, so a reviewer never mistakes
/// unreadable state for idle state.
pub async fn review_summary(
    state: &ServerState,
    session: SessionId,
) -> Option<OrchestrationReview> {
    let ledger = load(state, session).await.ok()?;
    let queue = crate::delegation_queue::load(state, session).await.ok()?;
    let running_children =
        native_delegation::active_children(state, session, session, REVIEW_CHILDREN_BOUND)
            .await
            .ok()?;
    let queued_tasks = queue.as_ref().map_or(0, |queue| {
        queue
            .tasks
            .iter()
            .filter(|task| task.state == DelegationTaskState::Queued)
            .count()
    });
    Some(OrchestrationReview {
        ledger: ledger
            .filter(|ledger| !ledger.items.is_empty())
            .map(|ledger| ledger.summary()),
        queued_tasks: u32::try_from(queued_tasks).unwrap_or(u32::MAX),
        queue_paused: queue.as_ref().is_some_and(|queue| queue.paused),
        running_children,
    })
}
