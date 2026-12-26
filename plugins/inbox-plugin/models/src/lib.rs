#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Attention items: what in the daemon is waiting on a person, and the inbox service contract.
//!
//! The inbox plugin (`bcode.inbox`) aggregates three existing daemon-wide sources into one
//! typed list of [`AttentionItem`]s:
//!
//! * pending permission checkpoints ([`AttentionKind::Permission`]);
//! * pending tool exchanges such as questions and forms ([`AttentionKind::Question`]);
//! * open workflow gates ([`AttentionKind::WorkflowGate`]).
//!
//! Items are observations, not reservations: an item may be resolved elsewhere before an action
//! on it arrives. Every action is resolved through the item's own source (the permission owner,
//! the exchange's session, the workflow engine); the inbox grants no authority of its own.
//!
//! # Service
//!
//! The plugin serves `inbox/v1` ([`contract`], declared in `bpdl/inbox.bpdl`) with one
//! operation, `summary`: a [`SummaryRequest`] answered with an [`InboxSummary`] (counts by kind
//! and the first few items in inbox order). It is meant for cheap indicators such as a status
//! line. When the operation fails, the error carries one of the codes in [`error`]; a request
//! outside the contract is refused before that, with `invalid_request`.
//!
//! # Compatibility
//!
//! [`InboxSnapshot`] and [`InboxSummary`] carry [`INBOX_CONTRACT_VERSION`]. Fields may be added
//! with defaults within a version; removing or changing the meaning of a field, or an enum
//! variant, bumps the version. Consumers reject versions they do not know.

mod items;

use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use items::{MAX_SUMMARY_CHARS, clip_summary, one_line};

/// The inbox contract generated from `bpdl/inbox.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/inbox.rs"));
}

/// Interface identity, operations and endpoints of `inbox/v1`.
pub use bpdl::inbox as contract;
pub use bpdl::inbox::{
    AttentionAction, AttentionCounts, AttentionGroup, AttentionItemBrief, AttentionKind,
    AttentionRelation, InboxSummary, SummaryRequest, WorkflowContext,
};

/// The inbox plugin's identity.
pub const INBOX_PLUGIN_ID: &str = "bcode.inbox";

/// The inbox TUI surface kind.
pub const INBOX_SURFACE_KIND: &str = "inbox";

/// Version of [`InboxSnapshot`], [`InboxSummary`] and the types they contain.
pub const INBOX_CONTRACT_VERSION: u32 = 1;

/// Items a summary lists when the request does not say.
pub const DEFAULT_SUMMARY_ITEMS: u32 = 3;

/// Most items a summary lists.
pub const MAX_SUMMARY_ITEMS: u32 = 16;

/// Most sessions [`AttentionCounts::by_session`] counts; further sessions are left out (their
/// items still count in the totals).
pub const MAX_COUNTED_SESSIONS: usize = 64;

/// The command id `/inbox` (and the palette's "Inbox: Open") runs; frontends may dispatch it
/// to open the inbox surface directly.
pub const INBOX_OPEN_COMMAND: &str = "inbox.open";

/// Error codes of the `summary` operation.
pub mod error {
    /// The daemon's pending state could not be read.
    pub const UNAVAILABLE: &str = "unavailable";
    /// The response could not be produced.
    pub const FAILED: &str = "failed";
}

impl AttentionKind {
    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::WorkflowGate => "workflow_gate",
        }
    }

    /// Short human label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::WorkflowGate => "workflow gate",
        }
    }
}

impl AttentionRelation {
    /// Short human description.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::CurrentSession => "this session",
            Self::RoutedToCurrentSession => "routed to this session",
            Self::ChildSession => "a child session",
            Self::CurrentSessionWorkflow => "a workflow started here",
        }
    }
}

impl AttentionAction {
    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::ApproveAndRemember => "approve_and_remember",
            Self::Deny => "deny",
            Self::Answer => "answer",
            Self::OpenSession => "open_session",
            Self::OpenRun => "open_run",
            Self::RespondInSession => "respond_in_session",
        }
    }
}

/// What a workflow gate asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    /// A yes or no answer.
    Approval,
    /// A value matching the gate's schema.
    Input,
}

/// The source record an item was built from, with what resolving it needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionSource {
    /// A pending permission checkpoint.
    Permission {
        /// The checkpoint, as `bcode permission list` shows it.
        permission_id: String,
        /// The tool call asking; empty when something other than a tool call asks.
        tool_call_id: String,
        /// The tool asking.
        tool_name: String,
        /// The agent profile of the request.
        agent_id: String,
        /// Whether [`AttentionAction::ApproveAndRemember`] applies.
        ///
        /// When `false`, the permission owner may still offer the scoped choices of
        /// [`remember_options`](bcode_session_models::PermissionSummary::remember_options).
        can_remember: bool,
    },
    /// A pending tool exchange (a question or form).
    Question {
        /// The exchange, as `bcode interaction list` shows it.
        exchange_id: String,
        /// The plugin or tool that owns the exchange's schema.
        producer_id: String,
        /// The producer-owned schema.
        schema: String,
        /// The schema's version.
        schema_version: u32,
    },
    /// An open workflow gate.
    WorkflowGate {
        /// The run.
        run_id: String,
        /// The waiting task.
        task_id: u64,
        /// The signal's name.
        signal: String,
        /// The key of the wait.
        key: String,
        /// What the gate asks for.
        gate: GateKind,
        /// JSON schema of the value, when the gate declares one, whatever its [`GateKind`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema: Option<Value>,
    },
}

