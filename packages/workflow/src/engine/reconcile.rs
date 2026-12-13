//! The scheduler's reconcile pass over one run's committed records.
//!
//! The pass derives, from committed state alone, every transition the scheduler owns:
//!
//! * abort requests, the wall-time limit and passed step timeouts mark tasks;
//! * cancellation intent (an abort mark, or a held non-`completed` outcome) cascades abort
//!   marks down the ownership tree, and asks for the abort of the live child runs the task
//!   owns;
//! * a `fail_fast` wait, and a spawned join group ([`JoinGroup`]), marks the rest of its tasks
//!   once one fails; an `any` join group marks the rest once one completes;
//! * a `completing` task becomes terminal once its owned work drained;
//! * parked tasks wake on settled joins, delivered signals and deadlines, and abort-marked
//!   parked tasks wake for their abort handler once their owned work drained.
//!
//! Owned work is the task's live child tasks and the live child runs admitted under it.
//!
//! It is pure: the caller commits what it returns, and then requests the child run aborts it
//! asked for. Everything is derived from committed state, so a crash between passes loses
//! nothing: the next pass, by this engine or the run's next owner, asks again.

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{
    CommitRecord, DocumentRecord, JoinPolicy, RunId, RunRecord, SignalKey, SignalRecord,
    SignalState, TaskId, TaskOutcome, TaskRecord, TaskState, Timestamp, WakeReason,
};
use serde::{Deserialize, Serialize};

use super::assemble::{Finalized, finalize};

/// Document kind of a [`JoinGroup`].
pub const JOIN_DOCUMENT_KIND: &str = "bcode.join";

/// The join policy of tasks spawned together under a live task, kept as a document scoped to
/// that task so the policy holds across restarts and whoever drives the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinGroup {
    /// How the group settles.
    pub policy: JoinPolicy,
    /// Its tasks.
    pub tasks: Vec<TaskId>,
}

/// A live child run of the run, admitted under one of its tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRun {
    /// The child run.
    pub run: RunId,
    /// The task that owns it.
    pub owner: TaskId,
}

/// What a reconcile pass decided.
#[derive(Debug, Default)]
pub struct Reconciled {
    /// Records to commit, empty when nothing changed.
    pub records: Vec<CommitRecord>,
    /// Cross-run signal deliveries to commit with them.
    pub deliveries: Vec<SignalRecord>,
    /// Every task of the run after the pass.
    pub tasks: BTreeMap<TaskId, TaskRecord>,
    /// The earliest deadline of a sleep that has not woken.
    pub next_wake: Option<Timestamp>,
    /// Live child runs to abort, with the reason, once the records are committed.
    pub run_aborts: BTreeMap<RunId, String>,
    /// Tasks that own a live child run.
    pub run_owners: BTreeSet<TaskId>,
}

/// Inputs of a reconcile pass.
#[derive(Clone)]
pub struct Input<'a> {
    pub run: &'a RunRecord,
    pub now: Timestamp,
    pub tasks: Vec<TaskRecord>,
    /// Signal states of sleeping tasks.
    pub signals: BTreeMap<TaskId, Vec<SignalRecord>>,
    pub documents: Vec<DocumentRecord>,
    /// Abort requests: the task (the root when absent) and the reason.
    pub aborts: Vec<(Option<TaskId>, Option<String>)>,
    /// The run's live child runs.
    pub child_runs: Vec<ChildRun>,
}

struct Pass<'a> {
    run: &'a RunRecord,
    now: Timestamp,
    tasks: BTreeMap<TaskId, TaskRecord>,
    revisions: BTreeMap<TaskId, u64>,
    changed: BTreeSet<TaskId>,
    children: BTreeMap<TaskId, Vec<TaskId>>,
    child_runs: BTreeMap<TaskId, Vec<RunId>>,
    run_aborts: BTreeMap<RunId, String>,
    signals: BTreeMap<(TaskId, SignalKey), SignalRecord>,
    signal_writes: BTreeMap<(TaskId, SignalKey), SignalRecord>,
    documents: Vec<DocumentRecord>,
    finalized: Finalized,
}

