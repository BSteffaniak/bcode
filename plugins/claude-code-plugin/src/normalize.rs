//! Native protocol normalization.
//!
//! Raw native frames never reach the host. Assistant text, reasoning, tool inputs and
//! tool outputs leave only as bounded, untrusted display content that never dispatches or
//! authorizes a Bcode tool.
#[path = "normalize_display.rs"]
pub mod display;
#[path = "normalizer_retention.rs"]
mod retention;

use bcode_claude_code::{CallbackRequest, CallbackResponse, Event, NativeMessage, Settlement};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessActivity, HarnessApprovalInput, HarnessAssistanceGrant,
    HarnessAttention, HarnessChoice, HarnessCompleteness, HarnessConnectivity, HarnessContinuation,
    HarnessContractError, HarnessExecutionStatus, HarnessInteraction, HarnessInteractionKind,
    HarnessObservation, HarnessObservationKind, HarnessResponse, HarnessResponseValue,
    HarnessSessionBinding, HarnessSessionTarget, HarnessSubmission, HarnessUsageLimit,
    MAX_HARNESS_APPROVAL_INPUT_BYTES, MAX_HARNESS_ID_BYTES, MAX_HARNESS_ITEMS,
    MAX_HARNESS_TEXT_BYTES,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Maximum host-denied native tool IDs tracked for deduplicating echoed refusal frames.
const MAX_HOST_DENIED_TOOLS: usize = 256;

/// Per-process transient state; never a recovery journal or execution authority.
pub struct Normalizer {
    pub target: HarnessSessionTarget,
    pub open_id: String,
    sequence: u64,
    pub pending: BTreeMap<String, (HarnessInteraction, CallbackRequest)>,
    /// Reserved for verified submission acceptance; raw message IDs cannot set it.
    pub turn_id: Option<String>,
    pub submitted: bool,
    /// Populated exclusively from a host-admitted open scope.
    /// Native protocol input never writes this field.
    pub assistance_grant: Option<HarnessAssistanceGrant>,
    pending_grants: BTreeMap<String, HarnessAssistanceGrant>,
    attribution: crate::attribution::Producer,
    staging: retention::Staging,
    execution: crate::execution::Tracker,
    /// Transient partial-message text; never retained or digested.
    live: crate::live::LiveBuffer,
    blocks: display::BlockNumbering,
    /// Latest native model identity (system init or assistant message) for usage.
    model: Option<String>,
    /// Last cumulative `total_cost_usd` (in micros) this process reported. Claude reports a
    /// running process total on every result; usage observations carry only the increment.
    reported_cost_micros: Option<u64>,
    /// Kinds of skipped native frames already reported, so each is reported once.
    skipped_reported: std::collections::BTreeSet<String>,
    /// Whether to say, once, that an API key is what this process signs in with. A key in the
    /// environment outranks the user's subscription and is billed separately.
    pub report_api_key: bool,
    pub(super) sign_in: Option<crate::sign_ins::Selection>,
    /// Whether a closed permission stream diagnostic has already been emitted for this process.
    permission_stream: PermissionStreamState,
    /// Native `tool_use_id`s already denied by the host via `PreToolUse` verdicts, so echoed
    /// denial tool results do not emit duplicate `ToolPermissionRefused` signals.
    host_denied_tools: BTreeSet<String>,
    host_denied_tool_order: VecDeque<String>,
    /// Kind and description of running background tasks, by native task id.
    task_descriptions: BTreeMap<String, (&'static str, String)>,
    turn: NativeTurn,
    /// The usage limit that is reached, as Claude Code said last.
    rejected_limit: Option<HarnessUsageLimit>,
    /// Whether it said so since the last result.
    limit_is_new: bool,
}

/// Whether a closed permission stream has already been reported for this native process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionStreamState {
    Open,
    ClosedReported,
}

/// The turns of the agent itself, by its own markers and output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeTurn {
    /// Nothing told yet.
    Unknown,
    /// The native side said that it is idle.
    Resting,
    /// A turn runs.
    Running,
    /// A turn ended, but the native side is not idle: another turn follows, or sub-agents work.
    Between,
}

