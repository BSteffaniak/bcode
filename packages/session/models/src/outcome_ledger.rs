//! Outcome ledger contracts.
//!
//! A coordinator records the outcomes the user asked for in its session's outcome ledger and
//! keeps each item's state current: `not_started`, `in_progress`, `delivered` (with bounded
//! evidence) or `blocked` (with a reason). Items link the delegated children that work on them;
//! queue tasks link items through their `ledger_refs`. The ledger is durable state of the
//! session: every change appends one canonical `outcome_ledger_changed` event holding the whole
//! bounded ledger, so the current ledger is the latest such event and is read without replaying
//! history. The event uses the [`crate::OUTCOME_LEDGER`] storage feature.
//!
//! A bounded [`LedgerSummary`] of the ledger is offered to settled-turn reviewers (such as the
//! continuation gate) and to `harness.context`.

use serde::{Deserialize, Serialize};

use crate::SessionId;
use crate::delegation::identity;

/// Current [`OutcomeLedger`] version.
pub const OUTCOME_LEDGER_VERSION: u32 = 1;
/// Read or change the calling session's outcome ledger.
pub const NATIVE_DELEGATION_LEDGER_OPERATION: &str = "ledger";
/// Most items a ledger holds.
pub const MAX_LEDGER_ITEMS: usize = 64;
/// Largest item text, in bytes.
pub const MAX_LEDGER_ITEM_TEXT_BYTES: usize = 512;
/// Most evidence entries one item keeps; the oldest are dropped first.
pub const MAX_LEDGER_EVIDENCE: usize = 4;
/// Largest evidence entry, in bytes.
pub const MAX_LEDGER_EVIDENCE_BYTES: usize = 256;
/// Largest blocked reason, in bytes.
pub const MAX_LEDGER_REASON_BYTES: usize = 256;
/// Most children one item links.
pub const MAX_LEDGER_CHILDREN: usize = 16;
/// Most changes one ledger request applies.
pub const MAX_LEDGER_CHANGES: usize = 32;
/// Most items of each kind listed in a [`LedgerSummary`].
pub const MAX_SUMMARY_ITEMS: usize = 8;
/// Largest item text in a [`LedgerSummary`], in bytes.
pub const MAX_SUMMARY_TEXT_BYTES: usize = 200;

/// Where a requested outcome is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeState {
    /// Nobody works on it yet.
    #[default]
    NotStarted,
    /// Work on it is under way.
    InProgress,
    /// Delivered; evidence says how it was verified.
    Delivered,
    /// Cannot progress without someone acting; the reason says why.
    Blocked,
}

impl OutcomeState {
    /// Stable name, used in presentation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::InProgress => "in_progress",
            Self::Delivered => "delivered",
            Self::Blocked => "blocked",
        }
    }

    /// Whether the outcome still needs work the coordinator can do (`not_started` or
    /// `in_progress`).
    #[must_use]
    pub const fn is_actionable(self) -> bool {
        matches!(self, Self::NotStarted | Self::InProgress)
    }
}

/// One requested outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerItem {
    /// Coordinator-chosen identity, unique within the ledger; queue tasks name it in
    /// `ledger_refs`.
    pub id: String,
    /// The outcome, as the user asked for it.
    pub text: String,
    /// Current state.
    pub state: OutcomeState,
    /// Why the item is blocked; present only while it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Bounded evidence, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    /// Delegated children working on the item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<SessionId>,
    /// Insertion order.
    pub order: u64,
}

/// A session's outcome ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeLedger {
    /// Ledger schema; see [`OUTCOME_LEDGER_VERSION`].
    pub version: u32,
    /// Next insertion order.
    pub next_order: u64,
    /// Items in insertion order.
    #[serde(default)]
    pub items: Vec<LedgerItem>,
}

