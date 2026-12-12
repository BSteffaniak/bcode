//! Resolving handles: a child's outcome, or a join's decision over its members.
//!
//! A join that decides on a subset of its members (the winner of `any`, the failure `all`
//! reports) records the decision as a memo, so a rerun that sees more members settled still
//! decides the same way.

use bcode_workflow_models::{JoinPolicy, TaskOutcome};
use serde_json::{Value, json};

use super::record::Target;
use super::{ChildTarget, Entry, JOIN_MEMO, Join, ScriptCallError, State};
use crate::hash::content_hash;

/// A handle's state for this execution.
pub enum Resolution {
    /// Settled.
    Done(Result<Value, ScriptCallError>),
    /// Needs children that have not finished.
    Pending {
        /// The unfinished children it needs.
        targets: Vec<Target>,
        /// How a wait on them should end.
        policy: JoinPolicy,
        /// Whether every pending member is a direct child, so `policy` is exact rather than a
        /// reason to rerun as soon as any of them ends.
        direct: bool,
    },
}

fn aborted(key: &str) -> Resolution {
    Resolution::Done(Err(ScriptCallError::from_outcome(
        key,
        &TaskOutcome::Aborted {
            reason: Some("another wf.any member won".into()),
        },
    )))
}

/// Resolve the handle at `index`.
pub fn resolve(state: &mut State, index: usize) -> Resolution {
    match state.entries[index].clone() {
        Entry::Value(value) => Resolution::Done(Ok(value)),
        Entry::Child { key, target } => match target {
            ChildTarget::Skipped => aborted(&key),
            ChildTarget::Target(Target::New(spawned)) => {
                if state.execution.spawned[spawned].skipped {
                    return aborted(&key);
                }
                Resolution::Pending {
                    targets: vec![Target::New(spawned)],
                    policy: JoinPolicy::AllSettled,
                    direct: true,
                }
            }
            ChildTarget::Target(Target::Task(task)) => {
                match state.snapshot.children.get(&task).cloned().flatten() {
                    Some(TaskOutcome::Completed { result }) => Resolution::Done(Ok(result)),
                    Some(outcome) => {
                        Resolution::Done(Err(ScriptCallError::from_outcome(&key, &outcome)))
                    }
                    None if state.execution.aborts.contains(&task) => aborted(&key),
                    None => Resolution::Pending {
                        targets: vec![Target::Task(task)],
                        policy: JoinPolicy::AllSettled,
                        direct: true,
                    },
                }
            }
        },
        Entry::Join { join, members, key } => {
            let resolved: Vec<Resolution> = members
                .iter()
                .map(|member| resolve(state, *member))
                .collect();
            let direct_members = members.iter().all(|member| {
                matches!(
                    state.entries[*member],
                    Entry::Child { .. } | Entry::Value(_)
                )
            });
            let mut group = Group {
                memo: format!("{JOIN_MEMO}{}", content_hash(&Value::String(key.clone()))),
                decided: None,
                resolved,
                direct_members,
                key,
            };
            group.decided = state
                .snapshot
                .memos
                .get(&group.memo)
                .and_then(Value::as_u64)
                .and_then(|index| usize::try_from(index).ok())
                .filter(|index| *index < group.resolved.len());
            match join {
                Join::All => all(state, group),
                Join::AllSettled => all_settled(group),
                Join::Any => any(state, group),
            }
        }
    }
}

/// A join's members, resolved.
struct Group {
    key: String,
    memo: String,
    decided: Option<usize>,
    resolved: Vec<Resolution>,
    direct_members: bool,
}

impl Group {
    /// The unfinished children the pending members need.
    fn pending(&self) -> (Vec<Target>, bool) {
        let mut targets = Vec::new();
        let mut direct = self.direct_members;
        for resolution in &self.resolved {
            if let Resolution::Pending {
                targets: inner,
                direct: inner_direct,
                ..
            } = resolution
            {
                targets.extend(inner.iter().copied());
                direct &= *inner_direct;
            }
        }
        (targets, direct)
    }

