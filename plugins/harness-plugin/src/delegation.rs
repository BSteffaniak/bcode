//! Model-facing delegation shapes, and their execution for external children over the same
//! managed-session application boundary.
//!
//! A model supplies simple arguments, such as a prompt, an instance reference or an existing
//! child session ID, never a managed-session request. For an external child the plugin resolves
//! the configured instance, reads the child's exact retained
//! routing target through the host's delegated binding read, and derives every mutation
//! identity deterministically from the authenticated invocation and its normalized input.
//! Repeating the same invocation therefore reuses the same retained identities, so a lost
//! acknowledgement is reconciled by the host's canonical claims instead of replayed. A new
//! invocation never re-sends an uncertain mutation on its own; it reports the uncertainty.
//!
//! The host still admits every operation: delegated control is limited to the active tool
//! invocation of the child's immutable canonical parent, each mutation passes tool permission
//! policy, and native tool observations never invoke Bcode tools.

use std::collections::BTreeMap;

use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessControlRequest, HarnessExecutionEvent, HarnessInstance,
    HarnessInstanceCatalog, HarnessInteraction, HarnessInteractionKind, HarnessObservation,
    HarnessObservationKind, HarnessOpenRequest, HarnessPlacement, HarnessRequest,
    HarnessRequestKind, HarnessResponse, HarnessResponseValue, HarnessServiceResponse,
    HarnessServiceResponseKind, HarnessSessionTarget, HarnessSubmission,
    HarnessTerminalDisposition, MAX_HARNESS_ID_BYTES, MAX_HARNESS_OBSERVATIONS,
    MAX_HARNESS_TEXT_BYTES,
};
use bcode_plugin_sdk::InvocationHostPort;
use bcode_plugin_sdk::managed_session::{
    CallOperation, ManagedDelegationAgent, ManagedDelegationBinding,
    ManagedDelegationBindingRequest, ManagedDelegationHistoryRequest,
    ManagedDelegationHistoryResponse, ManagedSessionCall, contract::client,
};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;

/// Start a delegated child session and submit its first turn.
pub const DELEGATE_TOOL: &str = "harness.delegate";
/// Submit the next turn to an existing delegated child session.
pub const CONTINUE_TOOL: &str = "harness.continue";
/// Summarize a delegated child session's activity, latest result and pending interactions.
pub const RESULT_TOOL: &str = "harness.result";

/// What an agent reads that gave its child something to do.
const TOLD: &str = "The child runs in the background and its outcome is reported to you: go on with other work, or end your reply, and a message brings you back when the child finishes, fails or asks for something. Do not poll. Read its result with harness.result, answer its approvals and questions with harness.respond, and send follow-ups with harness.continue once it is settled.";

/// The delegation tools with no advanced `request_json` form that are offered for external as
/// well as Bcode children. The Bcode-only tools, which have none either, are not listed.
pub const SIMPLE_TOOLS: [&str; 3] = [DELEGATE_TOOL, CONTINUE_TOOL, RESULT_TOOL];

const MAX_LISTED_INSTANCES: usize = 16;
const HISTORY_PAGE: u16 = 64;
const MAX_HISTORY_PAGES: usize = 16;
const RESULT_PREVIEW_BYTES: usize = 4096;
const INTERACTION_PREVIEW_BYTES: usize = 512;
const MAX_PENDING: usize = 8;
const MAX_CHOICES: usize = 8;

/// Normalized simplified invocation. Unknown fields are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum SimpleInvocation {
    /// `harness.delegate`.
    Delegate(DelegateInput),
    /// `harness.continue`.
    Continue(ContinueInput),
    /// `harness.result`.
    Result(ResultInput),
    /// Simplified `harness.respond`.
    Respond(RespondInput),
    /// Simplified `harness.interrupt`.
    Interrupt(InterruptInput),
    /// `harness.wait` (Bcode children only).
    Wait(crate::native::WaitInput),
    /// `harness.context`.
    Context(crate::native::ContextInput),
    /// `harness.enqueue` (Bcode children only).
    Enqueue(crate::queue::EnqueueInput),
    /// `harness.queue`.
    Queue(crate::queue::QueueInput),
    /// `harness.dequeue`.
    Dequeue(crate::queue::DequeueInput),
    /// `harness.dispatch`.
    Dispatch(crate::queue::DispatchInput),
    /// `harness.ledger`.
    Ledger(crate::ledger::LedgerInput),
}

/// Delegate a self-contained task to a Bcode child or a configured external coding agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegateInput {
    /// `bcode` for a native Bcode child, or a configured external instance reference; the
    /// configured default external instance, else a Bcode child, when absent.
    #[serde(default)]
    pub instance_id: Option<String>,
    /// First turn submitted to the new child session.
    pub prompt: String,
    /// Bcode child only: title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Bcode child only: agent profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Bcode child only: model reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Bcode child only: absolute working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Bcode child only: whether `cwd` must be the top directory of an existing Git checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    /// Bcode child only: create a new worktree with this task name and run the child in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_name: Option<String>,
    /// Bcode child only: authorization policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<bcode_session_models::delegation::SessionDelegationPermissions>,
    /// Bcode child only: whether interrupting the delegating turn interrupts the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_with_turn: Option<bool>,
    /// Bcode child only: whether this session is notified of the child's outcomes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_parent: Option<bool>,
}

impl DelegateInput {
    /// Native-only options supplied with this input.
    #[must_use]
    pub fn native_options(&self) -> crate::native::NativeDelegateOptions {
        crate::native::NativeDelegateOptions {
            title: self.title.clone(),
            agent: self.agent.clone(),
            model: self.model.clone(),
            cwd: self.cwd.clone(),
            worktree: self.worktree,
            worktree_name: self.worktree_name.clone(),
            permissions: self.permissions,
            cancel_with_turn: self.cancel_with_turn,
            notify_parent: self.notify_parent,
        }
    }
}