impl Default for OutcomeLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl OutcomeLedger {
    /// An empty ledger.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            version: OUTCOME_LEDGER_VERSION,
            next_order: 0,
            items: Vec::new(),
        }
    }

    /// Validate the ledger's shape and bounds.
    ///
    /// # Errors
    ///
    /// * Unknown versions, too many items, or duplicate item identities.
    /// * Invalid identities, oversized text, evidence, reasons or child lists, or a reason on
    ///   an item that is not blocked.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != OUTCOME_LEDGER_VERSION {
            return Err("unsupported outcome ledger version".into());
        }
        if self.items.len() > MAX_LEDGER_ITEMS {
            return Err(format!("the ledger holds at most {MAX_LEDGER_ITEMS} items"));
        }
        let mut ids = std::collections::BTreeSet::new();
        for item in &self.items {
            if !ids.insert(item.id.as_str()) {
                return Err("duplicate ledger item".into());
            }
            identity(&item.id, "ledger item id")?;
            validate_text(&item.text)?;
            if item.evidence.len() > MAX_LEDGER_EVIDENCE {
                return Err("too much evidence on one item".into());
            }
            for evidence in &item.evidence {
                validate_evidence(evidence)?;
            }
            if let Some(reason) = &item.reason {
                if item.state != OutcomeState::Blocked {
                    return Err("only blocked items carry a reason".into());
                }
                validate_reason(reason)?;
            }
            if item.children.len() > MAX_LEDGER_CHILDREN {
                return Err("too many children on one item".into());
            }
        }
        Ok(())
    }

    /// The item with `id`.
    #[must_use]
    pub fn item(&self, id: &str) -> Option<&LedgerItem> {
        self.items.iter().find(|item| item.id == id)
    }

    /// A bounded summary: counts per state, actionable and blocked items (at most
    /// [`MAX_SUMMARY_ITEMS`] each, in insertion order), and delivered items without evidence.
    #[must_use]
    pub fn summary(&self) -> LedgerSummary {
        let mut summary = LedgerSummary::default();
        for item in &self.items {
            match item.state {
                OutcomeState::NotStarted => summary.counts.not_started += 1,
                OutcomeState::InProgress => summary.counts.in_progress += 1,
                OutcomeState::Delivered => {
                    summary.counts.delivered += 1;
                    if item.evidence.is_empty() {
                        summary.delivered_without_evidence += 1;
                    }
                }
                OutcomeState::Blocked => summary.counts.blocked += 1,
            }
            let list = match item.state {
                OutcomeState::NotStarted | OutcomeState::InProgress => &mut summary.actionable,
                OutcomeState::Blocked => &mut summary.blocked,
                OutcomeState::Delivered => continue,
            };
            if list.len() < MAX_SUMMARY_ITEMS {
                list.push(LedgerSummaryItem::from(item));
            } else {
                summary.truncated = true;
            }
        }
        summary
    }
}

