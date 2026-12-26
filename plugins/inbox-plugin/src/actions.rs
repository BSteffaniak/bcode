//! Acting on items through each item's own source.
//!
//! Permission decisions go to the permission owner and gate answers to the workflow engine.
//! Questions and forms are answered in their session. The inbox checks only that the action applies to the item's kind; the
//! source decides whether the caller may make it.

use bcode_inbox_plugin_models::{
    AttentionAction, AttentionItem, AttentionSource, GateKind, InboxSnapshot,
};
use bcode_workflow_plugin_models::ui::{SignalTarget, TaskTarget, approval_value};
use bcode_workflow_plugin_models::workflow::{RunId, SignalDelivery, SignalKey, TaskId};
use serde_json::Value;

use crate::error::InboxError;
use crate::source::InboxSource;

/// A decision on an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Approve a permission (optionally remembering the decision) or an approval gate.
    Approve {
        /// Remember the decision as policy (permissions only).
        remember: bool,
    },
    /// Deny a permission or an approval gate.
    Deny,
    /// Answer an input gate.
    Answer(Value),
}

impl Decision {
    const fn action(&self) -> AttentionAction {
        match self {
            Self::Approve { remember: false } => AttentionAction::Approve,
            Self::Approve { remember: true } => AttentionAction::ApproveAndRemember,
            Self::Deny => AttentionAction::Deny,
            Self::Answer(_) => AttentionAction::Answer,
        }
    }

    const fn verb(&self) -> &'static str {
        match self {
            Self::Approve { remember: false } => "approve",
            Self::Approve { remember: true } => "approve and remember",
            Self::Deny => "deny",
            Self::Answer(_) => "answer",
        }
    }
}

/// Find the item `query` names.
///
/// A query matches an item's exact id, its source id (a permission or exchange id as
/// `bcode permission list` and `bcode interaction list` show them), or a unique prefix of its
/// id. Ambiguous queries fail rather than pick one.
///
/// # Errors
///
/// * [`InboxError`] when the query is blank, or nothing or more than one item matches.
pub fn find_item<'a>(
    snapshot: &'a InboxSnapshot,
    query: &str,
) -> Result<&'a AttentionItem, InboxError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(InboxError::new(
            "no item id given; run `bcode inbox` to list item ids",
        ));
    }
    if let Some(item) = snapshot.items.iter().find(|item| item.id == query) {
        return Ok(item);
    }
    let by_source: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| {
            !matches!(item.source, AttentionSource::WorkflowGate { .. })
                && item.source_id() == query
        })
        .collect();
    if let [item] = by_source.as_slice() {
        return Ok(item);
    }
    let by_prefix: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| item.id.starts_with(query))
        .collect();
    match by_prefix.as_slice() {
        [item] => Ok(item),
        [] => Err(InboxError::new(format!(
            "nothing waiting matches `{query}`; it may have been resolved already. Run \
             `bcode inbox` to see what is still waiting"
        ))),
        matches => Err(InboxError::new(format!(
            "`{query}` matches {} items ({}); give the full id",
            matches.len(),
            matches
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Make `decision` on `item` through the item's source. Returns a confirmation to show.
///
/// # Errors
///
/// * [`InboxError`] when the decision does not apply to the item, the source cannot be reached
///   or rejects it, or the item was resolved elsewhere first. Messages say what to do instead,
///   except that a failed permission request only reports its cause.
pub async fn decide(
    source: &dyn InboxSource,
    item: &AttentionItem,
    decision: Decision,
) -> Result<String, InboxError> {
    if !item.allows(decision.action()) {
        return Err(not_applicable(item, &decision));
    }
    match (&item.source, decision) {
        (AttentionSource::Permission { permission_id, .. }, decision) => {
            let (approved, remember) = match decision {
                Decision::Approve { remember } => (true, remember),
                Decision::Deny => (false, false),
                Decision::Answer(_) => return Err(not_applicable(item, &decision)),
            };
            let resolved = source
                .resolve_permission(permission_id, approved, remember)
                .await
                .map_err(|error| {
                    InboxError::new(format!("could not resolve {}: {error}", item.id))
                })?;
            if !resolved {
                return Err(resolved_elsewhere(item));
            }
            Ok(format!(
                "{} {}{}",
                if approved { "Approved" } else { "Denied" },
                item.summary,
                if remember { " (remembered)" } else { "" }
            ))
        }
        (
            AttentionSource::WorkflowGate {
                run_id,
                task_id,
                signal,
                key,
                ..
            },
            decision,
        ) => {
            let (value, verb) = match decision {
                Decision::Approve { .. } => (approval_value(true), "Approved"),
                Decision::Deny => (approval_value(false), "Denied"),
                Decision::Answer(value) => (value, "Answered"),
            };
            let target = SignalTarget {
                run: RunId::new(run_id.clone()),
                task: TaskTarget::Task(TaskId(*task_id)),
                key: SignalKey::new(signal.clone(), key.clone()),
            };
            let delivery = source.signal(target, value).await.map_err(|error| {
                InboxError::new(format!(
                    "could not signal {} ({error}); open the run with `bcode workflows {run_id}`",
                    item.id
                ))
            })?;
            match delivery {
                SignalDelivery::Delivered => Ok(format!("{verb} {}", item.summary)),
                SignalDelivery::Duplicate | SignalDelivery::Closed | SignalDelivery::NotFound => {
                    Err(resolved_elsewhere(item))
                }
                SignalDelivery::Invalid => Err(InboxError::new(format!(
                    "the workflow rejected that value for {}: it does not match the gate's \
                     schema. Check the schema with `bcode inbox show {}` and pass a matching \
                     value with `--json`, or answer in the run with `bcode workflows {run_id}`",
                    item.id, item.id
                ))),
            }
        }
        (AttentionSource::Question { .. }, decision) => Err(not_applicable(item, &decision)),
    }
}

fn resolved_elsewhere(item: &AttentionItem) -> InboxError {
    InboxError::new(format!(
        "{} is no longer waiting (it was resolved or closed elsewhere). Run `bcode inbox` to \
         see what is still waiting",
        item.id
    ))
}

fn not_applicable(item: &AttentionItem, decision: &Decision) -> InboxError {
    let hint = match &item.source {
        AttentionSource::Question { exchange_id, .. } => format!(
            "questions are answered in their session: run `bcode inbox open {}`, or respond \
             with `bcode interaction respond {exchange_id} --payload <file>`",
            item.id
        ),
        AttentionSource::Permission { .. } => match decision {
            Decision::Approve { remember: true } => format!(
                "this request's policy offers nothing to remember; approve it once with \
                 `bcode inbox approve {}`",
                item.id
            ),
            _ => format!(
                "permissions are approved or denied: `bcode inbox approve {}` or `bcode inbox \
                 deny {}`",
                item.id, item.id
            ),
        },
        AttentionSource::WorkflowGate { gate, .. } => match gate {
            GateKind::Approval => format!(
                "this gate asks for approval: `bcode inbox approve {}` or `bcode inbox deny {}`",
                item.id, item.id
            ),
            GateKind::Input => format!(
                "this gate asks for a value: `bcode inbox answer {} <text>` or `bcode inbox \
                 answer {} --json <value>`",
                item.id, item.id
            ),
        },
    };
    InboxError::new(format!("cannot {} {}: {hint}", decision.verb(), item.id))
}

#[cfg(test)]
#[path = "actions_tests.rs"]
mod tests;