/// Submit the next turn to an existing delegated child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinueInput {
    /// Delegated child session returned by `harness.delegate`.
    pub session_id: String,
    /// Next turn text.
    pub prompt: String,
    /// Bcode children only: hand the prompt to the running turn instead of queueing the next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer: Option<bool>,
}

/// Summarize a delegated child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultInput {
    /// Delegated child session returned by `harness.delegate`.
    pub session_id: String,
    /// Cursor returned by a previous `harness.result`; summarize only newer history.
    #[serde(default)]
    pub after: Option<String>,
}

/// Answer one pending child interaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RespondInput {
    /// Delegated child session.
    pub session_id: String,
    /// Pending interaction identity from `harness.result`.
    pub request_id: String,
    /// Approval decision for an approval request.
    #[serde(default)]
    pub approve: Option<bool>,
    /// Answer text for a question.
    #[serde(default)]
    pub answer: Option<String>,
    /// Optional choice identity for a question answer.
    #[serde(default)]
    pub choice_id: Option<String>,
    /// Why an approval request is declined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Bcode children only: one answer per question of a form with several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<QuestionAnswerInput>>,
}

/// The answer to one question of a child's form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionAnswerInput {
    /// Position of the question in the form, from zero.
    pub question_index: usize,
    /// Labels or values of the chosen options.
    #[serde(default)]
    pub selected: Vec<String>,
    /// Free text, where the question accepts it.
    #[serde(default)]
    pub custom: Option<String>,
}

/// Request interruption of a delegated child's active native turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptInput {
    /// Delegated child session.
    pub session_id: String,
}

/// Longest explanation of invalid arguments, in bytes.
const MAX_ARGUMENT_ERROR_BYTES: usize = 512;

/// Decode a tool's arguments, naming the field that is wrong and why.
fn arguments_of<T: serde::de::DeserializeOwned>(
    tool_name: &str,
    arguments: &Value,
) -> Result<T, String> {
    serde_path_to_error::deserialize(arguments).map_err(|error| {
        let path = error.path().to_string();
        let at = if path == "." {
            String::new()
        } else {
            format!(" at {path}")
        };
        bcode_session_models::delegation::bounded_single_line(
            &format!("invalid {tool_name} arguments{at}: {}", error.inner()),
            MAX_ARGUMENT_ERROR_BYTES,
        )
    })
}

/// Check the directory options of a Bcode child, by their tool names.
///
/// # Errors
///
/// * `worktree_name` with `cwd` or `worktree`, a relative `cwd`, or `worktree` without `cwd`.
pub fn validate_directory_options(
    cwd: Option<&str>,
    worktree: Option<bool>,
    worktree_name: Option<&str>,
) -> Result<(), String> {
    let worktree = worktree.unwrap_or(false);
    if worktree_name.is_some() && (cwd.is_some() || worktree) {
        return Err(
            "worktree_name creates a new worktree, so it cannot be combined with cwd or worktree"
                .into(),
        );
    }
    match cwd {
        Some(cwd) if !std::path::Path::new(cwd).is_absolute() => {
            Err("cwd must be an absolute path".into())
        }
        None if worktree => Err("worktree requires cwd, the existing checkout to use".into()),
        _ => Ok(()),
    }
}

/// Resolve a child's directory for the permission decision and return the path to declare when it
/// is outside `workspace`.
///
/// `cwd` becomes the canonical directory, so the child starts in the directory that was decided
/// about even when the given path goes through a symbolic link. One that cannot be resolved is
/// declared as given; starting the child refuses it.
fn bind_directory(cwd: &mut String, workspace: &std::path::Path) -> Option<String> {
    let directory = std::path::Path::new(cwd.as_str()).canonicalize().ok();
    if let Some(directory) = directory
        && let Some(text) = directory.to_str()
    {
        text.clone_into(cwd);
        if workspace
            .canonicalize()
            .is_ok_and(|workspace| directory.starts_with(workspace))
        {
            return None;
        }
    }
    Some(cwd.clone())
}