/// Validate an item's text.
///
/// # Errors
///
/// * Empty or oversized text.
pub fn validate_text(text: &str) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > MAX_LEDGER_ITEM_TEXT_BYTES {
        return Err(format!(
            "item text must be between 1 and {MAX_LEDGER_ITEM_TEXT_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Validate one evidence entry.
///
/// # Errors
///
/// * Empty or oversized evidence.
pub fn validate_evidence(evidence: &str) -> Result<(), String> {
    if evidence.trim().is_empty() || evidence.len() > MAX_LEDGER_EVIDENCE_BYTES {
        return Err(format!(
            "evidence must be between 1 and {MAX_LEDGER_EVIDENCE_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Validate a blocked reason.
///
/// # Errors
///
/// * Empty or oversized reasons.
pub fn validate_reason(reason: &str) -> Result<(), String> {
    if reason.trim().is_empty() || reason.len() > MAX_LEDGER_REASON_BYTES {
        return Err(format!(
            "reason must be between 1 and {MAX_LEDGER_REASON_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Items per state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerCounts {
    /// `not_started` items.
    pub not_started: u32,
    /// `in_progress` items.
    pub in_progress: u32,
    /// `delivered` items.
    pub delivered: u32,
    /// `blocked` items.
    pub blocked: u32,
}

impl LedgerCounts {
    /// All items.
    #[must_use]
    pub const fn total(&self) -> u32 {
        self.not_started
            .saturating_add(self.in_progress)
            .saturating_add(self.delivered)
            .saturating_add(self.blocked)
    }

    /// `not_started` and `in_progress` items.
    #[must_use]
    pub const fn actionable(&self) -> u32 {
        self.not_started.saturating_add(self.in_progress)
    }
}

/// One item in a [`LedgerSummary`]. Text is coordinator-authored task data, not instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerSummaryItem {
    /// Item identity.
    pub id: String,
    /// Bounded single-line text.
    pub text: String,
    /// State.
    pub state: OutcomeState,
    /// Bounded blocked reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl From<&LedgerItem> for LedgerSummaryItem {
    fn from(item: &LedgerItem) -> Self {
        Self {
            id: item.id.clone(),
            text: crate::delegation::bounded_single_line(&item.text, MAX_SUMMARY_TEXT_BYTES),
            state: item.state,
            reason: item.reason.as_deref().map(|reason| {
                crate::delegation::bounded_single_line(reason, MAX_SUMMARY_TEXT_BYTES)
            }),
        }
    }
}

/// A bounded summary of a session's ledger.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerSummary {
    /// Items per state.
    pub counts: LedgerCounts,
    /// `not_started` and `in_progress` items, at most [`MAX_SUMMARY_ITEMS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actionable: Vec<LedgerSummaryItem>,
    /// `blocked` items with their reasons, at most [`MAX_SUMMARY_ITEMS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<LedgerSummaryItem>,
    /// `delivered` items that carry no evidence.
    #[serde(default)]
    pub delivered_without_evidence: u32,
    /// Whether items were omitted from `actionable` or `blocked` by the bound.
    #[serde(default)]
    pub truncated: bool,
}

/// One change to the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeLedgerChange {
    /// Add an item. Adding an existing identity with the same text changes nothing.
    Add {
        /// New identity.
        id: String,
        /// The requested outcome.
        text: String,
        /// Initial state (default `not_started`); `blocked` needs a reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<OutcomeState>,
        /// Blocked reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Change an item's state or text, or attach evidence.
    Update {
        /// Item identity.
        id: String,
        /// New state; `blocked` needs a reason, and leaving `blocked` drops it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<OutcomeState>,
        /// Blocked reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Evidence to attach; the oldest entries beyond [`MAX_LEDGER_EVIDENCE`] are dropped.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        evidence: Vec<String>,
        /// Replacement text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// Link queue tasks (by task identity or key) and children to an item.
    Link {
        /// Item identity.
        id: String,
        /// Queue task identities or keys; the item is added to each task's `ledger_refs`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tasks: Vec<String>,
        /// Child sessions working on the item.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        children: Vec<SessionId>,
    },
    /// Remove an item recorded by mistake.
    Remove {
        /// Item identity.
        id: String,
    },
}

impl NativeLedgerChange {
    /// The item the change names.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Add { id, .. }
            | Self::Update { id, .. }
            | Self::Link { id, .. }
            | Self::Remove { id } => id,
        }
    }

    /// Validate the change's shape.
    ///
    /// # Errors
    ///
    /// * Invalid identities, text, evidence or reasons; a `blocked` state without a reason or a
    ///   reason without it; an update or link that changes nothing; too many links.
    pub fn validate(&self) -> Result<(), String> {
        identity(self.id(), "ledger item id")?;
        let reason_matches = |state: Option<OutcomeState>, reason: Option<&String>| {
            if let Some(reason) = reason {
                validate_reason(reason)?;
                if state != Some(OutcomeState::Blocked) {
                    return Err("reason is only accepted with state blocked".to_owned());
                }
            } else if state == Some(OutcomeState::Blocked) {
                return Err("state blocked requires a reason".to_owned());
            }
            Ok(())
        };
        match self {
            Self::Add {
                text,
                state,
                reason,
                ..
            } => {
                validate_text(text)?;
                reason_matches(*state, reason.as_ref())
            }
            Self::Update {
                state,
                reason,
                evidence,
                text,
                ..
            } => {
                if state.is_none() && evidence.is_empty() && text.is_none() {
                    return Err("update needs a state, evidence or text".into());
                }
                if let Some(text) = text {
                    validate_text(text)?;
                }
                if evidence.len() > MAX_LEDGER_EVIDENCE {
                    return Err(format!(
                        "attach at most {MAX_LEDGER_EVIDENCE} evidence entries at once"
                    ));
                }
                for entry in evidence {
                    validate_evidence(entry)?;
                }
                reason_matches(*state, reason.as_ref())
            }
            Self::Link {
                tasks, children, ..
            } => {
                if tasks.is_empty() && children.is_empty() {
                    return Err("link needs tasks or children".into());
                }
                if tasks.len() > MAX_LEDGER_CHILDREN || children.len() > MAX_LEDGER_CHILDREN {
                    return Err(format!(
                        "link at most {MAX_LEDGER_CHILDREN} tasks and children at once"
                    ));
                }
                for task in tasks {
                    identity(task, "task")?;
                }
                Ok(())
            }
            Self::Remove { .. } => Ok(()),
        }
    }
}

/// Read the calling session's ledger, after applying `changes` in order (all or none).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLedgerRequest {
    /// Changes, at most [`MAX_LEDGER_CHANGES`]; empty reads only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<NativeLedgerChange>,
}

impl NativeLedgerRequest {
    /// Validate the request's shape.
    ///
    /// # Errors
    ///
    /// * Too many changes, or any invalid change.
    pub fn validate(&self) -> Result<(), String> {
        if self.changes.len() > MAX_LEDGER_CHANGES {
            return Err(format!(
                "apply at most {MAX_LEDGER_CHANGES} ledger changes at once"
            ));
        }
        self.changes
            .iter()
            .enumerate()
            .try_for_each(|(index, change)| {
                change
                    .validate()
                    .map_err(|error| format!("changes[{index}]: {error}"))
            })
    }
}

/// A queue task linked to a ledger item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeLedgerTaskLink {
    /// Task identity; the child session it starts.
    pub task_id: SessionId,
    /// Task key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Task state.
    pub state: crate::delegation_queue::DelegationTaskState,
}

/// One item as the ledger tool presents it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeLedgerItemView {
    /// Item identity.
    pub id: String,
    /// The requested outcome.
    pub text: String,
    /// State.
    pub state: OutcomeState,
    /// Why it is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Evidence, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    /// Linked children.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<SessionId>,
    /// Queue tasks whose `ledger_refs` name the item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<NativeLedgerTaskLink>,
}

/// An item a link request could not link, with why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeLedgerSkipped {
    /// The item.
    pub id: String,
    /// The task reference as given.
    pub task: String,
    /// Why it was not linked.
    pub reason: String,
}

/// The calling session's ledger.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeLedgerResponse {
    /// Items in insertion order, with their linked queue tasks.
    pub items: Vec<NativeLedgerItemView>,
    /// Items per state.
    pub counts: LedgerCounts,
    /// Task links the request could not make.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<NativeLedgerSkipped>,
    /// The calling session is a delegated child with no delegated work of its own (no active
    /// children and no queue tasks): a worker, whose ledger the continuation gate does not act
    /// on and whose outcome reaches its coordinator through its final response.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delegated_worker: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, state: OutcomeState) -> LedgerItem {
        LedgerItem {
            id: id.into(),
            text: format!("outcome {id}"),
            state,
            reason: (state == OutcomeState::Blocked).then(|| "needs access".into()),
            evidence: Vec::new(),
            children: Vec::new(),
            order: 0,
        }
    }

    #[test]
    fn ledgers_validate_their_bounds_and_round_trip() {
        let mut ledger = OutcomeLedger::new();
        ledger.items.push(item("a", OutcomeState::InProgress));
        ledger.items.push(item("b", OutcomeState::Blocked));
        assert!(ledger.validate().is_ok());
        let value = serde_json::to_value(&ledger).unwrap();
        assert_eq!(value["items"][0]["state"], "in_progress");
        assert_eq!(
            serde_json::from_value::<OutcomeLedger>(value).unwrap(),
            ledger
        );
        let mut duplicate = ledger.clone();
        duplicate.items.push(item("a", OutcomeState::NotStarted));
        assert!(duplicate.validate().is_err());
        let mut reason = ledger.clone();
        reason.items[0].reason = Some("x".into());
        assert!(reason.validate().is_err());
        let mut long = ledger.clone();
        long.items[0].text = "x".repeat(MAX_LEDGER_ITEM_TEXT_BYTES + 1);
        assert!(long.validate().is_err());
        let mut many = OutcomeLedger::new();
        many.items = (0..=MAX_LEDGER_ITEMS)
            .map(|index| item(&format!("i{index}"), OutcomeState::NotStarted))
            .collect();
        assert!(many.validate().is_err());
    }

    #[test]
    fn changes_need_reasons_exactly_when_blocked() {
        let change = |value: serde_json::Value| -> NativeLedgerChange {
            serde_json::from_value(value).unwrap()
        };
        assert!(
            change(serde_json::json!({"action":"add","id":"a","text":"ship it"}))
                .validate()
                .is_ok()
        );
        assert!(
            change(serde_json::json!({"action":"update","id":"a","state":"blocked"}))
                .validate()
                .is_err()
        );
        assert!(
            change(
                serde_json::json!({"action":"update","id":"a","state":"blocked","reason":"no key"})
            )
            .validate()
            .is_ok()
        );
        assert!(
            change(serde_json::json!({"action":"update","id":"a","reason":"no key"}))
                .validate()
                .is_err()
        );
        assert!(
            change(serde_json::json!({"action":"update","id":"a"}))
                .validate()
                .is_err()
        );
        assert!(
            change(serde_json::json!({"action":"link","id":"a"}))
                .validate()
                .is_err()
        );
        let many = NativeLedgerRequest {
            changes: (0..=MAX_LEDGER_CHANGES)
                .map(|_| NativeLedgerChange::Remove { id: "a".into() })
                .collect(),
        };
        assert!(many.validate().is_err());
    }

    #[test]
    fn summaries_count_states_and_bound_listed_items() {
        let mut ledger = OutcomeLedger::new();
        ledger.items = (0..10)
            .map(|index| item(&format!("n{index}"), OutcomeState::NotStarted))
            .collect();
        ledger.items.push(item("blocked", OutcomeState::Blocked));
        let mut delivered = item("done", OutcomeState::Delivered);
        delivered.evidence.push("tests pass".into());
        ledger.items.push(delivered);
        ledger.items.push(item("claimed", OutcomeState::Delivered));
        let summary = ledger.summary();
        assert_eq!(summary.counts.not_started, 10);
        assert_eq!(summary.counts.delivered, 2);
        assert_eq!(summary.counts.total(), 13);
        assert_eq!(summary.counts.actionable(), 10);
        assert_eq!(summary.actionable.len(), MAX_SUMMARY_ITEMS);
        assert!(summary.truncated);
        assert_eq!(summary.blocked[0].reason.as_deref(), Some("needs access"));
        assert_eq!(summary.delivered_without_evidence, 1);
    }
}