    fn wait(&self, join: Join) -> Resolution {
        let (targets, direct) = self.pending();
        Resolution::Pending {
            targets,
            policy: join.policy(),
            direct,
        }
    }

    fn settled(&self) -> bool {
        !self
            .resolved
            .iter()
            .any(|resolution| matches!(resolution, Resolution::Pending { .. }))
    }
}

/// Abort pending targets: committed children are aborted, new ones never created.
fn abort(state: &mut State, targets: &[Target]) {
    for target in targets {
        match target {
            Target::Task(task) => {
                state.execution.aborts.insert(*task);
            }
            Target::New(index) => state.execution.spawned[*index].skipped = true,
        }
    }
}

/// `wf.all`: every value, or the first failure, which aborts the members still running.
fn all(state: &mut State, group: Group) -> Resolution {
    let failed: Vec<(usize, &ScriptCallError)> = group
        .resolved
        .iter()
        .enumerate()
        .filter_map(|(position, resolution)| match resolution {
            Resolution::Done(Err(error)) => Some((position, error)),
            _ => None,
        })
        .collect();
    if failed.is_empty() {
        if !group.settled() {
            return group.wait(Join::All);
        }
        return Resolution::Done(Ok(Value::Array(
            group
                .resolved
                .into_iter()
                .map(|resolution| match resolution {
                    Resolution::Done(Ok(value)) => value,
                    _ => Value::Null,
                })
                .collect(),
        )));
    }
    // A failure the join caused (an aborted sibling) is reported only when nothing else failed.
    let chosen = group
        .decided
        .filter(|index| failed.iter().any(|(position, _)| position == index))
        .or_else(|| {
            failed
                .iter()
                .find(|(_, error)| error.code != "aborted")
                .or_else(|| failed.first())
                .map(|(position, _)| *position)
        })
        .unwrap_or_default();
    let error = failed
        .iter()
        .find(|(position, _)| *position == chosen)
        .map_or_else(
            || ScriptCallError::new("failed", group.key.clone()),
            |(_, error)| (*error).clone(),
        );
    let (running, _) = group.pending();
    abort(state, &running);
    state.execution.memos.push((group.memo, json!(chosen)));
    Resolution::Done(Err(error))
}

/// `wf.allSettled`: every outcome once all have settled.
fn all_settled(group: Group) -> Resolution {
    if !group.settled() {
        return group.wait(Join::AllSettled);
    }
    Resolution::Done(Ok(Value::Array(
        group
            .resolved
            .into_iter()
            .map(|resolution| match resolution {
                Resolution::Done(Ok(value)) => json!({ "status": "completed", "value": value }),
                Resolution::Done(Err(error)) => json!({
                    "status": error.status.clone().unwrap_or_else(|| "failed".into()),
                    "error": error.to_value(),
                }),
                Resolution::Pending { .. } => Value::Null,
            })
            .collect(),
    )))
}

/// `wf.any`: the first value, which aborts the members still running, or a failure once all
/// have failed.
fn any(state: &mut State, group: Group) -> Resolution {
    let completed = |index: &usize| matches!(group.resolved[*index], Resolution::Done(Ok(_)));
    let winner = group.decided.filter(completed).or_else(|| {
        group
            .resolved
            .iter()
            .position(|resolution| matches!(resolution, Resolution::Done(Ok(_))))
    });
    if let Some(winner) = winner {
        let (running, _) = group.pending();
        abort(state, &running);
        state.execution.memos.push((group.memo, json!(winner)));
        return match group.resolved.into_iter().nth(winner) {
            Some(Resolution::Done(Ok(value))) => Resolution::Done(Ok(value)),
            _ => Resolution::Done(Ok(Value::Null)),
        };
    }
    if !group.settled() {
        return group.wait(Join::Any);
    }
    let errors: Vec<Value> = group
        .resolved
        .iter()
        .filter_map(|resolution| match resolution {
            Resolution::Done(Err(error)) => Some(error.to_value()),
            _ => None,
        })
        .collect();
    let mut error = ScriptCallError::new(
        "no_child_completed",
        format!("no member of {} completed", group.key),
    );
    error.detail = Some(Value::Array(errors));
    Resolution::Done(Err(error))
}
