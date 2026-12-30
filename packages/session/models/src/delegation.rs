//! Native Bcode child-session delegation contracts.
//!
//! A tool invocation in a parent session may delegate a self-contained task to a fresh native
//! child session served by the same daemon and state location. The child is an ordinary child
//! (see [`crate::SessionChildCreateRequest`]); delegation additionally retains an immutable
//! [`SessionDelegationIntent`] in the child's canonical creation event. That intent governs
//! how the child's turns are authorized, where its interactions are surfaced and whether
//! interrupting the delegating turn interrupts the child.
//!
//! The host interface `native-delegation/v1` ([`crate::native_delegation_bpdl`]) carries typed requests from an
//! authenticated tool invocation of the parent. Delegation grants control only to active tool
//! invocations of the child's canonical parent. The child's permission requests and questions are
//! surfaced in the parent session's view, where the user can answer them; the parent may answer
//! them only as far as the host allows (see [`NativeRespondRequest`]).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{SessionActivityState, SessionId};

/// Current [`SessionDelegationIntent`] version.
pub const SESSION_DELEGATION_INTENT_VERSION: u32 = 1;
/// Event schema that first retains a delegation intent in child creation.
pub const DELEGATION_EVENT_SCHEMA_VERSION: u16 = 60;
/// Storage writer epoch that first maintains delegation intents.
pub const DELEGATION_STORAGE_WRITER_EPOCH: u32 = 29;

/// Largest prompt accepted by delegation operations, in bytes.
pub const MAX_DELEGATION_PROMPT_BYTES: usize = 256 * 1024;
/// Largest identifier (agent, model, producer, invocation, request) in bytes.
pub const MAX_DELEGATION_ID_BYTES: usize = 256;
/// Most children one wait or result request may name.
pub const MAX_DELEGATION_BATCH: usize = 32;
/// Longest wait a single request may hold, in milliseconds.
pub const MAX_DELEGATION_WAIT_MS: u64 = 10 * 60 * 1000;
/// Largest result preview returned per child, in bytes.
pub const MAX_DELEGATION_RESULT_PREVIEW_BYTES: usize = 8 * 1024;
/// Largest failure message returned per child, in bytes.
pub const MAX_DELEGATION_FAILURE_BYTES: usize = 1024;
/// Most pending interactions reported per child.
pub const MAX_DELEGATION_PENDING: usize = 8;
/// Largest preview of what a pending child interaction asks (arguments, question), in bytes.
pub const MAX_DELEGATION_INTERACTION_PREVIEW_BYTES: usize = 512;
/// Most resources reported per pending permission.
pub const MAX_DELEGATION_INTERACTION_RESOURCES: usize = 4;
/// Largest host-authored failure detail returned with a refused operation, in bytes.
pub const MAX_DELEGATION_DETAIL_BYTES: usize = 512;
/// Default bound on a parent's simultaneously active delegated children.
pub const DEFAULT_MAX_ACTIVE_DELEGATED_CHILDREN: u32 = 32;
/// Default free-space floor, in bytes, below which creating a delegated child's worktree is
/// refused: 4 GiB on the filesystem that receives the worktree.
pub const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 4 * 1024 * 1024 * 1024;

const fn default_min_free_disk_bytes() -> u64 {
    DEFAULT_MIN_FREE_DISK_BYTES
}

/// How a delegated child's turns are authorized.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDelegationPermissions {
    /// Follow the child's agent policy, bypassing it only while the parent's own delegating
    /// turn and session are in bypass. A child never runs with more authority than its parent.
    #[default]
    Inherit,
    /// Follow the child's agent policy; never inherit the parent's bypass.
    AgentProfile,
    /// Ask the user before every action that requires permission, ignoring discretionary
    /// allowances (such as agent preauthorizations); denials still apply.
    AlwaysAsk,
}