impl SimpleInvocation {
    /// Bind the directories named for Bcode children to canonical paths and return those outside
    /// the workspace, for the permission policy.
    pub fn bind_directories(&mut self, scope: &InvocationScope) -> Vec<String> {
        let workspace = std::path::Path::new(&scope.working_directory);
        match self {
            Self::Delegate(input) => input
                .cwd
                .iter_mut()
                .filter_map(|cwd| bind_directory(cwd, workspace))
                .collect(),
            Self::Enqueue(input) => input
                .tasks
                .iter_mut()
                .filter_map(|task| task.cwd.as_mut())
                .filter_map(|cwd| bind_directory(cwd, workspace))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Parse a simplified invocation for `tool_name`.
    ///
    /// Returns `Ok(None)` for advanced `request_json` invocations: those of respond/interrupt, and
    /// every invocation of the operations without a simplified form (start, inspect, followup).
    ///
    /// # Errors
    ///
    /// * Rejects unknown tools, unknown fields and malformed or oversized inputs.
    /// * Rejects respond inputs that do not choose exactly one of `approve`, `answer` or
    ///   `answers`.
    pub fn parse(tool_name: &str, arguments: &Value) -> Result<Option<Self>, String> {
        let invocation = match tool_name {
            DELEGATE_TOOL => Self::Delegate(arguments_of(tool_name, arguments)?),
            CONTINUE_TOOL => Self::Continue(arguments_of(tool_name, arguments)?),
            RESULT_TOOL => Self::Result(arguments_of(tool_name, arguments)?),
            "harness.respond" | "harness.interrupt" if arguments.get("request_json").is_some() => {
                return Ok(None);
            }
            "harness.respond" => Self::Respond(arguments_of(tool_name, arguments)?),
            "harness.interrupt" => Self::Interrupt(arguments_of(tool_name, arguments)?),
            crate::native::WAIT_TOOL => Self::Wait(arguments_of(tool_name, arguments)?),
            crate::native::CONTEXT_TOOL => Self::Context(arguments_of(tool_name, arguments)?),
            crate::queue::ENQUEUE_TOOL => Self::Enqueue(arguments_of(tool_name, arguments)?),
            crate::queue::QUEUE_TOOL => Self::Queue(arguments_of(tool_name, arguments)?),
            crate::queue::DEQUEUE_TOOL => Self::Dequeue(arguments_of(tool_name, arguments)?),
            crate::queue::DISPATCH_TOOL => Self::Dispatch(arguments_of(tool_name, arguments)?),
            crate::ledger::LEDGER_TOOL => {
                Self::Ledger(crate::ledger::LedgerInput::parse(arguments)?)
            }
            _ if tool_name
                .strip_prefix("harness.")
                .is_some_and(|name| crate::call::operation(name).is_some()) =>
            {
                return Ok(None);
            }
            _ => return Err("unknown harness tool".into()),
        };
        invocation.validate()?;
        Ok(Some(invocation))
    }

    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Delegate(input) => {
                if let Some(instance) = &input.instance_id {
                    identity(instance, "instance_id")?;
                }
                validate_directory_options(
                    input.cwd.as_deref(),
                    input.worktree,
                    input.worktree_name.as_deref(),
                )?;
                prompt(&input.prompt)
            }
            Self::Continue(input) => {
                session(&input.session_id)?;
                prompt(&input.prompt)
            }
            Self::Result(input) => {
                session(&input.session_id)?;
                input
                    .after
                    .as_deref()
                    .map_or(Ok(()), |cursor| identity(cursor, "after"))
            }
            Self::Respond(input) => {
                session(&input.session_id)?;
                identity(&input.request_id, "request_id")?;
                if input.answers.is_some() {
                    return if input.approve.is_none()
                        && input.answer.is_none()
                        && input.choice_id.is_none()
                    {
                        Ok(())
                    } else {
                        Err("supply exactly one of approve, answer or answers".into())
                    };
                }
                match (&input.approve, &input.answer, &input.choice_id) {
                    (Some(_), None, None) => Ok(()),
                    (None, Some(answer), choice) => {
                        if answer.len() > MAX_HARNESS_TEXT_BYTES {
                            return Err("answer exceeds bound".into());
                        }
                        choice
                            .as_deref()
                            .map_or(Ok(()), |choice| identity(choice, "choice_id"))
                    }
                    _ => Err("supply exactly one of approve or answer".into()),
                }
            }
            Self::Interrupt(input) => session(&input.session_id),
            Self::Wait(input) => input.validate(),
            Self::Context(input) => input.validate(),
            Self::Queue(_) => Ok(()),
            Self::Enqueue(input) => input.validate(),
            Self::Dequeue(input) => input.validate(),
            Self::Dispatch(input) => input.validate(),
            Self::Ledger(input) => input.validate(),
        }
    }

    /// Whether this invocation only reads (and drains observations); all others mutate.
    #[must_use]
    pub const fn read_only(&self) -> bool {
        match self {
            Self::Result(_) | Self::Wait(_) | Self::Context(_) | Self::Queue(_) => true,
            Self::Ledger(input) => input.read_only(),
            _ => false,
        }
    }
}

fn identity(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > MAX_HARNESS_ID_BYTES
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(format!("invalid {field}"));
    }
    Ok(())
}

fn session(value: &str) -> Result<(), String> {
    value
        .parse::<SessionId>()
        .map(drop)
        .map_err(|_| "session_id must be a delegated child session ID".to_owned())
}

fn prompt(value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err("prompt must not be empty".into());
    }
    if value.len() > MAX_HARNESS_TEXT_BYTES {
        return Err(format!(
            "prompt must be at most {MAX_HARNESS_TEXT_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Host-issued invocation context captured during side-effect-free preparation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvocationScope {
    /// Calling (parent) session; host admission independently authenticates it.
    pub parent_session_id: String,
    /// Host-selected canonical workspace of the calling session.
    pub working_directory: String,
}

impl InvocationScope {
    /// Read the host workspace context entry supplied to tool preparation.
    ///
    /// # Errors
    ///
    /// * Rejects missing, duplicated or unsupported workspace context entries.
    /// * Rejects contexts without a session identity or an absolute working directory.
    pub fn from_host_context(entries: &[bcode_tool::ToolHostContextEntry]) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Workspace {
            working_directory: String,
            workspace_id: Option<String>,
        }
        let mut found = entries
            .iter()
            .filter(|entry| entry.schema == bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA);
        let entry = found
            .next()
            .ok_or("delegation requires a session workspace")?;
        if found.next().is_some()
            || entry.schema_version != bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION
        {
            return Err("unsupported session workspace context".into());
        }
        let workspace: Workspace = serde_json::from_value(entry.payload.clone())
            .map_err(|_| "invalid session workspace context")?;
        let parent = workspace
            .workspace_id
            .filter(|id| id.parse::<SessionId>().is_ok())
            .ok_or("delegation requires a calling session")?;
        if !std::path::Path::new(&workspace.working_directory).is_absolute() {
            return Err("delegation requires an absolute session workspace".into());
        }
        Ok(Self {
            parent_session_id: parent,
            working_directory: workspace.working_directory,
        })
    }
}

/// Failure of one managed application call. Codes are fixed host strings, never native text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallFailure {
    /// The host refused or could not route the call.
    Host(String),
    /// The native delegation host refused the call with a bounded, single-line, host-authored
    /// detail. Only the native delegation interface produces it; managed external-session
    /// failures never carry native diagnostics.
    HostDetail {
        /// Fixed host code.
        code: String,
        /// Host-authored diagnostic, already bounded and single-line.
        detail: String,
    },
    /// The application answered with a typed harness failure.
    Harness(bcode_harness_models::HarnessFailure),
    /// The call was cancelled or its answer was lost; outcome is unknown.
    Unknown,
    /// The response did not satisfy the expected correlation or bounds.
    Invalid,
}