/// One thing waiting on a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionItem {
    /// Stable identity: `perm:<permission id>`, `ask:<exchange id>` or
    /// `gate:<run>:<task>:<signal>/<key>`.
    pub id: String,
    /// What it waits for.
    pub kind: AttentionKind,
    /// Where it sorts.
    pub group: AttentionGroup,
    /// Why it is related to the viewing session, for [`AttentionGroup::Mine`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<AttentionRelation>,
    /// The session the request comes from, when one does. For a workflow gate, the session that
    /// started the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// That session's display title, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    /// The workflow the item belongs to, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowContext>,
    /// One line describing the request, such as a tool name and a short argument summary.
    pub summary: String,
    /// The full request, such as the complete tool arguments.
    pub detail: String,
    /// When the wait began, in milliseconds since the Unix epoch, when the source records it.
    /// Workflow gates report their run's start; permissions and questions do not record one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    /// What can be done with the item.
    pub actions: Vec<AttentionAction>,
    /// The source record.
    pub source: AttentionSource,
}

impl AttentionItem {
    /// Whether `action` applies to this item.
    #[must_use]
    pub fn allows(&self, action: AttentionAction) -> bool {
        self.actions.contains(&action)
    }

    /// The item's source identity as its own commands name it: the permission id, the exchange
    /// id, or the run id for a workflow gate.
    #[must_use]
    pub fn source_id(&self) -> &str {
        match &self.source {
            AttentionSource::Permission { permission_id, .. } => permission_id,
            AttentionSource::Question { exchange_id, .. } => exchange_id,
            AttentionSource::WorkflowGate { run_id, .. } => run_id,
        }
    }

    /// The short form of this item for summaries.
    #[must_use]
    pub fn brief(&self) -> AttentionItemBrief {
        AttentionItemBrief {
            id: self.id.clone(),
            kind: self.kind,
            group: self.group,
            relation: self.relation,
            summary: self.summary.clone(),
            session_id: self.session_id.map(Into::into),
            session_name: self.session_name.clone(),
            workflow: self.workflow.clone(),
            since_ms: self.since_ms,
            actions: self.actions.clone(),
        }
    }
}

/// The identity of a permission item.
#[must_use]
pub fn permission_item_id(permission_id: &str) -> String {
    format!("perm:{permission_id}")
}

/// The identity of a question item.
#[must_use]
pub fn question_item_id(exchange_id: &str) -> String {
    format!("ask:{exchange_id}")
}

/// The identity of a workflow gate item.
#[must_use]
pub fn gate_item_id(run_id: &str, task_id: u64, signal: &str, key: &str) -> String {
    format!("gate:{run_id}:{task_id}:{signal}/{key}")
}

/// Everything pending in the daemon, in inbox order: items related to the viewing session
/// first, then everything else; oldest first within each group where the source records a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxSnapshot {
    /// [`INBOX_CONTRACT_VERSION`].
    pub version: u32,
    /// The session items were related to, when one was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_session_id: Option<SessionId>,
    /// The items, in inbox order.
    pub items: Vec<AttentionItem>,
    /// Sources that could not be read completely, such as workflows when the workflow plugin is
    /// disabled, and read limits that left out workflow runs or session names and relations. The
    /// items listed are still everything the other sources reported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

impl InboxSnapshot {
    /// Counts of the snapshot's items.
    #[must_use]
    pub fn counts(&self) -> AttentionCounts {
        let mut counts = AttentionCounts::default();
        for item in &self.items {
            counts.total += 1;
            if item.group == AttentionGroup::Mine {
                counts.mine += 1;
            }
            *counts
                .by_kind
                .entry(item.kind.as_str().to_owned())
                .or_default() += 1;
            if let Some(session_id) = item.session_id.map(switchy_uuid::Uuid::from)
                && (counts.by_session.len() < MAX_COUNTED_SESSIONS
                    || counts.by_session.contains_key(&session_id))
            {
                *counts.by_session.entry(session_id).or_default() += 1;
            }
        }
        counts
    }

    /// The snapshot as a summary listing its first `limit` items (at most
    /// [`MAX_SUMMARY_ITEMS`]).
    #[must_use]
    pub fn summary(&self, limit: u32) -> InboxSummary {
        let limit = usize::try_from(limit.min(MAX_SUMMARY_ITEMS)).unwrap_or(usize::MAX);
        InboxSummary {
            version: INBOX_CONTRACT_VERSION,
            viewer_session_id: self.viewer_session_id.map(Into::into),
            counts: self.counts(),
            items: self
                .items
                .iter()
                .take(limit)
                .map(AttentionItem::brief)
                .collect(),
            diagnostics: self.diagnostics.clone(),
        }
    }
}