/// Immutable delegation facts retained in a delegated child's canonical creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDelegationIntent {
    /// Intent schema; see [`SESSION_DELEGATION_INTENT_VERSION`].
    pub version: u32,
    /// Plugin whose tool invocation delegated the child.
    pub producer_plugin_id: String,
    /// Delegating tool invocation in the parent session.
    pub invocation_id: String,
    /// Parent turn whose invocation delegated the child, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegating_turn_id: Option<String>,
    /// Authorization policy for every turn of the child.
    pub permissions: SessionDelegationPermissions,
    /// Whether interrupting the delegating parent turn interrupts the child.
    pub cancel_with_turn: bool,
    /// Whether the parent receives session notifications of the child's outcomes.
    ///
    /// Absent means `true`. Only an opt-out is stored, and a child that records one requires
    /// the [`crate::DELEGATION_NOTIFY_OPT_OUT`] storage feature.
    #[serde(
        default = "notify_parent_default",
        skip_serializing_if = "is_notify_parent_default"
    )]
    pub notify_parent: bool,
}

const fn notify_parent_default() -> bool {
    true
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_notify_parent_default(value: &bool) -> bool {
    *value
}

impl SessionDelegationIntent {
    /// Validate the intent's shape.
    ///
    /// # Errors
    ///
    /// * Unknown versions.
    /// * Empty, oversized or control-character identities.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != SESSION_DELEGATION_INTENT_VERSION {
            return Err("unsupported delegation intent version".into());
        }
        identity(&self.producer_plugin_id, "producer_plugin_id")?;
        identity(&self.invocation_id, "invocation_id")?;
        if let Some(turn) = &self.delegating_turn_id {
            identity(turn, "delegating_turn_id")?;
        }
        Ok(())
    }
}

/// Validate a bounded, trimmed, control-free identity.
///
/// # Errors
///
/// * When `value` is empty, longer than [`MAX_DELEGATION_ID_BYTES`], untrimmed or contains
///   control characters.
pub fn identity(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > MAX_DELEGATION_ID_BYTES
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(format!(
            "invalid {field}: it must be 1 to {MAX_DELEGATION_ID_BYTES} bytes without surrounding spaces, line breaks or control characters"
        ));
    }
    Ok(())
}