impl CallFailure {
    fn label(&self) -> String {
        match self {
            Self::Host(code) | Self::HostDetail { code, .. } => code.clone(),
            Self::Harness(failure) => serde_json::to_value(failure)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| "harness_failure".into()),
            Self::Unknown => "outcome_unknown".into(),
            Self::Invalid => "invalid_response".into(),
        }
    }

    /// Whether a mutation might have been delivered despite this failure.
    fn uncertain(&self) -> bool {
        match self {
            Self::Unknown | Self::Invalid => true,
            Self::Harness(failure) => *failure == bcode_harness_models::HarnessFailure::Uncertain,
            Self::Host(code) => matches!(
                code.as_str(),
                "managed_session_uncertain" | "managed_session_deadline"
            ),
            Self::HostDetail { .. } => false,
        }
    }
}

/// Model-facing tool outcome: bounded JSON text and an error flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Bounded JSON presented to the model.
    pub output: Value,
    /// Whether the model should treat this as a failed tool call.
    pub is_error: bool,
}

impl Outcome {
    pub(crate) const fn ok(output: Value) -> Self {
        Self {
            output,
            is_error: false,
        }
    }

    pub(crate) const fn error(output: Value) -> Self {
        Self {
            output,
            is_error: true,
        }
    }
}