impl AttentionCounts {
    /// Items of `kind`.
    #[must_use]
    pub fn of(&self, kind: AttentionKind) -> u32 {
        self.by_kind.get(kind.as_str()).copied().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, kind: AttentionKind, group: AttentionGroup) -> AttentionItem {
        AttentionItem {
            id: id.into(),
            kind,
            group,
            relation: None,
            session_id: None,
            session_name: None,
            workflow: None,
            summary: format!("summary {id}"),
            detail: String::new(),
            since_ms: None,
            actions: vec![AttentionAction::Approve],
            source: AttentionSource::Permission {
                permission_id: id.into(),
                tool_call_id: String::new(),
                tool_name: "shell".into(),
                agent_id: "build".into(),
                can_remember: false,
            },
        }
    }

    #[test]
    fn summary_counts_kinds_and_lists_items_in_inbox_order() {
        let snapshot = InboxSnapshot {
            version: INBOX_CONTRACT_VERSION,
            viewer_session_id: None,
            items: vec![
                item("a", AttentionKind::Permission, AttentionGroup::Mine),
                item("b", AttentionKind::WorkflowGate, AttentionGroup::Other),
                item("c", AttentionKind::Permission, AttentionGroup::Other),
            ],
            diagnostics: vec!["workflows unavailable".into()],
        };
        let summary = snapshot.summary(2);
        assert_eq!(summary.counts.total, 3);
        assert_eq!(summary.counts.mine, 1);
        assert_eq!(summary.counts.of(AttentionKind::Permission), 2);
        assert_eq!(summary.counts.of(AttentionKind::WorkflowGate), 1);
        assert_eq!(summary.counts.of(AttentionKind::Question), 0);
        assert_eq!(
            summary
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(summary.diagnostics, ["workflows unavailable"]);
    }

    #[test]
    fn summary_counts_items_by_source_session_and_keeps_context_in_briefs() {
        let session = |n: u128| format!("{n:032x}").parse::<SessionId>().unwrap();
        let mut items = vec![
            item("a", AttentionKind::Permission, AttentionGroup::Mine),
            item("b", AttentionKind::Question, AttentionGroup::Other),
            item("c", AttentionKind::Permission, AttentionGroup::Other),
        ];
        items[0].session_id = Some(session(1));
        items[1].session_id = Some(session(1));
        items[2].workflow = Some(WorkflowContext {
            run_id: "run".into(),
            definition: None,
            task_id: Some(1),
            step_key: Some("build".into()),
            run_session_id: None,
        });
        let summary = InboxSnapshot {
            version: INBOX_CONTRACT_VERSION,
            viewer_session_id: None,
            items,
            diagnostics: Vec::new(),
        }
        .summary(MAX_SUMMARY_ITEMS);
        assert_eq!(
            summary.counts.by_session,
            std::collections::BTreeMap::from([(session(1).into(), 2)]),
            "items without a session are not counted per session"
        );
        assert_eq!(summary.items[2].workflow.as_ref().unwrap().run_id, "run");
        assert_eq!(summary.items[0].actions, [AttentionAction::Approve]);

        let many = InboxSnapshot {
            version: INBOX_CONTRACT_VERSION,
            viewer_session_id: None,
            items: (0..100u128)
                .map(|n| {
                    let mut item = item(
                        &n.to_string(),
                        AttentionKind::Question,
                        AttentionGroup::Other,
                    );
                    item.session_id = Some(session(n));
                    item
                })
                .collect(),
            diagnostics: Vec::new(),
        };
        assert_eq!(many.counts().by_session.len(), MAX_COUNTED_SESSIONS);
        assert_eq!(many.counts().total, 100);
    }

    #[test]
    fn summary_limit_is_capped() {
        let snapshot = InboxSnapshot {
            version: INBOX_CONTRACT_VERSION,
            viewer_session_id: None,
            items: (0..40)
                .map(|index| {
                    item(
                        &index.to_string(),
                        AttentionKind::Question,
                        AttentionGroup::Other,
                    )
                })
                .collect(),
            diagnostics: Vec::new(),
        };
        assert_eq!(
            snapshot.summary(u32::MAX).items.len(),
            MAX_SUMMARY_ITEMS as usize
        );
    }

    #[test]
    fn summary_wire_shape_is_stable() {
        let summary = InboxSnapshot {
            version: INBOX_CONTRACT_VERSION,
            viewer_session_id: None,
            items: vec![item("p", AttentionKind::Permission, AttentionGroup::Mine)],
            diagnostics: Vec::new(),
        }
        .summary(DEFAULT_SUMMARY_ITEMS);
        assert_eq!(
            serde_json::to_value(&summary).unwrap(),
            serde_json::json!({
                "version": 1,
                "counts": {
                    "total": 1,
                    "mine": 1,
                    "by_kind": { "permission": 1 },
                    "by_session": {},
                },
                "items": [{
                    "id": "p",
                    "kind": "permission",
                    "group": "mine",
                    "summary": "summary p",
                    "actions": ["approve"],
                }],
                "diagnostics": [],
            })
        );
    }
}