/// Bound `text` to at most `max_bytes` bytes on a character boundary for a diagnostic or preview.
///
/// Control characters (including newlines) become spaces and surrounding whitespace is trimmed,
/// so the result is a single line that cannot forge structure in model or terminal output. A
/// truncated result ends with `…`; the marker is counted within `max_bytes`, except that a
/// limit smaller than the marker still yields the marker. Bounding never
/// adds content: it is a presentation bound, not a redaction step, so callers pass only text
/// that is already safe to show at the boundary.
#[must_use]
pub fn bounded_single_line(text: &str, max_bytes: usize) -> String {
    const MARKER: &str = "…";
    let line = text
        .chars()
        .map(|c| match c {
            // Unicode's own line and paragraph separators are no control characters.
            '\u{2028}' | '\u{2029}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect::<String>();
    let line = line.trim();
    if line.len() <= max_bytes {
        return line.to_owned();
    }
    let mut end = max_bytes.saturating_sub(MARKER.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MARKER}", line[..end].trim_end())
}

fn prompt(value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err("prompt must not be empty".into());
    }
    if value.len() > MAX_DELEGATION_PROMPT_BYTES {
        return Err(format!(
            "prompt must be at most {MAX_DELEGATION_PROMPT_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Parent-configured limits enforced when delegating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeDelegationLimits {
    /// Greatest nesting depth of a delegated child below its root session; unlimited when
    /// absent. A root session's direct child has depth one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    /// Most simultaneously active children of one parent.
    pub max_active_children: u32,
    /// Free bytes the worktree's filesystem must keep for a new child worktree to be created;
    /// zero disables the check. [`DEFAULT_MIN_FREE_DISK_BYTES`] when absent.
    #[serde(default = "default_min_free_disk_bytes")]
    pub min_free_disk_bytes: u64,
}

impl Default for NativeDelegationLimits {
    fn default() -> Self {
        Self {
            max_depth: None,
            max_active_children: DEFAULT_MAX_ACTIVE_DELEGATED_CHILDREN,
            min_free_disk_bytes: DEFAULT_MIN_FREE_DISK_BYTES,
        }
    }
}

/// Create a delegated child of the calling session and admit `prompt` as its first turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeDelegateRequest {
    /// Caller-derived child identity; an identical retry reconciles instead of duplicating.
    pub child_id: SessionId,
    /// Initial child title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// First turn.
    pub prompt: String,
    /// Agent profile for the child; the session default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Model reference resolved through the model catalog; the parent's selection when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absolute working directory; the parent's workspace when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
    /// Whether `working_directory` must be a registered worktree of the parent's repository.
    #[serde(default)]
    pub worktree: bool,
    /// Create a fresh Git worktree of the parent's repository and run the child in it.
    ///
    /// Exclusive with `working_directory` and `worktree`. The host never removes the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_worktree: Option<NativeWorktreeCreation>,
    /// Authorization policy for the child.
    #[serde(default)]
    pub permissions: SessionDelegationPermissions,
    /// Whether interrupting the delegating parent turn interrupts the child.
    #[serde(default)]
    pub cancel_with_turn: bool,
    /// Whether the parent receives session notifications of the child's outcomes.
    #[serde(default = "notify_parent_default")]
    pub notify_parent: bool,
    /// Limits enforced before creation.
    #[serde(default)]
    pub limits: NativeDelegationLimits,
}

impl NativeDelegateRequest {
    /// Validate the request's shape.
    ///
    /// # Errors
    ///
    /// * Empty or oversized prompts, invalid identities or titles.
    /// * Relative working directories, or a worktree request without a directory.
    /// * A worktree creation combined with a working directory or an existing worktree, or with
    ///   an invalid name.
    /// * A zero active-children or depth limit.
    pub fn validate(&self) -> Result<(), String> {
        prompt(&self.prompt)?;
        if let Some(creation) = &self.create_worktree {
            if self.working_directory.is_some() || self.worktree {
                return Err(
                    "create_worktree cannot be combined with working_directory or worktree".into(),
                );
            }
            identity(&creation.name, "worktree name")?;
        }
        if let Some(title) = &self.title {
            identity(title, "title")?;
        }
        if let Some(agent) = &self.agent {
            identity(agent, "agent")?;
        }
        if let Some(model) = &self.model {
            identity(model, "model")?;
        }
        match &self.working_directory {
            Some(directory) if !directory.is_absolute() => {
                return Err("working_directory must be absolute".into());
            }
            None if self.worktree => {
                return Err("worktree requires a working_directory".into());
            }
            _ => {}
        }
        if self.limits.max_active_children == 0 || self.limits.max_depth == Some(0) {
            return Err("delegation limits must be positive".into());
        }
        Ok(())
    }
}

/// A Git worktree to create for a delegated child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorktreeCreation {
    /// Task name from which the worktree directory and branch are derived; the first free
    /// `name-N` is used when the derived directory or branch is taken.
    pub name: String,
}

/// The worktree a delegated child runs in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeDelegationWorktree {
    /// Canonical worktree directory; the child's working directory.
    pub path: PathBuf,
    /// Branch checked out in the worktree, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Commit the worktree started from, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    /// Whether this request created the worktree (false when an identical retry reused it).
    pub created: bool,
}

/// Admit the next turn of a delegated child once it is idle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeContinueRequest {
    /// Delegated child.
    pub session_id: SessionId,
    /// Next turn.
    pub prompt: String,
    /// Caller-derived admission identity; an identical retry reconciles.
    pub idempotency_key: String,
    /// Hand the prompt to the child's running turn at its next step instead of queueing a turn
    /// of its own. An idle child starts its next turn either way.
    #[serde(default)]
    pub steer: bool,
}

/// Answer one pending permission request or question of a delegated child.
///
/// The host decides whether the calling session may: it approves only what it could run itself
/// without asking the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRespondRequest {
    /// Delegated child.
    pub session_id: SessionId,
    /// The pending interaction's `request_id`.
    pub request_id: String,
    /// The decision on a permission request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve: Option<bool>,
    /// Why a permission request is declined, for the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The answer to a question, as the JSON its producer accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_json: Option<String>,
}