/// Deterministic identity derivation over length-prefixed parts.
fn digest(parts: &[&str]) -> [u8; 32] {
    let mut hash = sha2::Sha256::new();
    hash.update(b"bcode.harness.delegation/v1");
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// UUID-shaped (version 8, RFC 4122 variant) identity derived from `parts`.
fn derived_uuid(parts: &[&str]) -> uuid::Uuid {
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest(parts)[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

fn derived_id(kind: &str, parts: &[&str]) -> String {
    format!("{kind}-{}", hex(&digest(parts)[..16]))
}

/// Retry-stable identity of `kind` derived from `parts`.
pub fn derived_key(kind: &str, parts: &[&str]) -> String {
    derived_id(kind, parts)
}

/// Retained identities for one delegation invocation.
#[allow(clippy::struct_field_names)] // Each field is a distinct protocol identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationIdentities {
    /// Child Bcode session identity.
    pub session_id: SessionId,
    /// Retained open mutation identity.
    pub open_id: String,
    /// Retained first submission identity.
    pub submission_id: String,
    /// Retained first submission attempt identity.
    pub attempt_id: String,
}

impl DelegationIdentities {
    /// Derive identities from the authenticated invocation and its normalized input.
    #[must_use]
    pub fn derive(
        scope: &InvocationScope,
        invocation_id: &str,
        instance_id: &str,
        prompt: &str,
    ) -> Self {
        let parts = [
            "delegate",
            scope.parent_session_id.as_str(),
            invocation_id,
            instance_id,
            prompt,
        ];
        Self {
            session_id: SessionId(derived_uuid(&parts)),
            open_id: derived_id("delegate-open", &parts),
            submission_id: derived_id("delegate-submit", &parts),
            attempt_id: derived_uuid(&[&parts[..], &["attempt"]].concat()).to_string(),
        }
    }
}

/// Resolve `requested` (or the default) against the plugin's configured instances.
///
/// # Errors
///
/// Rejects unconfigured, disabled or unknown instances without inspecting native state. For an
/// unknown one the error names those that exist.
pub fn resolve_instance(
    config: &Value,
    requested: Option<&str>,
) -> Result<HarnessInstance, String> {
    let catalog = crate::configuration::catalog_value(config)
        .map_err(|()| "no external coding agent instance is configured".to_owned())?;
    let reference = requested
        .or(catalog.default_instance.as_deref())
        .ok_or("no default external agent instance; pass instance_id")?;
    catalog.instances.get(reference).cloned().ok_or_else(|| {
        format!(
            "external agent instance {reference:?} is not configured. instance_id is one of: {}",
            listed_instances(&catalog)
        )
    })
}

/// Short description suffix listing configured instances, or `None` when none are enabled.
#[must_use]
pub fn configured_instances_summary(config: &Value) -> Option<String> {
    let catalog = crate::configuration::catalog_value(config).ok()?;
    (!catalog.instances.is_empty()).then(|| listed_instances(&catalog))
}

/// The configured instances by name, with their plugins, as far as a short text allows.
fn listed_instances(catalog: &HarnessInstanceCatalog) -> String {
    let mut names = catalog
        .instances
        .iter()
        .take(MAX_LISTED_INSTANCES)
        .map(|(reference, instance)| {
            let default = catalog.default_instance.as_deref() == Some(reference.as_str());
            format!(
                "{reference} ({}{})",
                instance.plugin_id,
                if default { ", default" } else { "" }
            )
        })
        .collect::<Vec<_>>();
    if catalog.instances.len() > MAX_LISTED_INSTANCES {
        names.push("...".into());
    }
    names.join(", ")
}

fn managed_request(child: Option<&str>, parent: Option<&str>, request: &HarnessRequest) -> Value {
    json!({
        "session_id": child,
        "harness": request,
        "parent_session_id": parent,
        "assistance_destination_session_id": null,
    })
}

/// Ask the host to perform `operation` as `payload` describes, once.
///
/// A mutation whose answer was lost is never repeated; the retained IDs reconcile it.
pub async fn harness_call(
    host: &InvocationHostPort,
    operation: CallOperation,
    payload: Value,
) -> Result<HarnessServiceResponse, CallFailure> {
    let payload =
        crate::call::validated_payload(operation, payload).map_err(|_| CallFailure::Invalid)?;
    let call: ManagedSessionCall =
        serde_json::from_value(payload).map_err(|_| CallFailure::Invalid)?;
    let request = call.harness.clone();
    let response = crate::call::managed(host, operation, call).await?;
    response
        .validate_for(&request)
        .map_err(|_| CallFailure::Invalid)?;
    if let HarnessServiceResponseKind::Failure { response: failure } = response.kind {
        return Err(CallFailure::Harness(failure));
    }
    Ok(response)
}

async fn binding(
    host: &InvocationHostPort,
    session_id: &str,
) -> Result<Option<ManagedDelegationBinding>, CallFailure> {
    let request = ManagedDelegationBindingRequest {
        session_id: session_id.to_owned(),
    };
    let ask = client::DelegatedBindingRequest { request };
    let response = crate::call::invoke::<client::DelegatedBindingEndpoint>(host, &ask).await?;
    response
        .validate_for(&ask.request)
        .map_err(|_| CallFailure::Invalid)?;
    Ok(response.binding)
}

async fn history(
    host: &InvocationHostPort,
    session_id: &str,
    after: Option<String>,
    limit: u16,
) -> Result<ManagedDelegationHistoryResponse, CallFailure> {
    let request = ManagedDelegationHistoryRequest {
        session_id: session_id.to_owned(),
        after,
        limit,
    };
    request.validate().map_err(|_| CallFailure::Invalid)?;
    let ask = client::DelegatedHistoryRequest { request };
    let history = crate::call::invoke::<client::DelegatedHistoryEndpoint>(host, &ask).await?;
    ask.request
        .validate_page(&history.page)
        .map_err(|_| CallFailure::Invalid)?;
    Ok(history)
}

fn failure_output(session_id: Option<&str>, stage: &str, failure: &CallFailure) -> Outcome {
    let hint = match failure {
        CallFailure::Harness(bcode_harness_models::HarnessFailure::Conflict) => {
            "The child may still be running or its state changed. Call harness.result and retry once it is settled."
        }
        CallFailure::Harness(bcode_harness_models::HarnessFailure::StaleGeneration) => {
            "The child moved to a newer generation. Call harness.result before retrying."
        }
        CallFailure::Host(code) if code.ends_with("stale_owner") => {
            "This session is not a delegated child of the current session, its agent ended when Bcode's daemon stopped, or another running Bcode has it. Call harness.result first: its work may be finished already, or still under way. Start another child with harness.delegate only for what is not."
        }
        CallFailure::Host(code) if code.ends_with("user_answers") => {
            "Nothing was approved: you may approve only what you could do yourself without asking the user. The request stays with the user; you may still decline it with a reason."
        }
        _ if failure.uncertain() => {
            "The outcome is unknown. Do not repeat this request with different input; call harness.result to check whether it took effect."
        }
        _ => "The request was not accepted.",
    };
    Outcome::error(json!({
        "session_id": session_id,
        "status": if failure.uncertain() { "uncertain" } else { "failed" },
        "stage": stage,
        "reason": failure.label(),
        "hint": hint,
    }))
}

/// Execute one simplified invocation against the managed application.
#[must_use]
pub async fn execute(
    host: &InvocationHostPort,
    scope: &InvocationScope,
    invocation_id: &str,
    invocation: &SimpleInvocation,
    instance: Option<&HarnessInstance>,
) -> Outcome {
    match invocation {
        SimpleInvocation::Delegate(input) => match instance {
            Some(instance) => delegate(host, scope, invocation_id, input, instance).await,
            None => Outcome::error(json!({"status":"failed","reason":"instance_unavailable"})),
        },
        SimpleInvocation::Continue(input) => {
            continue_child(host, scope, invocation_id, input).await
        }
        SimpleInvocation::Result(input) => result(host, input).await,
        SimpleInvocation::Respond(input) => respond(host, scope, invocation_id, input).await,
        SimpleInvocation::Interrupt(input) => interrupt(host, scope, invocation_id, input).await,
        SimpleInvocation::Wait(_)
        | SimpleInvocation::Context(_)
        | SimpleInvocation::Enqueue(_)
        | SimpleInvocation::Queue(_)
        | SimpleInvocation::Dequeue(_)
        | SimpleInvocation::Dispatch(_)
        | SimpleInvocation::Ledger(_) => Outcome::error(
            json!({"status":"failed","reason":"native_delegation_unavailable","hint":"Bcode child delegation is disabled."}),
        ),
    }
}

async fn delegate(
    host: &InvocationHostPort,
    scope: &InvocationScope,
    invocation_id: &str,
    input: &DelegateInput,
    instance: &HarnessInstance,
) -> Outcome {
    let ids =
        DelegationIdentities::derive(scope, invocation_id, &instance.instance_id, &input.prompt);
    let child = ids.session_id.to_string();
    // Reconcile an exact retry of this invocation from canonical state before any open.
    let target = match binding(host, &child).await {
        Ok(Some(existing)) => {
            if existing.instance != *instance {
                return failure_output(
                    Some(&child),
                    "reconcile",
                    &CallFailure::Harness(bcode_harness_models::HarnessFailure::Conflict),
                );
            }
            match existing.target {
                // Confirmation only follows native receipt of the first user input: the first
                // turn was delivered. Never re-send it under a different target.
                HarnessSessionTarget::Confirmed { .. } => {
                    return Outcome::ok(json!({
                        "session_id": child,
                        "instance_id": instance.instance_id,
                        "status": "already_submitted",
                        "submission_id": ids.submission_id,
                        "next": TOLD,
                    }));
                }
                prepared @ HarnessSessionTarget::Prepared { .. } => prepared,
            }
        }
        Ok(None) => {
            let request = HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: ids.open_id.clone(),
                instance: instance.clone(),
                kind: HarnessRequestKind::Open {
                    request: HarnessOpenRequest {
                        context: None,
                        open_id: ids.open_id.clone(),
                        session_id: child.clone(),
                        generation: 1,
                        working_directory: scope.working_directory.clone(),
                        resume: None,
                        parent_assistance: None,
                        bridged_tools: Vec::new(),
                    },
                },
            };
            let payload = managed_request(Some(&child), Some(&scope.parent_session_id), &request);
            match harness_call(host, CallOperation::Start, payload).await {
                Ok(HarnessServiceResponse {
                    kind: HarnessServiceResponseKind::Prepared { response: prepared },
                    ..
                }) => HarnessSessionTarget::Prepared { session: prepared },
                Ok(HarnessServiceResponse {
                    kind: HarnessServiceResponseKind::Opened { response: binding },
                    ..
                }) => HarnessSessionTarget::Confirmed { session: binding },
                Ok(_) => return failure_output(Some(&child), "open", &CallFailure::Invalid),
                Err(failure) => return failure_output(Some(&child), "open", &failure),
            }
        }
        Err(failure) => return failure_output(Some(&child), "reconcile", &failure),
    };
    match submit(
        host,
        &child,
        target,
        instance,
        &ids.submission_id,
        &ids.attempt_id,
        &input.prompt,
    )
    .await
    {
        Ok(()) => Outcome::ok(json!({
            "session_id": child,
            "instance_id": instance.instance_id,
            "status": "submitted",
            "submission_id": ids.submission_id,
            "next": TOLD,
        })),
        Err(failure) => failure_output(Some(&child), "submit", &failure),
    }
}

async fn submit(
    host: &InvocationHostPort,
    child: &str,
    target: HarnessSessionTarget,
    instance: &HarnessInstance,
    submission_id: &str,
    attempt_id: &str,
    text: &str,
) -> Result<(), CallFailure> {
    let generation = target.generation();
    let request = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: submission_id.to_owned(),
        instance: instance.clone(),
        kind: HarnessRequestKind::Submit {
            target,
            submission: HarnessSubmission {
                submission_id: submission_id.to_owned(),
                attempt_id: attempt_id.to_owned(),
                session_id: child.to_owned(),
                generation,
                text: text.to_owned(),
                placement: HarnessPlacement::NextTurn,
            },
        },
    };
    let payload = managed_request(Some(child), None, &request);
    match harness_call(host, CallOperation::Followup, payload).await? {
        HarnessServiceResponse {
            kind: HarnessServiceResponseKind::Receipt { .. },
            ..
        } => Ok(()),
        _ => Err(CallFailure::Invalid),
    }
}