impl Normalizer {
    #[cfg(test)]
    pub fn new(binding: HarnessSessionBinding) -> Self {
        Self::with_target(
            HarnessSessionTarget::Confirmed { session: binding },
            "confirmed-open".into(),
        )
    }
    pub const fn with_target(target: HarnessSessionTarget, open_id: String) -> Self {
        Self {
            target,
            open_id,
            sequence: 0,
            pending: BTreeMap::new(),
            turn_id: None,
            submitted: false,
            assistance_grant: None,
            pending_grants: BTreeMap::new(),
            attribution: crate::attribution::Producer::new(),
            staging: retention::Staging::new(),
            execution: crate::execution::Tracker::new(),
            live: crate::live::LiveBuffer::new(),
            blocks: display::BlockNumbering::new(),
            model: None,
            reported_cost_micros: None,
            skipped_reported: std::collections::BTreeSet::new(),
            report_api_key: false,
            sign_in: None,
            permission_stream: PermissionStreamState::Open,
            host_denied_tools: BTreeSet::new(),
            host_denied_tool_order: VecDeque::new(),
            task_descriptions: BTreeMap::new(),
            turn: NativeTurn::Unknown,
            rejected_limit: None,
            limit_is_new: false,
        }
    }
    /// The native activity that `event` tells of the agent's own turns, if any.
    ///
    /// Claude Code marks `running` and `idle`, whether or not settlement can be verified. The
    /// markers alone leave two gaps, both seen with 2.1.358: while a sub-agent works there is no
    /// `idle` between the agent's turns, so only its output tells that the next one began, and
    /// after a sub-agent got an answer it asked for, `running` follows although no turn runs.
    fn turn_activity(&mut self, event: &Event) -> Option<HarnessActivity> {
        match event {
            Event::Message(NativeMessage::System(value))
                if value.get("subtype").and_then(Value::as_str)
                    == Some("session_state_changed") =>
            {
                match value.get("state").and_then(Value::as_str)? {
                    "idle" => {
                        self.turn = NativeTurn::Resting;
                        Some(HarnessActivity::Idle)
                    }
                    // Something waits no longer, which can be what kept a message out.
                    "running" if self.turn == NativeTurn::Between => Some(HarnessActivity::Unknown),
                    "running" => {
                        self.turn = NativeTurn::Running;
                        Some(HarnessActivity::Running)
                    }
                    _ => None,
                }
            }
            Event::Message(NativeMessage::Result(_)) => {
                self.turn = NativeTurn::Between;
                None
            }
            Event::Message(NativeMessage::Assistant(value) | NativeMessage::Stream(value))
                if matches!(self.turn, NativeTurn::Resting | NativeTurn::Between)
                    && bcode_claude_code::begins_turn(value) =>
            {
                self.turn = NativeTurn::Running;
                Some(HarnessActivity::Running)
            }
            _ => None,
        }
    }
    /// Whether transient live updates wait for the next observe page.
    pub fn live_pending(&self) -> bool {
        self.live.is_pending()
    }
    /// Whether pending live text is close enough to its bounds that coalescing longer would
    /// risk dropping deltas.
    pub fn live_near_capacity(&self) -> bool {
        self.live.near_capacity()
    }
    /// Whether pending live text should flush immediately (first token after idle).
    pub fn live_should_flush_immediately(&self) -> bool {
        self.live.should_flush_immediately()
    }
    /// The whole inputs of the approvals among `observations` that still wait and whose preview is
    /// shortened, so that the host's rules judge what would run. One that does not fit is left out,
    /// and its approval is then the user's to answer.
    pub fn approval_inputs(
        &self,
        observations: &[HarnessObservation],
    ) -> Vec<HarnessApprovalInput> {
        let mut room = MAX_HARNESS_APPROVAL_INPUT_BYTES;
        observations
            .iter()
            .filter_map(|observation| {
                let HarnessObservationKind::Interaction { interaction } = &observation.kind else {
                    return None;
                };
                let (_, CallbackRequest::CanUseTool { input, .. }) =
                    self.pending.get(&interaction.request_id)?
                else {
                    return None;
                };
                if interaction.kind != HarnessInteractionKind::Approval
                    || interaction
                        .input_preview
                        .as_deref()
                        .is_some_and(|preview| serde_json::from_str::<Value>(preview).is_ok())
                {
                    return None;
                }
                let input_json = serde_json::to_string(input).ok()?;
                // Measured as the page is, where the text is escaped once more.
                let size = serde_json::to_string(&input_json).ok()?.len();
                room = room.checked_sub(size)?;
                Some(HarnessApprovalInput {
                    request_id: interaction.request_id.clone(),
                    input_json,
                })
            })
            .take(MAX_HARNESS_ITEMS)
            .collect()
    }
    /// Take pending live updates for one page; they are never offered twice.
    pub fn take_live(&mut self) -> Vec<bcode_harness_models::HarnessLiveUpdate> {
        self.live.take()
    }
    /// Record transient live text from a partial-message frame before staging.
    fn observe_live(&mut self, event: &Event) {
        if let Event::Message(NativeMessage::Stream(value)) = event {
            self.live.stream_event(value);
        }
    }
    pub fn confirmation(
        &mut self,
        native_id: &str,
    ) -> Result<Vec<HarnessObservation>, HarnessContractError> {
        let HarnessSessionTarget::Prepared { session: prepared } = &self.target else {
            if let HarnessSessionTarget::Confirmed { session: binding } = &self.target
                && binding.native_session_id != native_id
            {
                return Err(HarnessContractError::WrongOwner);
            }
            return Ok(Vec::new());
        };
        let binding = HarnessSessionBinding {
            schema_version: HARNESS_SCHEMA_VERSION,
            session_id: prepared.session_id.clone(),
            instance_id: prepared.instance_id.clone(),
            native_session_id: native_id.into(),
            native_version: prepared.native_version.clone(),
            generation: prepared.generation,
        };
        self.target.validate_confirmation(&self.open_id, &binding)?;
        self.target = HarnessSessionTarget::Confirmed {
            session: binding.clone(),
        };
        Ok(self
            .observation(HarnessObservationKind::BindingConfirmed {
                open_id: self.open_id.clone(),
                binding,
            })
            .into_iter()
            .collect())
    }
    /// Record a native `tool_use_id` whose `PreToolUse` hook was already denied by the host so
    /// the subsequent echoed denial frame does not emit a duplicate `ToolPermissionRefused` signal.
    pub fn record_host_denied_tool(&mut self, tool_use_id: String) {
        if self.host_denied_tools.contains(&tool_use_id) {
            return;
        }
        if self.host_denied_tool_order.len() >= MAX_HOST_DENIED_TOOLS
            && let Some(oldest) = self.host_denied_tool_order.pop_front()
        {
            self.host_denied_tools.remove(&oldest);
        }
        self.host_denied_tools.insert(tool_use_id.clone());
        self.host_denied_tool_order.push_back(tool_use_id);
    }