impl NativeRespondRequest {
    /// Validate the request's shape.
    ///
    /// # Errors
    ///
    /// * Invalid request identities, and anything but exactly one of `approve` and
    ///   `response_json`.
    /// * Reasons without a refusal or beyond [`MAX_DELEGATION_INTERACTION_PREVIEW_BYTES`], and
    ///   answers beyond [`MAX_DELEGATION_ANSWER_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        identity(&self.request_id, "request_id")?;
        if self.approve.is_some() == self.response_json.is_some() {
            return Err("supply exactly one of approve or an answer".into());
        }
        if let Some(reason) = &self.reason {
            if self.approve != Some(false) {
                return Err("reason explains a refusal (approve: false)".into());
            }
            if reason.len() > MAX_DELEGATION_INTERACTION_PREVIEW_BYTES {
                return Err("reason exceeds bound".into());
            }
        }
        if self
            .response_json
            .as_ref()
            .is_some_and(|answer| answer.len() > MAX_DELEGATION_ANSWER_BYTES)
        {
            return Err("answer exceeds bound".into());
        }
        Ok(())
    }
}

/// Largest answer to a child's question, in bytes of JSON.
pub const MAX_DELEGATION_ANSWER_BYTES: usize = 64 * 1024;
/// Largest question request reported with a pending interaction, in bytes of JSON.
pub const MAX_DELEGATION_QUESTION_BYTES: usize = 4 * 1024;

impl NativeContinueRequest {
    /// Validate the request's shape.
    ///
    /// # Errors
    ///
    /// * Empty or oversized prompts and invalid idempotency keys.
    pub fn validate(&self) -> Result<(), String> {
        prompt(&self.prompt)?;
        identity(&self.idempotency_key, "idempotency_key")
    }
}

/// Summarize delegated children of the calling session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeResultRequest {
    /// Children to summarize, at most [`MAX_DELEGATION_BATCH`]. The task ID of a task in the
    /// calling session's work queue is accepted too, since it is the child the task starts.
    pub session_ids: Vec<SessionId>,
}

/// Condition a wait completes on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeWaitUntil {
    /// Return when any child settles, fails or needs attention.
    #[default]
    Any,
    /// Return when every child has settled, failed or needs attention.
    All,
}

/// Wait for delegated children.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWaitRequest {
    /// Children to wait for, at most [`MAX_DELEGATION_BATCH`]. The task ID of a task in the
    /// calling session's work queue is accepted too: the wait follows it until it starts and
    /// then its child, and a task that becomes blocked or is cancelled returns.
    pub session_ids: Vec<SessionId>,
    /// Completion condition.
    #[serde(default)]
    pub until: NativeWaitUntil,
    /// Deadline, at most [`MAX_DELEGATION_WAIT_MS`].
    pub timeout_ms: u64,
}

/// Validate a bounded, non-empty, duplicate-free child batch.
///
/// # Errors
///
/// * Empty or oversized batches and duplicate children.
pub fn validate_batch(session_ids: &[SessionId]) -> Result<(), String> {
    if session_ids.is_empty() || session_ids.len() > MAX_DELEGATION_BATCH {
        return Err(format!(
            "name between 1 and {MAX_DELEGATION_BATCH} delegated children"
        ));
    }
    let unique = session_ids
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    if unique != session_ids.len() {
        return Err("duplicate delegated child".into());
    }
    Ok(())
}

impl NativeWaitRequest {
    /// Validate the request's shape.
    ///
    /// # Errors
    ///
    /// * Invalid batches and timeouts beyond [`MAX_DELEGATION_WAIT_MS`].
    pub fn validate(&self) -> Result<(), String> {
        validate_batch(&self.session_ids)?;
        if self.timeout_ms > MAX_DELEGATION_WAIT_MS {
            return Err("timeout exceeds bound".into());
        }
        Ok(())
    }
}

/// Interrupt a delegated child's active turn and cancel its queued input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeInterruptRequest {
    /// Delegated child.
    pub session_id: SessionId,
}

/// Describe the calling session's delegation context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeContextRequest {
    /// Limits the plugin enforces, reported back for the model.
    #[serde(default)]
    pub limits: NativeDelegationLimits,
    /// Tool whose availability to the calling agent decides whether it can delegate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate_tool: Option<String>,
    /// List children after this one: a previous response's `children_after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children_after: Option<SessionId>,
    /// Most children to examine, at most [`MAX_CONTEXT_CHILDREN`]
    /// ([`DEFAULT_CONTEXT_CHILDREN`] when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children_limit: Option<u32>,
    /// Leave out the children's latest result text.
    #[serde(default)]
    pub compact: bool,
}