/// An external agent has no form of the option `field`; nothing was sent.
fn native_only(child: &str, field: &str) -> Outcome {
    Outcome::error(json!({
        "session_id": child, "status": "failed", "reason": "not_a_bcode_child",
        "hint": format!("`{field}` works only for Bcode children. Repeat the call without it."),
    }))
}

async fn continue_child(
    host: &InvocationHostPort,
    scope: &InvocationScope,
    invocation_id: &str,
    input: &ContinueInput,
) -> Outcome {
    let child = input.session_id.as_str();
    if input.steer == Some(true) {
        return native_only(child, "steer");
    }
    // Commit any pending native observations first so a just-confirmed binding is current.
    if let Err(failure) = history(host, child, None, 1).await {
        return failure_output(Some(child), "observe", &failure);
    }
    let existing = match binding(host, child).await {
        Ok(Some(existing)) => existing,
        Ok(None) => {
            return Outcome::error(json!({
                "session_id": child, "status": "failed", "reason": "unknown_session",
                "hint": "Use the session_id returned by harness.delegate.",
            }));
        }
        Err(failure) => return failure_output(Some(child), "binding", &failure),
    };
    let parts = [
        "continue",
        scope.parent_session_id.as_str(),
        invocation_id,
        child,
        input.prompt.as_str(),
    ];
    let submission_id = derived_id("delegate-continue", &parts);
    let attempt_id = derived_uuid(&[&parts[..], &["attempt"]].concat()).to_string();
    match submit(
        host,
        child,
        existing.target,
        &existing.instance,
        &submission_id,
        &attempt_id,
        &input.prompt,
    )
    .await
    {
        Ok(()) => Outcome::ok(json!({
            "session_id": child,
            "status": "submitted",
            "submission_id": submission_id,
            "next": TOLD,
        })),
        Err(failure) => failure_output(Some(child), "submit", &failure),
    }
}

async fn respond(
    host: &InvocationHostPort,
    scope: &InvocationScope,
    invocation_id: &str,
    input: &RespondInput,
) -> Outcome {
    let child = input.session_id.as_str();
    if input.answers.is_some() {
        return native_only(child, "answers");
    }
    let existing = match binding(host, child).await {
        Ok(Some(existing)) => existing,
        Ok(None) => {
            return Outcome::error(
                json!({"session_id": child, "status": "failed", "reason": "unknown_session"}),
            );
        }
        Err(failure) => return failure_output(Some(child), "binding", &failure),
    };
    let value = match (&input.approve, &input.answer) {
        (Some(approved), _) => HarnessResponseValue::Approval {
            approved: *approved,
            reason: input.reason.clone(),
        },
        (None, Some(text)) => HarnessResponseValue::Answer {
            choice_id: input.choice_id.clone(),
            text: text.clone(),
        },
        (None, None) => {
            return Outcome::error(json!({"status":"failed","reason":"invalid_request"}));
        }
    };
    let encoded = serde_json::to_string(&value).unwrap_or_default();
    let response_id = derived_id(
        "delegate-respond",
        &[
            "respond",
            scope.parent_session_id.as_str(),
            invocation_id,
            child,
            input.request_id.as_str(),
            encoded.as_str(),
        ],
    );
    let generation = existing.target.generation();
    let request = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: response_id.clone(),
        instance: existing.instance,
        kind: HarnessRequestKind::Respond {
            target: existing.target,
            response: HarnessResponse {
                response_id,
                request_id: input.request_id.clone(),
                session_id: child.to_owned(),
                generation,
                value,
            },
        },
    };
    let result = harness_call(
        host,
        CallOperation::Respond,
        managed_request(Some(child), None, &request),
    )
    .await;
    match result {
        Ok(_) => Outcome::ok(json!({
            "session_id": child,
            "request_id": input.request_id,
            "status": "acknowledged",
            "next": TOLD,
        })),
        Err(failure) => failure_output(Some(child), "respond", &failure),
    }
}