impl Pass<'_> {
    fn live(&self, id: TaskId) -> bool {
        self.tasks.get(&id).is_some_and(TaskRecord::is_live)
    }

    fn children_live(&self, id: TaskId) -> bool {
        self.child_runs.contains_key(&id)
            || self
                .children
                .get(&id)
                .is_some_and(|children| children.iter().any(|child| self.live(*child)))
    }

    /// Ask for the abort of every live child run `owner` owns.
    fn abort_runs(&mut self, owner: TaskId, reason: &str) {
        for run in self.child_runs.get(&owner).cloned().unwrap_or_default() {
            self.run_aborts
                .entry(run)
                .or_insert_with(|| reason.to_owned());
        }
    }

    fn has_intent(&self, id: TaskId) -> bool {
        self.tasks.get(&id).is_some_and(|task| {
            task.is_live()
                && (task.abort_requested
                    || matches!(&task.state, TaskState::Completing { outcome } if !outcome.is_completed()))
        })
    }

    fn mark(&mut self, id: TaskId, reason: Option<String>) -> bool {
        let Some(task) = self.tasks.get_mut(&id) else {
            return false;
        };
        if !task.is_live() || task.abort_requested {
            return false;
        }
        task.abort_requested = true;
        task.abort_reason = reason;
        self.changed.insert(id);
        true
    }

    /// Mark parked and pending tasks whose timeout passed. Running tasks are timed out by
    /// their invocation.
    fn timeouts(&mut self) {
        let expired: Vec<TaskId> = self
            .tasks
            .values()
            .filter(|task| {
                !task.timed_out
                    && matches!(
                        task.state,
                        TaskState::Pending { .. }
                            | TaskState::Waiting { .. }
                            | TaskState::Sleeping { .. }
                    )
                    && task.deadline().is_some_and(|deadline| deadline <= self.now)
            })
            .map(|task| task.id)
            .collect();
        for id in expired {
            if let Some(task) = self.tasks.get_mut(&id) {
                task.timed_out = true;
                self.changed.insert(id);
            }
            self.mark(id, Some("timeout".into()));
        }
    }

    fn set_state(&mut self, id: TaskId, state: TaskState) {
        if let Some(task) = self.tasks.get_mut(&id) {
            task.state = state;
            self.changed.insert(id);
        }
    }

    fn cascade(&mut self) -> bool {
        let mut progressed = false;
        let owners: Vec<TaskId> = self.tasks.keys().copied().collect();
        for owner in owners {
            if !self.has_intent(owner) {
                continue;
            }
            for child in self.children.get(&owner).cloned().unwrap_or_default() {
                progressed |= self.mark(child, Some("owner cancelled".into()));
            }
            self.abort_runs(owner, "owner cancelled");
        }
        // A child run whose owner already ended has no one left to wait for it.
        let ended: Vec<TaskId> = self
            .child_runs
            .keys()
            .copied()
            .filter(|owner| !self.live(*owner))
            .collect();
        for owner in ended {
            self.abort_runs(owner, "owner ended");
        }
        progressed
    }

    /// Settle spawned join groups: a failed member of a `fail_fast` group, or a completed
    /// member of an `any` group, marks the rest.
    fn join_groups(&mut self) -> bool {
        let groups: Vec<JoinGroup> = self
            .documents
            .iter()
            .filter(|document| document.kind == JOIN_DOCUMENT_KIND && !document.retired)
            .filter_map(|document| serde_json::from_value(document.value.clone()).ok())
            .collect();
        let mut progressed = false;
        for group in groups {
            let outcomes: Vec<&TaskOutcome> = group
                .tasks
                .iter()
                .filter_map(|id| self.tasks.get(id).and_then(|task| task.state.outcome()))
                .collect();
            let reason = match group.policy {
                JoinPolicy::AllSettled => None,
                JoinPolicy::FailFast => outcomes
                    .iter()
                    .any(|outcome| !outcome.is_completed())
                    .then_some("sibling failed"),
                JoinPolicy::Any => outcomes
                    .iter()
                    .any(|outcome| outcome.is_completed())
                    .then_some("the any join settled"),
            };
            if let Some(reason) = reason {
                for id in group.tasks {
                    progressed |= self.mark(id, Some(reason.into()));
                }
            }
        }
        progressed
    }

    fn fail_fast(&mut self) -> bool {
        let mut progressed = false;
        let waiting: Vec<(TaskId, Vec<TaskId>)> = self
            .tasks
            .values()
            .filter_map(|task| match &task.state {
                TaskState::Waiting {
                    on,
                    policy: JoinPolicy::FailFast,
                    ..
                } if !task.abort_requested => Some((task.id, on.clone())),
                _ => None,
            })
            .collect();
        for (_, on) in waiting {
            let failed = on.iter().any(|id| {
                self.tasks
                    .get(id)
                    .and_then(|task| task.state.outcome())
                    .is_some_and(|outcome| !outcome.is_completed())
            });
            if failed {
                for id in on {
                    progressed |= self.mark(id, Some("sibling failed".into()));
                }
            }
        }
        progressed
    }

    fn finish_holds(&mut self) -> bool {
        let mut progressed = false;
        let holding: Vec<TaskId> = self
            .tasks
            .values()
            .filter(|task| matches!(task.state, TaskState::Completing { .. }))
            .map(|task| task.id)
            .collect();
        for id in holding {
            if self.children_live(id) {
                continue;
            }
            self.terminate(id, None);
            progressed = true;
        }
        progressed
    }

    /// Make a task terminal with `outcome`, or with its held outcome when `None`.
    fn terminate(&mut self, id: TaskId, outcome: Option<TaskOutcome>) {
        let Some(task) = self.tasks.get_mut(&id) else {
            return;
        };
        let Some(outcome) = outcome.or_else(|| task.state.outcome().cloned()) else {
            return;
        };
        let finalized = finalize(task, outcome, self.now, self.run, &self.documents);
        for record in &finalized.records {
            if let CommitRecord::Document(document) = record
                && let Some(stored) = self
                    .documents
                    .iter_mut()
                    .find(|stored| stored.id == document.id)
            {
                *stored = document.clone();
            }
        }
        self.finalized.records.extend(finalized.records);
        self.finalized.deliveries.extend(finalized.deliveries);
        self.changed.insert(id);
    }

    fn wake(&mut self) -> bool {
        let mut progressed = false;
        let ids: Vec<TaskId> = self.tasks.keys().copied().collect();
        for id in ids {
            let task = &self.tasks[&id];
            let for_abort = task.abort_requested && !task.aborting;
            let woken = match &task.state {
                TaskState::Waiting { checkpoint, .. } | TaskState::Sleeping { checkpoint, .. }
                    if for_abort =>
                {
                    (!self.children_live(id)).then(|| TaskState::Pending {
                        checkpoint: checkpoint.clone(),
                        wake: None,
                    })
                }
                TaskState::Waiting {
                    checkpoint,
                    on,
                    policy,
                } => self.join(checkpoint, on, *policy),
                TaskState::Sleeping {
                    checkpoint,
                    until,
                    signals,
                } => {
                    let (checkpoint, until, signals) =
                        (checkpoint.clone(), *until, signals.clone());
                    self.sleep(id, checkpoint, until, &signals)
                }
                _ => None,
            };
            if let Some(state) = woken {
                self.set_state(id, state);
                progressed = true;
            }
        }
        progressed
    }

    fn join(
        &self,
        checkpoint: &serde_json::Value,
        on: &[TaskId],
        policy: JoinPolicy,
    ) -> Option<TaskState> {
        let ended: Vec<TaskId> = on.iter().copied().filter(|id| !self.live(*id)).collect();
        let settled = match policy {
            JoinPolicy::Any => on.is_empty() || !ended.is_empty(),
            JoinPolicy::AllSettled | JoinPolicy::FailFast => ended.len() == on.len(),
        };
        settled.then(|| TaskState::Pending {
            checkpoint: checkpoint.clone(),
            wake: Some(WakeReason::Tasks { ended }),
        })
    }

    fn sleep(
        &mut self,
        id: TaskId,
        checkpoint: serde_json::Value,
        until: Option<Timestamp>,
        signals: &[SignalKey],
    ) -> Option<TaskState> {
        for key in signals {
            let slot = (id, key.clone());
            let Some(signal) = self
                .signal_writes
                .get(&slot)
                .or_else(|| self.signals.get(&slot))
                .cloned()
            else {
                continue;
            };
            if signal.state == SignalState::Delivered {
                self.signal_writes.insert(
                    slot,
                    SignalRecord {
                        state: SignalState::Consumed,
                        revision: signal.revision + 1,
                        ..signal
                    },
                );
                return Some(TaskState::Pending {
                    checkpoint,
                    wake: Some(WakeReason::Signal { key: key.clone() }),
                });
            }
        }
        let until = until?;
        if until > self.now {
            return None;
        }
        for key in signals {
            let slot = (id, key.clone());
            if !self.signals.contains_key(&slot) && !self.signal_writes.contains_key(&slot) {
                self.signal_writes.insert(
                    slot,
                    SignalRecord {
                        run_id: self.run.id.clone(),
                        task_id: id,
                        key: key.clone(),
                        value: None,
                        state: SignalState::Expired,
                        at: self.now,
                        revision: 1,
                    },
                );
            }
        }
        Some(TaskState::Pending {
            checkpoint,
            wake: Some(if signals.is_empty() {
                WakeReason::Time
            } else {
                WakeReason::Expired
            }),
        })
    }
}