/// Children a context lists in one page by default.
pub const DEFAULT_CONTEXT_CHILDREN: u32 = 16;
/// Most children one context page examines.
pub const MAX_CONTEXT_CHILDREN: u32 = 32;

impl NativeContextRequest {
    /// Validate the page size.
    ///
    /// # Errors
    ///
    /// * A `children_limit` of zero or beyond [`MAX_CONTEXT_CHILDREN`].
    pub fn validate(&self) -> Result<(), String> {
        if self
            .children_limit
            .is_some_and(|limit| limit == 0 || limit > MAX_CONTEXT_CHILDREN)
        {
            return Err(format!(
                "children_limit must be between 1 and {MAX_CONTEXT_CHILDREN}"
            ));
        }
        Ok(())
    }
}

/// Normalized delegated-child status, derived from observed activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeChildStatus {
    /// A turn is executing or queued.
    Running,
    /// A permission decision or question is pending.
    NeedsAttention,
    /// No active work; also returned for idle observations for wait compatibility.
    /// This does not establish assignment completion or acceptance.
    Settled,
    /// The latest turn failed.
    Failed,
    /// The latest turn failed because its provider, account or credentials were unavailable,
    /// which may be transient. The failure happened while preparing the model request; the
    /// child keeps its transcript and continuing the same child may recover.
    FailedTransient,
    /// The latest turn was interrupted.
    Interrupted,
    /// State cannot be verified.
    Unknown,
    /// A task of the parent's work queue that has not started its child yet.
    Queued,
    /// A task of the parent's work queue that will not start until someone acts; the summary's
    /// `failure` carries the host-authored reason.
    Blocked,
    /// A task of the parent's work queue that was cancelled before it started.
    Cancelled,
}

impl NativeChildStatus {
    /// Normalize concurrent observed activity states.
    #[must_use]
    pub fn from_states(states: &[SessionActivityState]) -> Self {
        let has = |state| states.contains(&state);
        if has(SessionActivityState::PermissionWait) || has(SessionActivityState::InputWait) {
            Self::NeedsAttention
        } else if has(SessionActivityState::Running) || has(SessionActivityState::Queued) {
            Self::Running
        } else if has(SessionActivityState::Failed) {
            Self::Failed
        } else if has(SessionActivityState::Interrupted) {
            Self::Interrupted
        } else if has(SessionActivityState::Settled) || has(SessionActivityState::Idle) {
            Self::Settled
        } else {
            Self::Unknown
        }
    }

    /// Whether a waiter should stop waiting for this child.
    ///
    /// Unverifiable state (for example a child whose scheduler is not yet observed) and a
    /// queued task that has not started keep waiting; a wait still returns at its deadline. A
    /// blocked or cancelled task returns, since it will not start on its own.
    #[must_use]
    pub const fn is_terminal_for_wait(self) -> bool {
        !matches!(self, Self::Running | Self::Unknown | Self::Queued)
    }
}

/// Kind of pending child interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativePendingKind {
    /// A permission decision.
    Permission,
    /// A question or other tool exchange.
    Question,
}

/// One pending child interaction.
///
/// Previews describe what is being asked, so a coordinator can answer it or tell the user. They
/// grant no authority: the host decides what the coordinator may answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativePendingInteraction {
    /// Request identity.
    pub request_id: String,
    /// Interaction kind.
    pub kind: NativePendingKind,
    /// Tool that requested permission, or the producer of a question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Bounded question text; untrusted child output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Bounded preview of the permission request's arguments (a command, path or the
    /// compact arguments), with secret-named fields withheld; untrusted child output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_preview: Option<String>,
    /// Bounded explanation from the permission policy of why it asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_reason: Option<String>,
    /// Resources the request reaches (for example URLs), at most
    /// [`MAX_DELEGATION_INTERACTION_RESOURCES`], each bounded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
    /// Schema of a question's request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_schema: Option<String>,
    /// A question's request as JSON, with secret-named fields withheld; absent beyond
    /// [`MAX_DELEGATION_QUESTION_BYTES`]. Untrusted child output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_json: Option<String>,
}

