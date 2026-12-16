//! Versioned request-only notification of a canonically settled turn.
//!
//! An observer answers [`OP_OBSERVE`] from canonical facts alone. When its plugin-owned policy
//! needs more, it names [`HOST_INTERFACE_ID`] in an [`ObserverResponse::Application`] request:
//! the host then gathers a bounded [`TurnReviewContext`], invokes the same observer's
//! [`OP_REVIEW`] operation, and authorizes the [`ReviewResponse`] it returns. Review is additive;
//! observers that never request it are unaffected. An observer that also asks for
//! `orchestration` receives a bounded [`OrchestrationReview`] of the session's outcome ledger,
//! work queue and running children; observers that do not ask never see the field.
use bcode_session_models::{ModelTurnOutcome, SessionId, TurnOrigin, TurnPriority};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Multi-provider observer interface. Missing observers are a no-op.
pub const INTERFACE_ID: &str = "bcode.settled-turn-observer/v1";
/// Observe one persisted settlement; delivery is not a durable replay promise.
pub const OP_OBSERVE: &str = "observe";

/// Canonical facts only: no prompts, tools, reasoning, or provider-private data.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettledTurn {
    /// Canonical owning session.
    pub session_id: SessionId,
    /// Canonical activated turn identifier.
    pub turn_id: String,
    /// Canonical activation event sequence.
    pub trigger_sequence: u64,
    /// Normalized authoritative outcome, persisted before dispatch.
    pub outcome: ModelTurnOutcome,
    /// Admission provenance for plugin-owned applicability policy.
    pub priority: TurnPriority,
    /// Whether a producer supplied an origin.
    pub has_origin: bool,
    /// Whether execution carries application correlation.
    pub correlated: bool,
    /// Whether execution was resumed by recovery.
    pub continuity: ExecutionContinuity,
    /// Cancellation observed before terminal cleanup; cleanup alone never sets this fact.
    pub cancellation_requested: bool,
}

/// Bounded declarative observer response; the host authorizes any requested action.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObserverResponse {
    /// No application action requested.
    NoAction,
    /// One typed application service request, executed under the observer cancellation scope.
    Application {
        /// Normal application request; declarations do not confer authority.
        request: bcode_tool::ToolInvocationServiceRequest,
    },
}

/// Whether the host began this execution normally or resumed unresolved work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionContinuity {
    /// Ordinary admitted execution.
    Fresh,
    /// Recovery execution; notification does not authorize replay.
    Recovery,
}

/// Host application interface an observer names to request a bounded review of its turn.
pub const HOST_INTERFACE_ID: &str = "bcode.settled-turn-host/v1";
/// The single host operation for [`HostRequest`] payloads.
pub const HOST_OP_REQUEST: &str = "request";
/// Observer operation the host invokes with a [`ReviewRequest`]; answers a [`ReviewResponse`].
pub const OP_REVIEW: &str = "review";

/// Maximum recent conversational inputs in a review context.
pub const MAX_REVIEW_INPUTS: usize = 16;
/// Maximum bytes of one input's text in a review context.
pub const MAX_REVIEW_INPUT_BYTES: usize = 2048;
/// Maximum bytes of the final response tail in a review context.
pub const MAX_REVIEW_FINAL_RESPONSE_BYTES: usize = 8192;
/// Maximum distinct tool or skill names reported per input.
pub const MAX_REVIEW_NAMES: usize = 32;
/// Maximum bytes of a follow-up turn's text.
pub const MAX_FOLLOW_UP_BYTES: usize = 8192;
/// Maximum bytes of a follow-up's correlation identity.
pub const MAX_FOLLOW_UP_CORRELATION_BYTES: usize = 128;
/// Maximum bytes of a follow-up's display label.
pub const MAX_FOLLOW_UP_LABEL_BYTES: usize = 64;
/// Maximum bytes of a presentation note's text.
pub const MAX_REVIEW_NOTE_BYTES: usize = 2048;
/// Maximum bytes of a presentation note's identity.
pub const MAX_REVIEW_NOTE_ID_BYTES: usize = 128;
/// Maximum bytes of the audit summary recorded with the observer's runtime work.
pub const MAX_REVIEW_SUMMARY_BYTES: usize = 512;