async fn interrupt(
    host: &InvocationHostPort,
    scope: &InvocationScope,
    invocation_id: &str,
    input: &InterruptInput,
) -> Outcome {
    let child = input.session_id.as_str();
    let existing = match binding(host, child).await {
        Ok(Some(existing)) => existing,
        Ok(None) => {
            return Outcome::error(
                json!({"session_id": child, "status": "failed", "reason": "unknown_session"}),
            );
        }
        Err(failure) => return failure_output(Some(child), "binding", &failure),
    };
    let mutation_id = derived_id(
        "delegate-interrupt",
        &[
            "interrupt",
            scope.parent_session_id.as_str(),
            invocation_id,
            child,
        ],
    );
    let request = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: mutation_id.clone(),
        instance: existing.instance,
        kind: HarnessRequestKind::Interrupt {
            request: HarnessControlRequest {
                target: existing.target,
                mutation_id,
                expected_submission_id: None,
            },
        },
    };
    let result = harness_call(
        host,
        CallOperation::Interrupt,
        managed_request(Some(child), None, &request),
    )
    .await;
    match result {
        Ok(_) => Outcome::ok(json!({
            "session_id": child,
            "status": "interrupt_requested",
            "note": "It may still run. You are told when it stopped.",
        })),
        Err(failure) => failure_output(Some(child), "interrupt", &failure),
    }
}

async fn result(host: &InvocationHostPort, input: &ResultInput) -> Outcome {
    let child = input.session_id.as_str();
    let mut summary = Summary::default();
    let mut cursor = input.after.clone();
    let mut more = false;
    for page_index in 0..MAX_HISTORY_PAGES {
        let history = match history(host, child, cursor.clone(), HISTORY_PAGE).await {
            Ok(history) => history,
            Err(failure) => return failure_output(Some(child), "history", &failure),
        };
        let page = history.page;
        // Canonical history pages end at committed batch boundaries (possibly empty batches)
        // before `limit`; only an unchanged cursor marks the current end of history.
        for observation in &page.observations {
            summary.observe(observation);
        }
        summary.agent = Some(history.agent);
        summary.last_turn_over = history.last_turn_over;
        let advanced = page.next_after.is_some() && page.next_after != cursor;
        if page.next_after.is_some() {
            cursor.clone_from(&page.next_after);
        }
        if !advanced {
            break;
        }
        more = page_index + 1 == MAX_HISTORY_PAGES;
    }
    if more && summary.is_gone() {
        // What was read so far does not tell how it ended.
        summary.agent = None;
    }
    let mut output = summary.present();
    output["session_id"] = json!(child);
    output["cursor"] = json!(cursor);
    output["more"] = json!(more);
    Outcome::ok(output)
}

#[derive(Default)]
struct Summary {
    /// The latest submission start or terminal fact observed.
    last_lifecycle: Option<Lifecycle>,
    terminal_output: Option<String>,
    result_text: Option<String>,
    text_tail: String,
    pending: BTreeMap<String, (usize, HarnessInteraction)>,
    order: usize,
    status: Option<bcode_harness_models::HarnessExecutionStatus>,
    observations: usize,
    /// Where the agent is.
    agent: Option<ManagedDelegationAgent>,
    /// Whether the last turn of an agent that is not here is over, if known.
    last_turn_over: Option<bool>,
}

#[derive(Clone, Copy)]
enum Lifecycle {
    Started,
    Terminal(HarnessTerminalDisposition),
}

impl Summary {
    fn observe(&mut self, observation: &HarnessObservation) {
        self.order += 1;
        self.observations += 1;
        let progressed = match &observation.kind {
            HarnessObservationKind::SubmissionAccepted { .. }
            | HarnessObservationKind::SubmissionConsumed { .. } => {
                if !matches!(self.last_lifecycle, Some(Lifecycle::Started)) {
                    self.text_tail.clear();
                    self.result_text = None;
                    self.terminal_output = None;
                }
                self.last_lifecycle = Some(Lifecycle::Started);
                false
            }
            HarnessObservationKind::Execution {
                event:
                    HarnessExecutionEvent::SubmissionTerminal {
                        disposition,
                        output,
                        ..
                    },
            } => {
                self.last_lifecycle = Some(Lifecycle::Terminal(*disposition));
                self.terminal_output.clone_from(output);
                true
            }
            HarnessObservationKind::Text { text, .. } => {
                append_tail(&mut self.text_tail, text);
                true
            }
            HarnessObservationKind::Result { text } => {
                self.result_text = Some(text.clone());
                true
            }
            HarnessObservationKind::Interaction { interaction } => {
                if self.pending.len() < MAX_PENDING {
                    self.pending.insert(
                        interaction.request_id.clone(),
                        (self.order, interaction.clone()),
                    );
                }
                false
            }
            HarnessObservationKind::InteractionWithdrawn { request_id } => {
                self.pending.remove(request_id);
                false
            }
            HarnessObservationKind::Status { status } => {
                self.status = Some(status.clone());
                false
            }
            HarnessObservationKind::ToolResult { .. }
            | HarnessObservationKind::SubmissionResultObserved { .. }
            | HarnessObservationKind::NativeTurnTerminal { .. }
            | HarnessObservationKind::Settlement { .. } => true,
            _ => false,
        };
        // Native output after a request means the native side continued past it: the request
        // was answered or abandoned. Responses are host-validated, so this is advisory only.
        if progressed {
            let order = self.order;
            self.pending.retain(|_, (seen, _)| *seen > order);
        }
    }