/// Bounded summary of one delegated child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeChildSummary {
    /// Delegated child.
    pub session_id: SessionId,
    /// Current title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Normalized status.
    pub status: NativeChildStatus,
    /// Latest assistant text, bounded; untrusted child output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_result: Option<String>,
    /// Whether `latest_result` was truncated.
    #[serde(default)]
    pub latest_result_truncated: bool,
    /// Why the latest turn did not complete, or why a queued task is blocked, bounded; absent
    /// when it completed or is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Pending interactions, at most [`MAX_DELEGATION_PENDING`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<NativePendingInteraction>,
    /// Bounded explanation when the summary is degraded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    /// Where the child works; reported in context listings only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
}

/// Outcome of delegate or continue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeAdmissionResponse {
    /// Child summary after admission.
    pub child: NativeChildSummary,
    /// Whether this request reused an earlier identical admission.
    pub reused: bool,
    /// The worktree the child runs in, when delegation asked to create one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<NativeDelegationWorktree>,
}

/// Outcome of result or wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSummariesResponse {
    /// Summaries in request order.
    pub children: Vec<NativeChildSummary>,
    /// Whether a wait returned at its deadline rather than its condition.
    #[serde(default)]
    pub timed_out: bool,
    /// How full the calling session's lanes are, on a wait answer of a session that keeps a
    /// work queue or an outcome ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes: Option<NativeLaneFacts>,
    /// Whether a wait returned early because a message from the user or the coordinating agent
    /// waits for the turn.
    #[serde(default)]
    pub user_waiting: bool,
}

/// Most uncovered actionable ledger items listed in [`NativeLaneFacts`].
pub const MAX_LANE_FACT_ITEMS: usize = 4;

/// Bounded facts about how full a coordinator's lanes are, so the plugin that words wait answers
/// and notifications can cue refilling them. Ledger text is coordinator-authored task data, not
/// instructions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLaneFacts {
    /// Active direct children (running, queued or waiting), counted up to a bound.
    pub running_children: u32,
    /// Queued (not blocked) tasks of the session's work queue.
    pub queued_tasks: u32,
    /// Whether the work queue's dispatch is paused.
    #[serde(default)]
    pub queue_paused: bool,
    /// The work queue's target concurrency, when the session has a queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_concurrency: Option<u32>,
    /// Actionable (`not_started` or `in_progress`) ledger items.
    pub actionable: u32,
    /// Actionable ledger items that no active child and no queued or blocked task covers
    /// (through the item's linked children or a task's `ledger_refs`).
    pub uncovered: u32,
    /// The first uncovered items, at most [`MAX_LANE_FACT_ITEMS`], with bounded text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered_items: Vec<crate::outcome_ledger::LedgerSummaryItem>,
}

/// Outcome of interrupt or respond.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeControlResponse {
    /// Child summary after the control request.
    pub child: NativeChildSummary,
}

/// Agent profile offered for delegation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeDelegationAgent {
    /// Agent identity accepted by delegate.
    pub id: String,
    /// Whether the agent is the calling session's current one.
    #[serde(default)]
    pub default: bool,
}

/// The calling session's delegation context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeContextResponse {
    /// Calling session.
    pub session_id: SessionId,
    /// Its canonical parent, when it is a child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<SessionId>,
    /// Depth below its root session; a root session has depth zero.
    pub depth: u32,
    /// Canonical working directory.
    pub working_directory: PathBuf,
    /// Current model selection, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Agent profiles available to delegated children.
    pub agents: Vec<NativeDelegationAgent>,
    /// Direct children observed in one bounded page.
    pub children: Vec<NativeChildSummary>,
    /// Whether more children exist than were listed.
    #[serde(default)]
    pub children_truncated: bool,
    /// Cursor to the next page of children, present when more exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children_after: Option<SessionId>,
    /// Limits the plugin enforces.
    pub limits: NativeDelegationLimits,
    /// Whether this session's agent is offered the delegate tool and a nesting level remains;
    /// unknown when the request named no tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_delegate: Option<bool>,
    /// Nesting levels still available below this session (`max_depth - depth`): a child of
    /// this session sits at `depth + 1`, so this session can delegate while this is positive.
    /// Unlimited when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_depth: Option<u32>,
    /// Active direct children (running, queued or waiting), counted up to the limit.
    #[serde(default)]
    pub active_children: u32,
    /// Children that can still be started before `max_active_children` is reached.
    #[serde(default)]
    pub active_children_headroom: u32,
    /// Free disk space where this session works and where its children's worktrees go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<NativeDiskSpace>,
}