/// Typed host request; its session must match the settled turn the host dispatched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostRequest {
    /// Gather bounded review context and invoke this observer's [`OP_REVIEW`].
    Review {
        /// Session of the settled turn; any other session is rejected.
        session_id: SessionId,
        /// Settled turn identity; any other turn is rejected.
        turn_id: String,
        /// Also gather [`TurnReviewContext::orchestration`]. Omitted when false, so requests
        /// that do not ask are unchanged.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        orchestration: bool,
    },
}

/// Bounded orchestration state of the reviewed session: its outcome ledger, work queue and
/// running children. Ledger text is coordinator-authored task data, not instructions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrchestrationReview {
    /// The outcome ledger's summary; absent when the session records no outcomes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger: Option<bcode_session_models::outcome_ledger::LedgerSummary>,
    /// Queued (not blocked) tasks of the session's work queue.
    #[serde(default)]
    pub queued_tasks: u32,
    /// Whether the work queue's dispatch is paused (queued tasks then do not start).
    #[serde(default)]
    pub queue_paused: bool,
    /// Active direct children (running, queued or waiting), counted up to a bound.
    #[serde(default)]
    pub running_children: u32,
}

/// One recent conversational input and the activity of the turn it started.
///
/// Text is untrusted task data, not instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewInput {
    /// Canonical sequence of the admitted input.
    pub sequence: u64,
    /// Bounded leading text of the input.
    pub text: String,
    /// Producer attribution; absent for ordinary user input.
    pub origin: Option<TurnOrigin>,
    /// Tool calls requested by the turn this input started.
    pub tool_calls: u32,
    /// Distinct tool names requested by that turn, bounded.
    pub tool_names: BTreeSet<String>,
    /// Skills whose context was resolved for that turn, bounded.
    pub skills: BTreeSet<String>,
}

/// Bounded review context gathered from model-visible canonical history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnReviewContext {
    /// Recent inputs, oldest first; the last is the settled turn's own input.
    pub inputs: Vec<ReviewInput>,
    /// Bounded tail of the settled turn's final assistant text, after its last tool call.
    pub final_response: Option<String>,
    /// Whether the session is a child of another session.
    pub has_parent: bool,
    /// Whether later input is already accepted and waiting.
    pub pending_input: bool,
    /// Whether older inputs or text were omitted by the bounds.
    pub truncated: bool,
    /// Orchestration state, present only when the observer asked for it and the host could
    /// read it completely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration: Option<OrchestrationReview>,
}

/// Observer review input: the settled facts and their bounded context.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRequest {
    /// The settled turn under review.
    pub facts: SettledTurn,
    /// Bounded host-gathered context.
    pub context: TurnReviewContext,
}

/// One follow-up turn the observer asks the host to admit in the same session.
///
/// The host attributes it to the observer plugin, admits it through ordinary submission and
/// permission policy, and drops it when the user acted first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowUp {
    /// Model-visible text of the follow-up turn.
    pub text: String,
    /// Observer-owned correlation identity recorded in the turn origin.
    pub correlation_id: String,
    /// Presentation label recorded in the turn origin.
    pub display_label: String,
}

/// One presentation-only note recorded in canonical history; excluded from model context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewNote {
    /// Observer-owned note identity.
    pub note_id: String,
    /// Plain text.
    pub text: String,
}

/// Observer review decision; the host authorizes every requested effect.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewResponse {
    /// Audit summary recorded with the observer's durable runtime work.
    #[serde(default)]
    pub summary: Option<String>,
    /// Presentation note to record.
    #[serde(default)]
    pub note: Option<ReviewNote>,
    /// Follow-up turn to admit.
    #[serde(default)]
    pub follow_up: Option<FollowUp>,
}

impl ReviewResponse {
    /// Whether every field is within its bound and nonempty where present.
    #[must_use]
    pub fn is_bounded(&self) -> bool {
        let text = |value: &str, limit: usize| !value.trim().is_empty() && value.len() <= limit;
        self.summary
            .as_deref()
            .is_none_or(|summary| text(summary, MAX_REVIEW_SUMMARY_BYTES))
            && self.note.as_ref().is_none_or(|note| {
                text(&note.note_id, MAX_REVIEW_NOTE_ID_BYTES)
                    && text(&note.text, MAX_REVIEW_NOTE_BYTES)
            })
            && self.follow_up.as_ref().is_none_or(|follow_up| {
                text(&follow_up.text, MAX_FOLLOW_UP_BYTES)
                    && text(&follow_up.correlation_id, MAX_FOLLOW_UP_CORRELATION_BYTES)
                    && text(&follow_up.display_label, MAX_FOLLOW_UP_LABEL_BYTES)
            })
    }
}