/// Run one reconcile pass.
#[must_use]
pub fn reconcile(input: Input<'_>) -> Reconciled {
    let mut children: BTreeMap<TaskId, Vec<TaskId>> = BTreeMap::new();
    for task in &input.tasks {
        if let Some(owner) = task.owner {
            children.entry(owner).or_default().push(task.id);
        }
    }
    let mut child_runs: BTreeMap<TaskId, Vec<RunId>> = BTreeMap::new();
    for child in input.child_runs {
        child_runs.entry(child.owner).or_default().push(child.run);
    }
    let mut pass = Pass {
        run: input.run,
        now: input.now,
        revisions: input
            .tasks
            .iter()
            .map(|task| (task.id, task.revision))
            .collect(),
        tasks: input
            .tasks
            .into_iter()
            .map(|task| (task.id, task))
            .collect(),
        changed: BTreeSet::new(),
        children,
        child_runs,
        run_aborts: BTreeMap::new(),
        signals: input
            .signals
            .into_values()
            .flatten()
            .map(|signal| ((signal.task_id, signal.key.clone()), signal))
            .collect(),
        signal_writes: BTreeMap::new(),
        documents: input.documents,
        finalized: Finalized::default(),
    };
    for (task, reason) in input.aborts {
        pass.mark(task.unwrap_or(input.run.root_task), reason);
    }
    if let Some(limit) = input.run.policy.limits.max_wall_time_ms
        && input.now.since(input.run.created_at) > limit
    {
        pass.mark(input.run.root_task, Some("wall_time_exceeded".into()));
    }
    pass.timeouts();
    let bound = pass.tasks.len() * 4 + 8;
    for _ in 0..bound {
        let progressed = pass.cascade()
            | pass.fail_fast()
            | pass.join_groups()
            | pass.finish_holds()
            | pass.wake();
        if !progressed {
            break;
        }
    }
    let mut records = Vec::new();
    for id in &pass.changed {
        let task = pass.tasks.get_mut(id).expect("changed task exists");
        task.revision = pass.revisions[id] + 1;
        records.push(CommitRecord::Task(Box::new(task.clone())));
    }
    records.extend(pass.signal_writes.into_values().map(CommitRecord::Signal));
    records.extend(pass.finalized.records);
    let next_wake = pass
        .tasks
        .values()
        .filter_map(|task| {
            let sleep = match &task.state {
                TaskState::Sleeping {
                    until: Some(until), ..
                } => Some(*until),
                _ => None,
            };
            let deadline = task
                .deadline()
                .filter(|_| task.is_live() && !task.timed_out);
            match (sleep, deadline) {
                (Some(left), Some(right)) => Some(left.min(right)),
                (left, right) => left.or(right),
            }
        })
        .min();
    Reconciled {
        records,
        deliveries: pass.finalized.deliveries,
        tasks: pass.tasks,
        next_wake,
        run_aborts: pass.run_aborts,
        run_owners: pass.child_runs.into_keys().collect(),
    }
}