/// Free disk space reported with a delegation context. Readings are observations, not
/// reservations; an unreadable filesystem is reported as absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeDiskSpace {
    /// Bytes available to this daemon on the workspace's filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_available_bytes: Option<u64>,
    /// Directory new child worktrees are created under, when it is on a different filesystem
    /// than the workspace; absent when it is the same filesystem or cannot be determined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_root: Option<PathBuf>,
    /// Bytes available on `worktree_root`'s filesystem, when that is reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_available_bytes: Option<u64>,
    /// Floor below which a new child worktree is refused; zero when the check is disabled.
    pub min_free_bytes: u64,
    /// Whether a new child worktree would be refused now for lack of space.
    #[serde(default)]
    pub worktree_creation_refused: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent() -> SessionDelegationIntent {
        SessionDelegationIntent {
            version: SESSION_DELEGATION_INTENT_VERSION,
            producer_plugin_id: "bcode.harness".into(),
            invocation_id: "call-1".into(),
            delegating_turn_id: Some("turn-1".into()),
            permissions: SessionDelegationPermissions::Inherit,
            cancel_with_turn: true,
            notify_parent: true,
        }
    }

    #[test]
    fn notification_opt_out_is_the_only_stored_form() {
        let default = serde_json::to_value(intent()).unwrap();
        assert!(default.get("notify_parent").is_none());
        let decoded: SessionDelegationIntent = serde_json::from_value(default).unwrap();
        assert!(decoded.notify_parent);
        let opted_out = SessionDelegationIntent {
            notify_parent: false,
            ..intent()
        };
        let value = serde_json::to_value(&opted_out).unwrap();
        assert_eq!(value["notify_parent"], false);
        assert_eq!(
            serde_json::from_value::<SessionDelegationIntent>(value).unwrap(),
            opted_out
        );
    }

    #[test]
    fn intents_validate_versions_and_identities() {
        assert!(intent().validate().is_ok());
        let mut future = intent();
        future.version = 2;
        assert!(future.validate().is_err());
        let mut blank = intent();
        blank.invocation_id = " ".into();
        assert!(blank.validate().is_err());
    }

    #[test]
    fn intents_reject_unknown_fields() {
        let mut value = serde_json::to_value(intent()).unwrap();
        value["grant"] = serde_json::json!(true);
        assert!(serde_json::from_value::<SessionDelegationIntent>(value).is_err());
    }

    fn delegate() -> NativeDelegateRequest {
        NativeDelegateRequest {
            child_id: SessionId::new(),
            title: None,
            prompt: "do the task".into(),
            agent: None,
            model: None,
            working_directory: None,
            worktree: false,
            create_worktree: None,
            permissions: SessionDelegationPermissions::default(),
            cancel_with_turn: false,
            notify_parent: true,
            limits: NativeDelegationLimits::default(),
        }
    }

    #[test]
    fn delegate_requests_validate_prompts_directories_and_limits() {
        assert!(delegate().validate().is_ok());
        assert!(
            NativeDelegateRequest {
                prompt: "  ".into(),
                ..delegate()
            }
            .validate()
            .is_err()
        );
        assert!(
            NativeDelegateRequest {
                working_directory: Some("relative".into()),
                ..delegate()
            }
            .validate()
            .is_err()
        );
        assert!(
            NativeDelegateRequest {
                worktree: true,
                ..delegate()
            }
            .validate()
            .is_err()
        );
        assert!(
            NativeDelegateRequest {
                limits: NativeDelegationLimits {
                    max_depth: Some(0),
                    max_active_children: 1,
                    ..NativeDelegationLimits::default()
                },
                ..delegate()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn worktree_creation_excludes_explicit_directories_and_needs_a_name() {
        let creation = || {
            Some(NativeWorktreeCreation {
                name: "lane-a".into(),
            })
        };
        assert!(
            NativeDelegateRequest {
                create_worktree: creation(),
                ..delegate()
            }
            .validate()
            .is_ok()
        );
        assert!(
            NativeDelegateRequest {
                create_worktree: creation(),
                working_directory: Some("/repo".into()),
                ..delegate()
            }
            .validate()
            .is_err()
        );
        assert!(
            NativeDelegateRequest {
                create_worktree: Some(NativeWorktreeCreation { name: " ".into() }),
                ..delegate()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn single_line_bounds_strip_controls_and_mark_truncation() {
        assert_eq!(bounded_single_line("  a\nb\tc  ", 64), "a b c");
        let bounded = bounded_single_line(&"é".repeat(100), 11);
        assert!(bounded.len() <= 11, "{bounded}");
        assert!(bounded.ends_with('…'));
        assert_eq!(bounded_single_line("short", 5), "short");
    }

    #[test]
    fn transient_failures_stop_waits_and_serialize_distinctly() {
        assert!(NativeChildStatus::FailedTransient.is_terminal_for_wait());
        assert_eq!(
            serde_json::to_value(NativeChildStatus::FailedTransient).unwrap(),
            "failed_transient"
        );
    }

    #[test]
    fn defaults_inherit_without_cancellation_and_unlimited_depth() {
        let decoded: NativeDelegateRequest = serde_json::from_value(serde_json::json!({
            "child_id": SessionId::new(),
            "prompt": "task",
        }))
        .unwrap();
        assert_eq!(decoded.permissions, SessionDelegationPermissions::Inherit);
        assert!(!decoded.cancel_with_turn);
        assert_eq!(decoded.limits.max_depth, None);
        assert_eq!(
            decoded.limits.max_active_children,
            DEFAULT_MAX_ACTIVE_DELEGATED_CHILDREN
        );
    }

    #[test]
    fn batches_are_bounded_and_unique() {
        let id = SessionId::new();
        assert!(validate_batch(&[]).is_err());
        assert!(validate_batch(&[id, id]).is_err());
        assert!(validate_batch(&[id]).is_ok());
        let many = (0..=MAX_DELEGATION_BATCH)
            .map(|_| SessionId::new())
            .collect::<Vec<_>>();
        assert!(validate_batch(&many).is_err());
        assert!(
            NativeWaitRequest {
                session_ids: vec![id],
                until: NativeWaitUntil::All,
                timeout_ms: MAX_DELEGATION_WAIT_MS + 1,
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn activity_wire_distinguishes_settled_from_idle() {
        use SessionActivityState as S;
        let wire = serde_json::json!(["idle", "settled"]);
        assert_eq!(serde_json::to_value([S::Idle, S::Settled]).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<Vec<S>>(wire).unwrap(),
            [S::Idle, S::Settled]
        );
    }

    #[test]
    fn attention_outranks_running_and_idle_is_settled() {
        use SessionActivityState as S;
        assert_eq!(
            NativeChildStatus::from_states(&[S::Running, S::PermissionWait]),
            NativeChildStatus::NeedsAttention
        );
        assert_eq!(
            NativeChildStatus::from_states(&[S::Queued]),
            NativeChildStatus::Running
        );
        assert_eq!(
            NativeChildStatus::from_states(&[S::Settled]),
            NativeChildStatus::Settled
        );
        assert_eq!(
            NativeChildStatus::from_states(&[S::Settled, S::Running]),
            NativeChildStatus::Running
        );
        assert_eq!(
            NativeChildStatus::from_states(&[S::Settled, S::Interrupted]),
            NativeChildStatus::Interrupted
        );
        assert_eq!(
            NativeChildStatus::from_states(&[S::Idle]),
            NativeChildStatus::Settled
        );
        assert_eq!(
            NativeChildStatus::from_states(&[S::Idle, S::Failed]),
            NativeChildStatus::Failed
        );
        assert_eq!(
            NativeChildStatus::from_states(&[]),
            NativeChildStatus::Unknown
        );
        assert!(!NativeChildStatus::Running.is_terminal_for_wait());
        assert!(!NativeChildStatus::Unknown.is_terminal_for_wait());
        assert!(NativeChildStatus::NeedsAttention.is_terminal_for_wait());
    }
}