    pub(super) fn observation(
        &mut self,
        kind: HarnessObservationKind,
    ) -> Option<HarnessObservation> {
        self.sequence = self.sequence.checked_add(1)?;
        let native_correlations = match &kind {
            HarnessObservationKind::Execution { event } => {
                self.execution.native_correlations(event)
            }
            HarnessObservationKind::Interaction { interaction } => self
                .pending
                .get(&interaction.request_id)
                .and_then(|(_, request)| match request {
                    CallbackRequest::CanUseTool { tool_use_id, .. } => tool_use_id.as_deref(),
                    _ => None,
                })
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= MAX_HARNESS_ID_BYTES
                        && id.trim() == *id
                        && !id.chars().any(char::is_control)
                })
                .map_or_default(|id| vec![id.to_owned()]),
            _ => Vec::new(),
        };
        let observation = HarnessObservation {
            observation_id: format!("claude:{}:{}", self.target.generation(), self.sequence),
            session_id: self.target.session_id().to_owned(),
            generation: self.target.generation(),
            native_correlations,
            completeness: HarnessCompleteness::Complete,
            kind,
        };
        observation.validate().ok()?;
        if let HarnessObservationKind::Execution { event } = &observation.kind {
            self.execution.published(event, &observation.observation_id);
        }
        Some(observation)
    }
    pub fn acknowledge_execution(&mut self, observation: &str) {
        self.execution.acknowledge(observation);
    }
    pub fn retire_acknowledged(&mut self) -> Vec<bcode_harness_models::HarnessAttemptIdentity> {
        let mut retired = self.execution.retire_canonical_attempts();
        retired.extend(self.execution.retire_completed());
        self.attribution.retire(&retired);
        retired
    }
    #[must_use]
    #[cfg(test)]
    pub fn retained_attribution(&self) -> &[crate::RetainedAttribution] {
        self.attribution.evidence()
    }
    pub const fn configure_execution(&mut self, supported: bool, fresh: bool) {
        self.execution.configure(supported, fresh);
    }
    pub fn retain_submission(
        &mut self,
        submission: &HarnessSubmission,
    ) -> Result<bcode_claude_code::SubmissionUuid, HarnessContractError> {
        if submission.session_id != self.target.session_id()
            || submission.generation != self.target.generation()
        {
            return Err(HarnessContractError::WrongOwner);
        }
        self.execution.check_retain()?;
        self.attribution.retain(submission).and_then(|uuid| {
            self.execution
                .retain(bcode_harness_models::HarnessAttemptIdentity {
                    submission_id: submission.submission_id.clone(),
                    attempt_id: submission.attempt_id.clone(),
                })?;
            Ok(uuid)
        })
    }
    /// Undo [`Self::retain_submission`]: the submission was never sent. `submitted` and `turn_id`
    /// are what they were before it.
    pub fn forget_submission(
        &mut self,
        submission: &HarnessSubmission,
        (submitted, turn_id): (bool, Option<String>),
    ) {
        self.submitted = submitted;
        self.turn_id = self.turn_id.take().or(turn_id);
        let attempt = bcode_harness_models::HarnessAttemptIdentity {
            submission_id: submission.submission_id.clone(),
            attempt_id: submission.attempt_id.clone(),
        };
        self.attribution.retire(std::slice::from_ref(&attempt));
        self.execution.forget(&attempt);
    }
    fn event_ready(&mut self, event: Event) -> Vec<HarnessObservation> {
        let kinds = match self.execution.event(&event) {
            Ok(events) => events
                .into_iter()
                .map(|event| HarnessObservationKind::Execution { event })
                .collect::<Vec<_>>(),
            Err(_) => return self.gap(),
        };
        self.normalize(event, kinds)
    }
    /// Observations of `event` after `kinds`, the execution evidence it already gave.
    fn normalize(
        &mut self,
        event: Event,
        mut kinds: Vec<HarnessObservationKind>,
    ) -> Vec<HarnessObservation> {
        if let Some(activity) = self.turn_activity(&event) {
            kinds.push(HarnessObservationKind::Status {
                status: HarnessExecutionStatus {
                    activity,
                    ..status(&Settlement::Running)
                },
            });
        }
        match event {
            Event::Attribution(evidence) => {
                // Only typed native correlation plus an exact retained pair can
                // publish these events. Neither establishes a native turn identity.
                match self.attribution.record(&evidence) {
                    Ok(observations) => {
                        if self
                            .execution
                            .attribute(&evidence, self.attribution.evidence())
                            .is_err()
                        {
                            return self.gap();
                        }
                        kinds.extend(observations);
                    }
                    Err(_) => return self.gap(),
                }
            }
            Event::Message(NativeMessage::Assistant(value)) => {
                let Some(normalized) = self.assistant(&value) else {
                    return self.gap();
                };
                kinds.extend(normalized);
                kinds.extend(self.limit_of_reply(&value));
            }
            Event::Message(NativeMessage::User(value)) => {
                kinds.extend(self.user_tool_results(&value));
            }
            Event::Message(NativeMessage::Result(value)) => {
                let Some(normalized) = self.result(&value) else {
                    return self.gap();
                };
                kinds.extend(normalized);
                // Before the terminal evidence, so that no reader takes the turn for an ordinary
                // failure first.
                if let Some(limit) = self.usage_limit(&value) {
                    kinds.insert(0, limit.observation());
                }
            }
            Event::Message(NativeMessage::System(value)) => {
                if value.get("subtype").and_then(Value::as_str) == Some("init") {
                    if let Some(model) = display::model_identity(value.get("model")) {
                        self.model = Some(model);
                    }
                    kinds.extend(self.api_key_notice(&value));
                }
                // Earlier turns were summarized: context Bcode added in them is gone.
                if value.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
                    kinds.push(HarnessObservationKind::Vendor {
                        namespace: bcode_harness_models::NATIVE_CONTEXT_NAMESPACE.into(),
                        detail: serde_json::json!({"code": "compacted"}),
                    });
                }
                if let Some(subtype @ ("task_started" | "task_notification")) =
                    value.get("subtype").and_then(Value::as_str)
                    && let Some(id) = bounded_id(value.get("task_id"))
                {
                    kinds.push(HarnessObservationKind::Subagent {
                        status: self.task_status(subtype, &id, &value),
                        native_agent_id: id,
                    });
                }
            }
            Event::Callback {
                request_id,
                request,
            } => {
                let Some(normalized) = self.callback(request_id, request) else {
                    return self.gap();
                };
                kinds.extend(normalized);
            }
            Event::CallbackCancelled { request_id } => {
                self.pending_grants.remove(&request_id);
                // The host already showed this prompt; tell it the prompt is gone so it is
                // never left waiting for an answer the native harness will refuse.
                if self.pending.remove(&request_id).is_some() {
                    kinds.push(HarnessObservationKind::InteractionWithdrawn { request_id });
                }
            }
            Event::Settlement(Settlement::Settled) => {
                kinds.extend(self.settled_kinds());
            }
            Event::Settlement(state) => {
                kinds.push(HarnessObservationKind::Status {
                    status: status(&state),
                });
            }
            Event::Message(NativeMessage::Notice(value)) => {
                self.rate_limit(&value);
                kinds.extend(self.skipped_frame(&value));
            }
            Event::Message(NativeMessage::Stream(value)) => {
                if let Some(tool) = stream_tool_start(&value) {
                    kinds.push(tool);
                }
            }
        }
        self.observations_from_kinds(kinds)
    }
    /// Native tool results from a user frame, plus structured adapter-level failure signals and a
    /// one-time diagnostic when Claude Code reports a pre-execution closed permission stream.
    fn user_tool_results(&mut self, value: &Value) -> Vec<HarnessObservationKind> {
        let mut results = display::tool_results(value);
        // When Claude Code actually ran the tool it attaches a structured `tool_use_result`
        // execution object (stdout/stderr/file/etc.). Output from an executed tool is never a
        // pre-execution permission-stream or permission-refusal error.
        let has_execution_result = value.get("tool_use_result").is_some_and(Value::is_object);
        if has_execution_result {
            return results;
        }
        let mut extra = Vec::new();
        for kind in &results {
            let HarnessObservationKind::ToolResult {
                native_tool_id,
                is_error: true,
                output,
                ..
            } = kind
            else {
                continue;
            };
            if is_native_permission_stream_closed_error(output) {
                extra.push(
                    bcode_harness_models::HarnessFailureSignal::PermissionStreamClosed {
                        native_tool_id: native_tool_id.clone(),
                    }
                    .observation(),
                );
                if self.permission_stream == PermissionStreamState::Open {
                    self.permission_stream = PermissionStreamState::ClosedReported;
                    extra.push(HarnessObservationKind::Diagnostic {
                        code: "permission_stream_closed".into(),
                        message: "the permission stream closed; tool calls needing permission are failing and the session will reopen when idle".into(),
                    });
                }
            } else if is_native_permission_refusal_error(output)
                && !self.host_denied_tools.contains(native_tool_id)
            {
                extra.push(
                    bcode_harness_models::HarnessFailureSignal::ToolPermissionRefused {
                        native_tool_id: native_tool_id.clone(),
                    }
                    .observation(),
                );
            }
        }
        results.extend(extra);
        results
    }

    /// The usage limit that stopped the main agent, when `reply` tells of it. The result of the turn
    /// repeats it, but does not always come.
    fn limit_of_reply(&self, reply: &Value) -> Option<HarnessObservationKind> {
        let tells = reply.get("error").and_then(Value::as_str) == Some("rate_limit")
            && reply.get("parent_tool_use_id").is_none_or(Value::is_null)
            && self.limit_is_new;
        let limit = self.rejected_limit.as_ref().filter(|_| tells)?;
        if let Some(account) = &self.sign_in {
            account.limited(limit);
        }
        Some(limit.observation())
    }
    /// What a background task or subagent is doing, from its native task frames: what it is
    /// (`started a command: …`) and how it ended (`command completed: …`), remembering each
    /// task's description.
    fn task_status(&mut self, subtype: &str, id: &str, value: &Value) -> String {
        const MAX_TASKS: usize = 256;
        const MAX_TEXT: usize = 200;
        let text = |name: &str| {
            value
                .get(name)
                .and_then(Value::as_str)
                .map(|text| text.lines().next().unwrap_or("").trim())
                .filter(|text| !text.is_empty())
                .map(|text| text.chars().take(MAX_TEXT).collect::<String>())
        };
        let kind = match value.get("task_type").and_then(Value::as_str) {
            Some(kind) if kind.contains("agent") => "subagent",
            Some(kind) if kind.contains("bash") || kind.contains("shell") => "command",
            _ => "task",
        };
        if subtype == "task_started" {
            let description = text("description").unwrap_or_else(|| kind.to_owned());
            if self.task_descriptions.len() < MAX_TASKS {
                self.task_descriptions
                    .insert(id.to_owned(), (kind, description.clone()));
            }
            return format!("started a {kind}: {description}");
        }
        let (kind, description) = self.task_descriptions.remove(id).unwrap_or_else(|| {
            (
                kind,
                text("description").unwrap_or_else(|| "background work".to_owned()),
            )
        });
        let outcome = text("status").unwrap_or_else(|| "updated".to_owned());
        let ended = format!("{kind} {outcome}: {description}");
        // A summary that only repeats the description adds nothing.
        match text("summary").filter(|summary| *summary != description) {
            Some(summary) => format!("{ended} — {summary}"),
            None => ended,
        }
    }

    fn api_key_notice(&mut self, init: &Value) -> Option<HarnessObservationKind> {
        if !self.report_api_key || init["apiKeySource"] != "ANTHROPIC_API_KEY" {
            return None;
        }
        self.report_api_key = false;
        Some(HarnessObservationKind::Diagnostic {
            code: "native_api_key".into(),
            message: "signed in with ANTHROPIC_API_KEY, which is billed to that key and not to a Claude subscription".into(),
        })
    }
    /// Remember what Claude Code says about the sign-in's limits: in a `rate_limit_event`, sent
    /// when that changes, and in `api_error_params` of the error that a limit caused.
    fn rate_limit(&mut self, value: &Value) {
        let info = if value.get("type").and_then(Value::as_str) == Some("rate_limit_event") {
            &value["rate_limit_info"]
        } else if value.get("api_error").and_then(Value::as_str) == Some("usage_limit_reached") {
            &value["api_error_params"]["rate_limit_info"]
        } else {
            return;
        };
        if !info.is_object() {
            return;
        }
        self.rejected_limit = (info["status"] == "rejected").then(|| {
            HarnessUsageLimit::new(info["resetsAt"].as_u64(), info["rateLimitType"].as_str())
        });
        self.limit_is_new = true;
    }
    /// The usage limit that ended the turn of the result frame `value`, if one did.
    ///
    /// Claude Code names the reason in `api_error`. The limit may be known from an earlier turn,
    /// since nothing is sent while it stays the same. Versions without that field are recognized
    /// by a limit that they reported in this turn; a server that is merely busy names no limit.
    fn usage_limit(&mut self, value: &Value) -> Option<HarnessUsageLimit> {
        self.rate_limit(value);
        let is_new = std::mem::take(&mut self.limit_is_new);
        if value["is_error"] != true {
            self.rejected_limit = None;
            return None;
        }
        let limit = self.rejected_limit.clone();
        let reached = match value.get("api_error").and_then(Value::as_str) {
            Some("usage_limit_reached") => Some(limit.unwrap_or_default()),
            Some(_) => None,
            None => limit
                .filter(|limit| is_new && (limit.resets_at_ms.is_some() || limit.window.is_some())),
        }?;
        if let Some(account) = &self.sign_in {
            account.limited(&reached);
        }
        Some(reached)
    }
    /// A diagnostic for a native frame the transport skipped, the first time that kind of
    /// frame is skipped. Informational notices (progress, keep-alive) report nothing.
    fn skipped_frame(&mut self, value: &Value) -> Option<HarnessObservationKind> {
        const MAX_REPORTED: usize = 64;
        if value.get("type").and_then(Value::as_str) != Some(bcode_claude_code::ADAPTER_NOTICE_TYPE)
        {
            return None;
        }
        let field = |name: &str| value.get(name).and_then(Value::as_str).unwrap_or("");
        let code = field("code");
        let frame = match (field("frame_type"), field("frame_subtype")) {
            ("", _) => "frame".to_owned(),
            (kind, "") => format!("`{kind}` frame"),
            (kind, subtype) => format!("`{kind}/{subtype}` frame"),
        };
        let key = format!("{code}:{frame}");
        if self.skipped_reported.len() >= MAX_REPORTED || !self.skipped_reported.insert(key) {
            return None;
        }
        Some(HarnessObservationKind::Diagnostic {
            code: "native_frame_skipped".into(),
            message: format!(
                "skipped a {frame} it could not use ({code}); the conversation continues"
            ),
        })
    }
    /// Record one native callback as a pending interaction, or report it as unsupported;
    /// `None` when too many callbacks are pending or `request_id` is already pending.
    fn callback(
        &mut self,
        request_id: String,
        request: CallbackRequest,
    ) -> Option<Vec<HarnessObservationKind>> {
        if self.pending.len() >= MAX_HARNESS_ITEMS || self.pending.contains_key(&request_id) {
            return None;
        }
        let Some(interaction) = self.interaction(&request_id, &request) else {
            self.execution.lose_coverage();
            let mut kinds: Vec<_> = self
                .execution
                .coverage()
                .into_iter()
                .map(|event| HarnessObservationKind::Execution { event })
                .collect();
            kinds.push(HarnessObservationKind::Diagnostic {
                code: "unsupported_callback".into(),
                message: "Native callback requires unsupported or unscoped behavior; no action authorized".into(),
            });
            return Some(kinds);
        };
        if interaction.kind == HarnessInteractionKind::Assistance {
            let grant = self.assistance_grant.clone()?;
            self.pending_grants.insert(request_id.clone(), grant);
        }
        self.pending
            .insert(request_id, (interaction.clone(), request));
        Some(vec![HarnessObservationKind::Interaction { interaction }])
    }
    /// Result text and usage of one native result frame; `None` when the result is malformed.
    /// A result can precede background continuation, so it never synthesizes settlement.
    fn result(&mut self, value: &Value) -> Option<Vec<HarnessObservationKind>> {
        let mut kinds = Vec::new();
        if let Some(text) = bounded_text(value.get("result")) {
            kinds.push(HarnessObservationKind::Result { text });
        } else if value.get("result").is_some() {
            return None;
        }
        kinds.extend(
            display::usage(value, self.model.clone()).map(|kind| self.cost_increment(kind)),
        );
        Some(kinds)
    }
    /// Replace a result's cumulative native cost with the increment since the previous
    /// result of this process. A total below the previous one means the native total was
    /// reset, so the whole new total is the increment.
    fn cost_increment(&mut self, mut kind: HarnessObservationKind) -> HarnessObservationKind {
        if let HarnessObservationKind::Usage {
            total_cost_micros: Some(cost),
            ..
        } = &mut kind
        {
            let total = *cost;
            let previous = self.reported_cost_micros.replace(total).unwrap_or(0);
            *cost = total.checked_sub(previous).unwrap_or(total);
        }
        kind
    }
    fn observations_from_kinds(
        &mut self,
        kinds: Vec<HarnessObservationKind>,
    ) -> Vec<HarnessObservation> {
        let expected = kinds.len();
        let observations: Vec<_> = kinds
            .into_iter()
            .filter_map(|kind| self.observation(kind))
            .collect();
        if observations.len() != expected {
            return self.gap();
        }
        observations
    }
    fn settled_kinds(&self) -> Vec<HarnessObservationKind> {
        self.turn_id.as_ref().map_or_else(
            || vec![
                HarnessObservationKind::Status { status: status(&Settlement::Settled) },
                // Retained evidence for settlement, not a user-facing notice: an
                // ordinary turn always settles this way until turn correlation is verified.
                HarnessObservationKind::Vendor {
                    namespace: "claude_code.settlement".into(),
                    detail: serde_json::json!({
                        "code": "settlement_turn_unavailable",
                        "message": "Native settled state observed without a native turn correlation; no turn settlement synthesized",
                    }),
                },
            ],
            |native_turn_id| vec![HarnessObservationKind::Settlement {
                native_turn_id: native_turn_id.clone(),
            }],
        )
    }
    fn assistant(&mut self, value: &Value) -> Option<Vec<HarnessObservationKind>> {
        let mut kinds = Vec::new();
        // Raw assistant IDs (including an unverified turn_id field) do not prove
        // acceptance of the exact host submission/attempt. Only a verified SDK
        // acceptance contract may populate turn correlation in the future. The native
        // message ID is used solely as a display segment identity.
        if let Some(model) = display::model_identity(value.pointer("/message/model")) {
            self.model = Some(model);
        }
        let message_id = value
            .pointer("/message/id")
            .and_then(Value::as_str)
            .filter(|id| crate::live::valid_message_id(id));
        if let Some(content) = value.pointer("/message/content").and_then(Value::as_array) {
            if content.len() > MAX_HARNESS_ITEMS {
                return None;
            }
            for block in content {
                let mut segment = |kind| message_id.map(|id| self.blocks.next(id, kind));
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        // Oversized text is truncated rather than dropped, so the segment is
                        // still finalized and supersedes its live stream.
                        let text = block.get("text").and_then(Value::as_str)?;
                        kinds.push(HarnessObservationKind::Text {
                            segment_id: segment(display::SegmentKind::Text),
                            text: display::truncate_display(text, MAX_HARNESS_TEXT_BYTES).0,
                        });
                    }
                    Some("thinking") => {
                        // The native signature is opaque verification material, never shown.
                        let thinking = block.get("thinking").and_then(Value::as_str)?;
                        let segment_id = segment(display::SegmentKind::Reasoning);
                        // Summaries may be omitted natively; an empty block has nothing to show.
                        if !thinking.is_empty() {
                            kinds.push(HarnessObservationKind::Reasoning {
                                segment_id,
                                text: display::truncate_display(thinking, MAX_HARNESS_TEXT_BYTES).0,
                                opaque: false,
                            });
                        }
                    }
                    Some("redacted_thinking") => {
                        kinds.push(HarnessObservationKind::Reasoning {
                            segment_id: segment(display::SegmentKind::Reasoning),
                            text: String::new(),
                            opaque: true,
                        });
                    }
                    Some("tool_use") => {
                        if let (Some(id), Some(name)) =
                            (bounded_id(block.get("id")), bounded_text(block.get("name")))
                        {
                            kinds.push(HarnessObservationKind::Tool {
                                input_json: block
                                    .get("input")
                                    .and_then(display::bounded_input_json),
                                native_tool_id: id,
                                name,
                                status: "observed".into(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(kinds)
    }
    fn interaction(
        &self,
        request_id: &str,
        request: &CallbackRequest,
    ) -> Option<HarnessInteraction> {
        let (kind, prompt, scope, choices) = match request {
            CallbackRequest::CanUseTool {
                tool_name, input, ..
            } if tool_name == "AskUserQuestion" => {
                let (prompt, choices) = question_form(input)?;
                (
                    HarnessInteractionKind::Question,
                    prompt,
                    "Answer one native Claude clarification".into(),
                    choices,
                )
            }
            CallbackRequest::CanUseTool {
                tool_name, input, ..
            } => {
                if tool_name.len() > MAX_HARNESS_ID_BYTES {
                    return None;
                }
                let interaction = HarnessInteraction {
                    tool_name: (!tool_name.is_empty()
                        && tool_name.trim() == tool_name
                        && !tool_name.chars().any(char::is_control))
                    .then(|| tool_name.clone()),
                    input_preview: display::input_preview(input),
                    request_id: request_id.into(),
                    session_id: self.target.session_id().to_owned(),
                    generation: self.target.generation(),
                    kind: HarnessInteractionKind::Approval,
                    prompt: format!("Allow Claude Code to use {tool_name}?"),
                    // The preview is untrusted display content; Claude Code runs the tool itself.
                    scope: format!("Claude Code runs {tool_name} itself once you approve"),
                    choices: Vec::new(),
                };
                return interaction.validate().ok().map(|()| interaction);
            }
            CallbackRequest::McpMessage { .. } => {
                let grant = self.assistance_grant.as_ref().filter(|grant| {
                    grant.validate().is_ok()
                        && grant.child_session_id == self.target.session_id()
                        && grant.child_generation == self.target.generation()
                });
                match crate::parent_bridge::handle(
                    request_id,
                    request,
                    &self.target,
                    grant.map(|grant| grant.scope.as_str()),
                ) {
                    Some(crate::parent_bridge::BridgeCall::Pending(interaction)) => {
                        return Some(interaction);
                    }
                    _ => return None,
                }
            }
            CallbackRequest::HookCallback { .. } => return None,
        };
        let interaction = HarnessInteraction {
            input_preview: None,
            tool_name: None,
            request_id: request_id.into(),
            session_id: self.target.session_id().to_owned(),
            generation: self.target.generation(),
            kind,
            prompt,
            scope,
            choices,
        };
        interaction.validate().ok().map(|()| interaction)
    }
    pub fn response(
        &self,
        response: &HarnessResponse,
    ) -> Result<CallbackResponse, HarnessContractError> {
        let (interaction, request) = self
            .pending
            .get(&response.request_id)
            .ok_or(HarnessContractError::InvalidIdentity)?;
        response.validate_for(interaction)?;
        if interaction.kind == HarnessInteractionKind::Assistance {
            let retained = self
                .pending_grants
                .get(&response.request_id)
                .ok_or(HarnessContractError::WrongOwner)?;
            if self.assistance_grant.as_ref() != Some(retained)
                || retained.validate().is_err()
                || retained.child_session_id != response.session_id
                || retained.child_generation != response.generation
                || retained.scope != interaction.scope
            {
                return Err(HarnessContractError::WrongOwner);
            }
        }
        match (&response.value, request) {
            (
                HarnessResponseValue::Approval { approved: true, .. },
                CallbackRequest::CanUseTool { input, .. },
            ) => Ok(CallbackResponse::Allow {
                updated_input: input.clone(),
            }),
            // The native protocol carries a message with a denial: give the host's reason, so
            // the agent can adapt instead of guessing why.
            (
                HarnessResponseValue::Approval {
                    approved: false,
                    reason,
                },
                CallbackRequest::CanUseTool { .. },
            ) => Ok(CallbackResponse::Deny {
                message: reason.clone().unwrap_or_else(|| "Request denied".into()),
                interrupt: false,
            }),
            (HarnessResponseValue::Cancel, CallbackRequest::CanUseTool { .. }) => {
                Ok(CallbackResponse::Deny {
                    message: "Request denied".into(),
                    interrupt: false,
                })
            }
            (
                HarnessResponseValue::Answer { choice_id, text },
                CallbackRequest::CanUseTool { input, .. },
            ) => {
                let mut updated_input = input.clone();
                let questions = input
                    .get("questions")
                    .and_then(Value::as_array)
                    .ok_or(HarnessContractError::InvalidShape)?;
                let answer = choice_id
                    .as_ref()
                    .and_then(|id| {
                        interaction
                            .choices
                            .iter()
                            .find(|choice| &choice.choice_id == id)
                    })
                    .map_or(text.as_str(), |choice| choice.label.as_str());
                // One reply answers every question asked; with several, it covers them all.
                let answers = questions
                    .iter()
                    .filter_map(|question| question.get("question")?.as_str())
                    .map(|question| (question.to_owned(), Value::from(answer)))
                    .collect::<serde_json::Map<_, _>>();
                if answers.is_empty() {
                    return Err(HarnessContractError::InvalidShape);
                }
                updated_input["answers"] = Value::Object(answers);
                Ok(CallbackResponse::Allow { updated_input })
            }
            (HarnessResponseValue::Cancel, CallbackRequest::McpMessage { message, .. }) => {
                Ok(CallbackResponse::Mcp {
                    response: json!({"jsonrpc":"2.0", "id":message.get("id"), "error":{"code":-32000,"message":"Parent assistance cancelled"}}),
                })
            }
            (
                HarnessResponseValue::Assistance { text },
                CallbackRequest::McpMessage { message, .. },
            ) => Ok(CallbackResponse::Mcp {
                response: json!({"jsonrpc":"2.0", "id":message.get("id"), "result":{"content":[{"type":"text", "text":text}]}}),
            }),
            _ => Err(HarnessContractError::InvalidShape),
        }
    }
    pub fn complete_callback(&mut self, request_id: &str) {
        self.pending.remove(request_id);
        self.pending_grants.remove(request_id);
    }
    pub fn connection_lost(&mut self) -> Vec<HarnessObservation> {
        let mut observations = self.invalidate_callbacks();
        self.live.clear();
        let events = self.execution.disconnected();
        observations.extend(
            events
                .into_iter()
                .filter_map(|event| self.observation(HarnessObservationKind::Execution { event })),
        );
        observations
    }
    /// Drop every outstanding native callback and return one withdrawal observation for each
    /// prompt the host was shown, so no dialog waits on a callback that can never be answered.
    pub fn invalidate_callbacks(&mut self) -> Vec<HarnessObservation> {
        self.execution.lose_coverage();
        self.pending_grants.clear();
        self.assistance_grant = None;
        std::mem::take(&mut self.pending)
            .into_keys()
            .filter_map(|request_id| {
                self.observation(HarnessObservationKind::InteractionWithdrawn { request_id })
            })
            .collect()
    }
    pub fn gap(&mut self) -> Vec<HarnessObservation> {
        self.execution.lose_coverage();
        let events = self.execution.coverage();
        let mut observations: Vec<_> = events
            .into_iter()
            .filter_map(|event| self.observation(HarnessObservationKind::Execution { event }))
            .collect();
        observations.extend(
            self.observation(HarnessObservationKind::Diagnostic {
                code: "native_observation_gap".into(),
                message: "Native observations exceeded a bound; reconcile before continuing".into(),
            })
            .map_or_default(|mut observation| {
                observation.completeness = HarnessCompleteness::Gap;
                vec![observation]
            }),
        );
        observations
    }
}
/// The prompt and choices of a native `AskUserQuestion` form. One question offers its options
/// (with what each means); several questions, or several selections, are answered in one reply,
/// so every well-formed form within the contract's bounds is answerable.
fn question_form(input: &Value) -> Option<(String, Vec<HarnessChoice>)> {
    use std::fmt::Write as _;
    let questions = input.get("questions")?.as_array()?;
    if questions.is_empty() || questions.len() > MAX_HARNESS_ITEMS {
        return None;
    }
    let options = |question: &Value| -> Option<Vec<Value>> {
        let options = question
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        (options.len() <= MAX_HARNESS_ITEMS).then_some(options)
    };
    let several =
        |question: &Value| question.get("multiSelect").and_then(Value::as_bool) == Some(true);
    if let [question] = questions.as_slice() {
        let mut prompt = bounded_text(question.get("question"))?;
        if several(question) {
            prompt.push_str("\n(Choose one, or type several separated by commas.)");
        }
        let choices = options(question)?
            .iter()
            .enumerate()
            .map(|(index, value)| {
                Some(HarnessChoice {
                    choice_id: index.to_string(),
                    label: bounded_text(value.get("label"))?,
                    description: bounded_text(value.get("description"))
                        .filter(|text| !text.trim().is_empty()),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        return (prompt.len() <= MAX_HARNESS_TEXT_BYTES).then_some((prompt, choices));
    }
    let mut prompt = String::new();
    for (index, question) in questions.iter().enumerate() {
        let text = bounded_text(question.get("question"))?;
        if index > 0 {
            prompt.push('\n');
        }
        let _ = write!(prompt, "{}. {text}", index + 1);
        let labels = options(question)?
            .iter()
            .filter_map(|option| option.get("label")?.as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        if !labels.is_empty() {
            let _ = write!(
                prompt,
                " ({}{})",
                if several(question) { "any of: " } else { "" },
                labels.join(" / ")
            );
        }
    }
    prompt.push_str("\nAnswer each question in one reply.");
    (prompt.len() <= MAX_HARNESS_TEXT_BYTES).then_some((prompt, Vec::new()))
}
fn bounded_text(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?;
    (value.len() <= MAX_HARNESS_TEXT_BYTES).then(|| value.to_owned())
}
fn bounded_id(value: Option<&Value>) -> Option<String> {
    let value = bounded_text(value)?;
    (!value.is_empty()
        && value.len() <= MAX_HARNESS_ID_BYTES
        && !value.chars().any(char::is_control))
    .then_some(value)
}

/// Surface foreground tool calls immediately when `content_block_start` arrives so the tool card
/// and activity bar appear while arguments stream. The complete `assistant` frame updates the
/// same `native_tool_id` in place with full inputs.
fn stream_tool_start(value: &Value) -> Option<HarnessObservationKind> {
    if !value.get("parent_tool_use_id").is_none_or(Value::is_null) {
        return None;
    }
    let event = value.get("event")?;
    if event.get("type").and_then(Value::as_str) != Some("content_block_start") {
        return None;
    }
    let block = event.get("content_block")?;
    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
        return None;
    }
    let id = bounded_id(block.get("id"))?;
    let name = bounded_text(block.get("name"))?;
    Some(HarnessObservationKind::Tool {
        native_tool_id: id,
        name,
        status: "running".into(),
        input_json: None,
    })
}
/// Normalize a single-line native error envelope (rejecting multi-line or oversized tool output).
fn single_line_native_error(output: &str, max_bytes: usize) -> Option<String> {
    let trimmed = output.trim();
    if trimmed.is_empty()
        || trimmed.len() > max_bytes
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let stripped = lower
        .strip_prefix("error:")
        .map_or(lower.as_str(), str::trim_start);
    Some(stripped.to_owned())
}

/// Whether `output` matches Claude Code's exact single-line pre-execution permission-stream-closed
/// error format with positive evidence of stream/pipe/connection loss (excluding normal
/// `AbortError: The operation was aborted` cancellations and arbitrary command output).
fn is_native_permission_stream_closed_error(output: &str) -> bool {
    let Some(rest) = single_line_native_error(output, 256) else {
        return false;
    };
    if rest.starts_with("tool permission stream closed") {
        return true;
    }
    rest.starts_with("tool permission request failed:")
        && (rest.contains("stream closed")
            || rest.contains("broken pipe")
            || rest.contains("epipe")
            || rest.contains("connection closed")
            || rest.contains("stream destroyed")
            || rest.contains("err_stream_destroyed"))
}

/// Whether `output` matches Claude Code's exact single-line pre-execution permission-refusal error
/// format.
fn is_native_permission_refusal_error(output: &str) -> bool {
    let Some(rest) = single_line_native_error(output, 512) else {
        return false;
    };
    (rest.starts_with("permission to use ")
        && (rest.contains("has been denied")
            || rest.contains("has been auto-denied")
            || rest.contains("was denied")))
        || rest.starts_with("the user doesn't want to proceed with this tool use")
        || (rest.starts_with("claude requested permissions to use ")
            && rest.contains("haven't granted it yet"))
        || rest.starts_with("hook pretooluse denied")
        || (rest.starts_with("pretooluse hook ")
            && (rest.contains("denied") || rest.contains("blocked")))
        || rest.starts_with("the conversation's agent permission rules do not allow")
        || rest.starts_with("refused, and nothing was started:")
        || rest.starts_with("this tool has been disallowed")
}

pub fn status(state: &Settlement) -> HarnessExecutionStatus {
    HarnessExecutionStatus {
        connectivity: if *state == Settlement::Uncertain {
            HarnessConnectivity::Disconnected
        } else {
            HarnessConnectivity::Connected
        },
        activity: match state {
            Settlement::Running => HarnessActivity::Running,
            Settlement::Settled => HarnessActivity::Settled,
            _ => HarnessActivity::Unknown,
        },
        attention: if *state == Settlement::RequiresAction {
            HarnessAttention::Unknown
        } else {
            HarnessAttention::None
        },
        continuation: HarnessContinuation::Unknown,
        completeness: if *state == Settlement::Uncertain {
            HarnessCompleteness::Gap
        } else {
            HarnessCompleteness::Complete
        },
    }
}