    /// What the child does now. One whose agent is gone neither works nor waits for an answer. It
    /// is `stopped` only when its last turn has no end, as work that is over must not be done again.
    fn activity(&self) -> &'static str {
        let activity = self.last_activity();
        if !self.is_gone() {
            return activity;
        }
        match (self.last_turn_over, activity) {
            (Some(false), _) | (None, "running" | "needs_attention") => "stopped",
            (Some(true), "running" | "needs_attention") => "idle",
            _ => activity,
        }
    }

    fn is_gone(&self) -> bool {
        self.agent == Some(ManagedDelegationAgent::Gone)
    }

    fn last_activity(&self) -> &'static str {
        use bcode_harness_models::{HarnessActivity, HarnessAttention};
        if !self.pending.is_empty() {
            return "needs_attention";
        }
        match self.last_lifecycle {
            Some(Lifecycle::Terminal(HarnessTerminalDisposition::Completed)) => return "settled",
            Some(Lifecycle::Terminal(HarnessTerminalDisposition::Interrupted)) => {
                return "interrupted";
            }
            Some(Lifecycle::Terminal(HarnessTerminalDisposition::Failed)) => return "failed",
            Some(Lifecycle::Started) => return "running",
            None => {}
        }
        match &self.status {
            Some(status)
                if matches!(
                    status.attention,
                    HarnessAttention::Approval | HarnessAttention::Question
                ) =>
            {
                "needs_attention"
            }
            Some(status) => match status.activity {
                HarnessActivity::Running => "running",
                HarnessActivity::Idle | HarnessActivity::Settled => "idle",
                HarnessActivity::Interrupted => "interrupted",
                HarnessActivity::Unknown => "unknown",
            },
            None if self.observations == 0 => "no_new_activity",
            None => "running",
        }
    }

    fn present(&self) -> Value {
        let latest = self
            .terminal_output
            .as_deref()
            .or(self.result_text.as_deref())
            .or_else(|| (!self.text_tail.is_empty()).then_some(self.text_tail.as_str()))
            .map(|text| preview(text, RESULT_PREVIEW_BYTES));
        let pending = self
            .pending
            .values()
            .filter(|_| !self.is_gone())
            .map(|(_, interaction)| {
                json!({
                    "request_id": interaction.request_id,
                    "kind": match interaction.kind {
                        HarnessInteractionKind::Approval => "approval",
                        HarnessInteractionKind::Question => "question",
                        HarnessInteractionKind::Assistance => "assistance",
                    },
                    "prompt": preview(&interaction.prompt, INTERACTION_PREVIEW_BYTES),
                    "tool_name": interaction.tool_name,
                    "input_preview": interaction.input_preview.as_deref().map(|text| preview(text, INTERACTION_PREVIEW_BYTES)),
                    "choices": interaction.choices.iter().take(MAX_CHOICES).map(|choice| json!({
                        "choice_id": choice.choice_id,
                        "label": preview(&choice.label, INTERACTION_PREVIEW_BYTES),
                    })).collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>();
        let elsewhere = self.agent == Some(ManagedDelegationAgent::Elsewhere);
        let hint = match self.activity() {
            "no_new_activity" if elsewhere && self.last_turn_over == Some(true) => {
                "Another running Bcode has this child, or may still have it, so it can only be read from here. Its last turn is over, so there is nothing to wait for: call harness.result without after to see its final result."
            }
            _ if elsewhere && self.last_turn_over == Some(true) => {
                "Another running Bcode has this child, or may still have it, so it can only be read from here. Its last turn is over: this result is final, and there is nothing to wait for."
            }
            _ if elsewhere => {
                "Another running Bcode has this child, or may still have it, so it can only be read from here. Do not start its work again. Look once more later with harness.result, passing cursor as after. If nothing has changed then, tell the user instead of asking on."
            }
            "no_new_activity" | "unknown" if self.is_gone() => {
                "The agent ended when Bcode's daemon stopped, so nothing more will come. Call harness.result without after to see what it did. Only the user can bring it back, with a message to it."
            }
            "needs_attention" => {
                "Answer each pending request with harness.respond (approve for approvals, answer for questions)."
            }
            "stopped" => {
                "The agent ended when Bcode's daemon stopped, before its turn was over. Look at what it left, then start another child with harness.delegate. Only the user can bring this one back, with a message to it."
            }
            "running" | "no_new_activity" | "unknown" => {
                "You are told when the child finishes, fails or asks for something, so do not ask for that. Call harness.result again only for what it does meanwhile, passing cursor as after to read only newer activity."
            }
            _ if self.is_gone() => {
                "The agent ended when Bcode's daemon stopped. If more work is needed, start another child with harness.delegate; only the user can bring this one back, with a message to it."
            }
            _ => "Send a follow-up with harness.continue if more work is needed.",
        };
        json!({
            "activity": self.activity(),
            "latest_result": latest,
            "pending": pending,
            "observations": self.observations,
            "hint": hint,
        })
    }
}

fn append_tail(tail: &mut String, text: &str) {
    tail.push_str(text);
    if tail.len() > RESULT_PREVIEW_BYTES * 2 {
        let mut start = tail.len() - RESULT_PREVIEW_BYTES;
        while !tail.is_char_boundary(start) {
            start += 1;
        }
        tail.drain(..start);
    }
}

/// Bounded UTF-8 preview keeping the tail, where native results usually conclude.
fn preview(text: &str, maximum: usize) -> String {
    if text.len() <= maximum {
        return text.to_owned();
    }
    let mut start = text.len() - maximum;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

/// Ensure the history page size requested never exceeds the protocol's observation bound.
const _: () = assert!(HISTORY_PAGE as usize <= MAX_HARNESS_OBSERVATIONS);

#[cfg(test)]
mod tests;
