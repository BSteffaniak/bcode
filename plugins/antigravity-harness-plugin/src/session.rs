//! Antigravity ACP session state machine.
//!
//! Translates `harness/v1` operations onto a single `agy acp --stdio --disable-telemetry`
//! process bound to one confirmed ACP `sessionId`.
use crate::display::{
    Display, bounded_id, extract_chunk_text, format_permission_preview, launches_subagents,
    native_tool_name, truncate_text,
};
use crate::language_server::WaitingApproval;
use crate::retention::Retention;
use crate::subagents::{SubagentBridge, SubagentView};
use crate::transport::{AcpError, AcpServer, InboundEvent, Launch, PendingCall, Readiness, Wake};
use bcode_harness_mcp_bridge::{McpBridgeServer, Queue as ToolQueue, SERVER_NAME};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessActivity, HarnessAttemptIdentity, HarnessAttention,
    HarnessChoice, HarnessCompleteness, HarnessConnectivity, HarnessContinuation,
    HarnessDeliveryState, HarnessExecutionEvent, HarnessExecutionStatus, HarnessHydrationRequest,
    HarnessInteraction, HarnessInteractionKind, HarnessInventoryPage, HarnessLiveStream,
    HarnessLiveUpdate, HarnessObservation, HarnessObservationKind, HarnessPermissionMode,
    HarnessPlacement, HarnessReceipt, HarnessResponse, HarnessResponseValue,
    HarnessRetentionContext, HarnessRetentionPage, HarnessSessionBinding, HarnessSessionSetting,
    HarnessSubmission, HarnessTerminalDisposition, MAX_HARNESS_ITEMS, MAX_HARNESS_PREVIEW_BYTES,
    MAX_HARNESS_WIRE_BYTES,
};
use bcode_plugin_sdk::harness::RetryMemory;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const MAX_RETAINED_SUBMISSIONS: usize = 64;
const MAX_RETAINED_RESPONSES: usize = 64;
/// Upper bound on inbound ACP frames normalized per pump cycle so live token bursts drain cleanly.
const MAX_PUMPED_EVENTS_PER_CYCLE: usize = 512;
/// Subagent status lines remembered for de-duplication.
const MAX_SUBAGENT_STATUSES: usize = 64;
/// Bytes of a waiting step's target quoted in a subagent status line.
const MAX_STATUS_TARGET_BYTES: usize = 200;

struct ActiveTurn {
    attempt: HarnessAttemptIdentity,
    rpc_id: u64,
    cancel_requested: bool,
}

/// A subagent step waiting for approval, surfaced as an ordinary approval interaction.
struct BridgedApproval {
    cascade_id: String,
    waiting: WaitingApproval,
    interaction: HarnessInteraction,
}

struct PendingPermission {
    rpc_id: Value,
    interaction: HarnessInteraction,
    allow_option_id: Option<String>,
    deny_option_id: Option<String>,
}

/// Live Antigravity ACP session bound to one canonical Bcode session and generation.
pub struct AcpSession {
    /// Bcode's instructions not yet delivered to this process; sent before the next prompt.
    pending_instructions: Option<String>,
    server: AcpServer,
    binding: HarnessSessionBinding,
    // Only explicit, acknowledged settings authorize a model re-selection.
    selected_model: Option<String>,
    selecting_for: Option<String>,
    display: Display,
    retention: Retention,
    staged: VecDeque<HarnessObservation>,
    observation_seq: u64,
    active_turn: Option<ActiveTurn>,
    submissions: RetryMemory<(HarnessSubmission, HarnessReceipt)>,
    pending_permissions: BTreeMap<String, PendingPermission>,
    responses: RetryMemory<HarnessResponse>,
    reported_notices: BTreeSet<&'static str>,
    reported_disconnect: bool,
    gap_pending: bool,
    fenced: bool,
    /// Mode ids the native session advertised in `modes.availableModes`, when reported.
    available_modes: Option<BTreeSet<String>>,
    /// Polls agy's local language server for native subagents and their approvals.
    subagents: SubagentBridge,
    /// Waiting subagent steps offered to the host, by request id.
    bridged: BTreeMap<String, BridgedApproval>,
    /// Answered subagent requests not yet observed to leave the waiting state.
    answered: BTreeSet<String>,
    /// Last status line reported per subagent cascade.
    subagent_status: BTreeMap<String, String>,
    /// Bridge snapshot version last applied.
    bridge_version: Option<u64>,
    /// Ephemeral loopback MCP bridge serving host-authorized Bcode tools for this session.
    mcp_bridge: Option<McpBridgeServer>,
}

/// Failure to open a native session, with whether a native session may already exist.
///
/// `native_session_possible` is `false` only when the failure provably happened before any
/// native session was created (spawn, handshake, version/capability checks, an explicit
/// `session/new` rejection), when the request was an exact resume, which a retry repeats
/// without creating anything new, or when the agent rejected the `session/set_model` that
/// follows a successful `session/new`: the next open then uses that session (see
/// [`AcpSession::open_tracked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFailure {
    /// Error category reported to the host.
    pub error: AcpError,
    /// Whether a retry could duplicate a native session that was already created.
    pub native_session_possible: bool,
}

impl OpenFailure {
    const fn definite(error: AcpError) -> Self {
        Self {
            error,
            native_session_possible: false,
        }
    }

    /// Only an unresumed open can create a native session; an explicit JSON-RPC rejection of
    /// `session/new` proves none was created.
    fn created(error: AcpError, resume: bool) -> Self {
        Self {
            error,
            native_session_possible: !resume && error != AcpError::Rejected,
        }
    }
}

/// A written `session/set_model` or `session/set_mode` call awaiting acknowledgement, with the
/// model to record for a model change.
pub struct PendingConfigure {
    call: PendingCall,
    model: Option<String>,
}

// A successful empty ACP response acknowledges the setting. If the server also
// reports its current model, a contradictory report must stop dispatch.
fn check_selection<'a>(
    reply: &'a Value,
    expected: Option<&str>,
) -> Result<Option<&'a str>, AcpError> {
    let mut reported = None;
    for value in [
        reply.pointer("/models/currentModelId"),
        reply.get("currentModelId"),
    ]
    .into_iter()
    .flatten()
    .filter(|value| !value.is_null())
    {
        if expected.is_some() && value.as_str() != expected {
            return Err(AcpError::Rejected);
        }
        reported = reported.or_else(|| value.as_str());
    }
    Ok(reported)
}

impl PendingConfigure {
    /// Wait for the native acknowledgement without access to the session. Returns the model to
    /// pass to [`AcpSession::finish_configure`], which is `None` for a mode change.
    ///
    /// # Errors
    /// * Returns `Rejected` if the native agent refuses, or transport errors.
    pub fn wait(self) -> Result<Option<String>, AcpError> {
        check_selection(&self.call.wait()?, self.model.as_deref())?;
        Ok(self.model)
    }
}

/// Opening of the block carrying Bcode's instructions before the first prompt.
pub const INSTRUCTIONS_OPEN: &str = "<bcode-instructions>";
/// Closing of the instructions block.
pub const INSTRUCTIONS_CLOSE: &str = "</bcode-instructions>";

impl AcpSession {
    /// Spawn `agy acp`, initialize, and either create (`session/new`) or resume (`session/resume`)
    /// the exact native session. Optionally applies an exact selected model before returning.
    ///
    /// # Errors
    /// * Fails closed on invalid launch configuration, malformed replies, version mismatch or
    ///   missing `session/resume` support on resume, auth failure, a rejected model, or transport
    ///   errors.
    pub fn open_with_model(
        launch: &Launch,
        binding: HarnessSessionBinding,
        resume: bool,
        selected_model: Option<&str>,
    ) -> Result<Self, AcpError> {
        Self::open_tracked(launch, binding, resume, selected_model, None, &mut None)
            .map_err(|failure| failure.error)
    }

    /// Like [`Self::open_with_model`], also reporting whether a native session may exist and
    /// starting a loopback MCP tool bridge over `tool_queue` when one is given.
    ///
    /// `unused` names a native session of the same working directory that no conversation uses.
    /// An open that is no resume continues it instead of creating another, unless the agent no
    /// longer has it. When the agent refuses the selected model, `unused` names the session that
    /// this open leaves behind, so that further attempts do not add one each.
    ///
    /// # Errors
    /// * Same conditions as [`Self::open_with_model`].
    /// * `Disconnected` if the tool bridge cannot be started.
    pub fn open_tracked(
        launch: &Launch,
        mut binding: HarnessSessionBinding,
        resume: bool,
        selected_model: Option<&str>,
        tool_queue: Option<Arc<Mutex<ToolQueue>>>,
        unused: &mut Option<String>,
    ) -> Result<Self, OpenFailure> {
        let mut server = AcpServer::spawn(launch).map_err(OpenFailure::definite)?;
        let native_version = server.initialize(launch).map_err(OpenFailure::definite)?;
        if resume && (binding.native_version != native_version || !server.capabilities().resume) {
            return Err(OpenFailure::definite(AcpError::Unsupported));
        }
        let cwd = launch
            .working_directory
            .to_str()
            .ok_or(OpenFailure::definite(AcpError::Configuration))?;
        let mcp_bridge = match tool_queue {
            Some(queue) => Some(
                McpBridgeServer::start(queue)
                    .map_err(|_| OpenFailure::definite(AcpError::Disconnected))?,
            ),
            None => None,
        };
        let mcp_servers: Vec<Value> = mcp_bridge
            .as_ref()
            .map(mcp_server_entry)
            .into_iter()
            .collect();
        let (open_result, native_session_id) = Self::open_native(
            &mut server,
            resume.then_some(binding.native_session_id.as_str()),
            cwd,
            &mcp_servers,
            unused,
        )?;

        binding.schema_version = HARNESS_SCHEMA_VERSION;
        binding.native_session_id = native_session_id;
        binding.native_version = native_version;

        let mut display = Display::default();
        display.set_model(
            open_result
                .get("models")
                .and_then(|m| m.get("currentModelId"))
                .and_then(Value::as_str),
        );
        let available_modes = parse_available_modes(&open_result);

        if let Some(model_id) = selected_model {
            let reported = server
                .call(
                    "session/set_model",
                    &json!({
                        "sessionId": binding.native_session_id,
                        "modelId": model_id,
                    }),
                )
                .and_then(|reply| {
                    check_selection(&reply, Some(model_id)).map(|id| id.map(str::to_owned))
                })
                .map_err(|error| {
                    if !resume && error == AcpError::Rejected {
                        *unused = Some(binding.native_session_id.clone());
                    }
                    OpenFailure::created(error, resume)
                })?;
            display.set_model(reported.as_deref());
        }

        let subagents = SubagentBridge::spawn(
            launch.gemini_dir.clone(),
            server.pid(),
            binding.native_session_id.clone(),
            server.wake(),
            launch.clock.clone(),
        );
        let mut session = Self::from_parts(
            server,
            binding,
            display,
            available_modes,
            subagents,
            mcp_bridge,
        );
        session.selected_model = selected_model.map(str::to_owned);
        session
            .pending_instructions
            .clone_from(&launch.instructions);
        Ok(session)
    }

    /// Resume `resume`, or else continue `unused` or create a session. Returns the agent's reply
    /// and the native session's ID.
    fn open_native(
        server: &mut AcpServer,
        resume: Option<&str>,
        cwd: &str,
        mcp_servers: &[Value],
        unused: &mut Option<String>,
    ) -> Result<(Value, String), OpenFailure> {
        let created = |error| OpenFailure::created(error, resume.is_some());
        let resume_params = |native_session_id: &str| {
            json!({
                "sessionId": native_session_id,
                "cwd": cwd,
                "mcpServers": mcp_servers,
            })
        };
        let mut expected = resume.map(str::to_owned);
        let mut opened = None;
        if let Some(id) = resume {
            let result = server.call("session/resume", &resume_params(id));
            opened = Some(result.map_err(OpenFailure::definite)?);
        } else if let Some(id) = unused.clone().filter(|_| server.capabilities().resume) {
            match server.call("session/resume", &resume_params(&id)) {
                Ok(result) => {
                    opened = Some(result);
                    expected = Some(id);
                }
                // The agent no longer has it.
                Err(AcpError::Rejected) => {}
                Err(error) => return Err(OpenFailure::definite(error)),
            }
        }
        let open_result = match opened {
            Some(result) => result,
            None => server
                .call(
                    "session/new",
                    &json!({
                        "cwd": cwd,
                        "mcpServers": mcp_servers,
                    }),
                )
                .map_err(created)?,
        };
        *unused = None;
        let native_session_id =
            bounded_id(open_result.get("sessionId")).ok_or_else(|| created(AcpError::Protocol))?;
        if expected.is_some_and(|expected| expected != native_session_id) {
            return Err(OpenFailure::definite(AcpError::Protocol));
        }
        Ok((open_result, native_session_id))
    }

    fn from_parts(
        server: AcpServer,
        binding: HarnessSessionBinding,
        display: Display,
        available_modes: Option<BTreeSet<String>>,
        subagents: SubagentBridge,
        mcp_bridge: Option<McpBridgeServer>,
    ) -> Self {
        Self {
            subagents,
            server,
            binding,
            selected_model: None,
            selecting_for: None,
            display,
            retention: Retention::default(),
            staged: VecDeque::new(),
            observation_seq: 0,
            active_turn: None,
            submissions: RetryMemory::new(MAX_RETAINED_SUBMISSIONS),
            pending_permissions: BTreeMap::new(),
            responses: RetryMemory::new(MAX_RETAINED_RESPONSES),
            reported_notices: BTreeSet::new(),
            reported_disconnect: false,
            gap_pending: false,
            fenced: false,
            available_modes,
            bridged: BTreeMap::new(),
            answered: BTreeSet::new(),
            subagent_status: BTreeMap::new(),
            bridge_version: None,
            mcp_bridge,
            pending_instructions: None,
        }
    }

    /// Loopback address of the session's MCP tool bridge, when active.
    #[must_use]
    pub fn mcp_bridge_addr(&self) -> Option<std::net::SocketAddr> {
        self.mcp_bridge.as_ref().map(McpBridgeServer::addr)
    }

    /// Confirmed native session binding.
    #[must_use]
    pub const fn binding(&self) -> &HarnessSessionBinding {
        &self.binding
    }

    pub(crate) fn reported_model(&self) -> Option<&str> {
        self.display.model()
    }

    /// Explicitly selected model or the reported session default, if known.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.selected_model
            .as_deref()
            .or_else(|| self.display.model())
    }

    /// Physical process reap flag owned by the transport supervisor.
    #[must_use]
    pub fn reap_flag(&self) -> Arc<AtomicBool> {
        self.server.reap_flag()
    }

    /// Wake handle for waiting `observe` invocations.
    #[must_use]
    pub fn transport_wake(&self) -> Wake {
        self.server.wake()
    }

    /// Whether the underlying ACP transport is still connected and unfenced.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        !self.fenced && !self.server.is_closed()
    }

    /// Absorb queued inbound ACP frames while waiting for observations, so ignored native
    /// notifications never wake `observe` early to return an empty page.
    pub fn pump_inbound_for_wait(&mut self) {
        if self.retention.ready() {
            self.pump_transport(MAX_PUMPED_EVENTS_PER_CYCLE);
        }
    }

    /// Readiness of the underlying transport queue.
    #[must_use]
    pub fn transport_readiness(&self) -> Readiness {
        self.server.readiness()
    }

    /// Whether durable observations or a disconnect/gap are already staged locally, or queued
    /// live updates are nearing their bound.
    #[must_use]
    pub fn locally_ready(&self) -> bool {
        !self.staged.is_empty()
            || self.gap_pending
            || (self.server.is_closed() && !self.reported_disconnect)
            || self.display.live_near_capacity()
    }

    /// Whether transient live updates are queued.
    #[must_use]
    pub fn live_pending(&self) -> bool {
        self.display.live_pending()
    }

    /// Take pending transient live updates for one observation page.
    pub fn take_live(&mut self) -> Vec<HarnessLiveUpdate> {
        self.display.take_live()
    }

    /// Apply retention acknowledgement/hydration context from the host.
    ///
    /// # Errors
    /// * Rejects stale/mismatched retention contexts.
    pub fn apply_retention(&mut self, context: &HarnessRetentionContext) -> Result<(), AcpError> {
        let _ = self
            .retention
            .apply(context, &self.binding.session_id, self.binding.generation)?;
        Ok(())
    }

    /// Mint a retention page descriptor for one delivered batch of observations.
    ///
    /// # Errors
    /// * `Uncertain` if the host has supplied a retention context and a previous page is still
    ///   unacknowledged.
    /// * `Bounds` if the observations cannot be digested.
    pub fn retention_page(
        &mut self,
        observations: &[HarnessObservation],
    ) -> Result<HarnessRetentionPage, AcpError> {
        self.retention.deliver(observations)
    }

    /// Pending hydration requests (none currently emitted by ACP).
    #[must_use]
    pub fn hydration_requests(&self) -> Vec<HarnessHydrationRequest> {
        self.retention.requests()
    }

    /// Optional background inventory page (unused by ACP).
    #[must_use]
    pub const fn take_inventory_page(&mut self) -> Option<HarnessInventoryPage> {
        None
    }

    /// Submit one user prompt as `NextTurn`.
    ///
    /// # Errors
    /// * Rejects steering, another session or a stale generation, a submission id reused with
    ///   different content, busy turn, pending permission requests, or disconnected transport.
    /// * Fails if the prompt cannot be written.
    pub fn submit(&mut self, submission: &HarnessSubmission) -> Result<HarnessReceipt, AcpError> {
        if let Some(call) = self.begin_selection(submission)? {
            return self.finish_selection(submission, call.wait());
        }
        self.send_prompt(submission)
    }

    // Wait outside the harness-wide lock. During the wait no other submission or model
    // change may interleave between the native selection and its prompt.
    pub(crate) fn begin_selection(
        &mut self,
        submission: &HarnessSubmission,
    ) -> Result<Option<PendingCall>, AcpError> {
        if self.selecting_for.is_some() {
            return Err(AcpError::Busy);
        }
        if submission.session_id != self.binding.session_id
            || submission.generation != self.binding.generation
        {
            return Err(AcpError::Stale);
        }
        if let Some((retained, _)) = self.submissions.get(&submission.submission_id) {
            return if retained == submission {
                Ok(None)
            } else {
                Err(AcpError::Stale)
            };
        }
        if self.fenced || self.server.is_closed() {
            return Err(AcpError::Disconnected);
        }
        if !matches!(submission.placement, HarnessPlacement::NextTurn) {
            return Err(AcpError::Unsupported);
        }
        if self.active_turn.is_some() || !self.pending_permissions.is_empty() {
            return Err(AcpError::Busy);
        }

        let Some(model) = &self.selected_model else {
            return Ok(None);
        };
        let pending = self.server.begin_call(
            "session/set_model",
            &json!({
                "sessionId": self.binding.native_session_id, "modelId": model,
            }),
        )?;
        self.selecting_for = Some(submission.submission_id.clone());
        Ok(Some(pending))
    }

    pub(crate) fn finish_selection(
        &mut self,
        submission: &HarnessSubmission,
        reply: Result<Value, AcpError>,
    ) -> Result<HarnessReceipt, AcpError> {
        if self.selecting_for.as_deref() != Some(&submission.submission_id) {
            return Err(AcpError::Stale);
        }
        self.selecting_for = None;
        if let Err(error) = reply
            .and_then(|value| check_selection(&value, self.selected_model.as_deref()).map(|_| ()))
        {
            self.stage_notice_once(
                "model_selection_failed",
                "Antigravity could not confirm the selected model. The message was not sent.",
            );
            // A selection timeout closes ACP. The setting may have changed, but
            // the prompt has definitely not been written to that transport.
            return Err(if error == AcpError::Uncertain && self.server.is_closed() {
                AcpError::Disconnected
            } else {
                error
            });
        }
        self.send_prompt(submission)
    }

    pub(crate) fn send_prompt(
        &mut self,
        submission: &HarnessSubmission,
    ) -> Result<HarnessReceipt, AcpError> {
        if let Some((_, receipt)) = self.submissions.get(&submission.submission_id) {
            return Ok(receipt.clone());
        }
        if self.fenced || self.server.is_closed() {
            return Err(AcpError::Disconnected);
        }
        self.display.begin_turn();
        let mut prompt = Vec::with_capacity(2);
        if let Some(instructions) = &self.pending_instructions {
            prompt.push(json!({
                "type": "text",
                "text": format!(
                    "{INSTRUCTIONS_OPEN}\n{instructions}\n{INSTRUCTIONS_CLOSE}"
                ),
            }));
        }
        prompt.push(json!({"type": "text", "text": submission.text}));
        let rpc_id = self.server.send_async_request(
            "session/prompt",
            &json!({
                "sessionId": self.binding.native_session_id,
                "prompt": prompt,
            }),
        )?;
        self.pending_instructions = None;

        let receipt = HarnessReceipt {
            submission_id: submission.submission_id.clone(),
            attempt_id: submission.attempt_id.clone(),
            session_id: submission.session_id.clone(),
            generation: submission.generation,
            state: HarnessDeliveryState::DeliveryAttempted,
            native_request_id: Some(self.frame_id(rpc_id)),
        };
        // Sent, and no other is taken while its turn runs, so the running one is never dropped.
        self.submissions.settle(
            &submission.submission_id,
            (submission.clone(), receipt.clone()),
        );
        self.active_turn = Some(ActiveTurn {
            attempt: HarnessAttemptIdentity {
                submission_id: submission.submission_id.clone(),
                attempt_id: submission.attempt_id.clone(),
            },
            rpc_id,
            cancel_requested: false,
        });
        Ok(receipt)
    }

    /// Answer an outstanding `session/request_permission` interaction or waiting subagent
    /// approval.
    ///
    /// # Errors
    /// * `Stale` for another session or generation, unknown/withdrawn requests, or a response id
    ///   reused with different content.
    /// * `Protocol` for a response that does not fit the interaction, such as an answer or
    ///   assistance, and `Unsupported` for allowing a request that offers no one-time allow option.
    /// * `Disconnected` if the transport is closed or the reply cannot be written.
    /// * `Uncertain` if a subagent answer cannot be queued.
    pub fn respond(&mut self, response: &HarnessResponse) -> Result<(), AcpError> {
        if response.session_id != self.binding.session_id
            || response.generation != self.binding.generation
        {
            return Err(AcpError::Stale);
        }
        if let Some(retained) = self.responses.get(&response.response_id) {
            return if retained == response {
                Ok(())
            } else {
                Err(AcpError::Stale)
            };
        }
        if self.fenced || self.server.is_closed() {
            return Err(AcpError::Disconnected);
        }
        if self.bridged.contains_key(&response.request_id) {
            return self.respond_subagent(response);
        }
        let pending = self
            .pending_permissions
            .get(&response.request_id)
            .ok_or(AcpError::Stale)?;
        response
            .validate_for(&pending.interaction)
            .map_err(|_| AcpError::Protocol)?;

        let outcome = match &response.value {
            HarnessResponseValue::Approval { approved: true, .. } => {
                let option_id = pending
                    .allow_option_id
                    .as_deref()
                    .ok_or(AcpError::Unsupported)?;
                json!({
                    "outcome": {
                        "outcome": "selected",
                        "optionId": option_id,
                    }
                })
            }
            HarnessResponseValue::Approval {
                approved: false, ..
            } => {
                // ACP can only express a denial through a reject option; without one the
                // closest native answer is the `cancelled` outcome.
                pending.deny_option_id.as_deref().map_or_else(
                    || json!({ "outcome": { "outcome": "cancelled" } }),
                    |option_id| {
                        json!({
                            "outcome": {
                                "outcome": "selected",
                                "optionId": option_id,
                            }
                        })
                    },
                )
            }
            HarnessResponseValue::Cancel => {
                json!({ "outcome": { "outcome": "cancelled" } })
            }
            HarnessResponseValue::Answer { .. } | HarnessResponseValue::Assistance { .. } => {
                return Err(AcpError::Unsupported);
            }
        };

        let rpc_id = pending.rpc_id.clone();
        self.server.reply_result(&rpc_id, &outcome)?;
        self.pending_permissions.remove(&response.request_id);
        self.retain_response(response);
        Ok(())
    }

    /// Answer a waiting subagent step through agy's local language server.
    ///
    /// The answer is queued for the bridge thread; acknowledgement means it was accepted for
    /// delivery, and a failed delivery is reported and the step offered again.
    fn respond_subagent(&mut self, response: &HarnessResponse) -> Result<(), AcpError> {
        let bridged = self
            .bridged
            .get(&response.request_id)
            .ok_or(AcpError::Stale)?;
        response
            .validate_for(&bridged.interaction)
            .map_err(|_| AcpError::Protocol)?;
        let allow = match &response.value {
            HarnessResponseValue::Approval { approved, .. } => *approved,
            HarnessResponseValue::Cancel => false,
            HarnessResponseValue::Answer { .. } | HarnessResponseValue::Assistance { .. } => {
                return Err(AcpError::Unsupported);
            }
        };
        if !self.subagents.answer(
            &response.request_id,
            &bridged.cascade_id,
            &bridged.waiting,
            allow,
        ) {
            return Err(AcpError::Uncertain);
        }
        self.bridged.remove(&response.request_id);
        self.answered.insert(response.request_id.clone());
        self.retain_response(response);
        Ok(())
    }

    fn retain_response(&mut self, response: &HarnessResponse) {
        self.responses
            .settle(&response.response_id, response.clone());
    }

    /// Send ACP `session/cancel` for the currently active turn and answer every pending
    /// `session/request_permission` with the `cancelled` outcome, as ACP requires after a cancel.
    ///
    /// An interrupt only ever targets a running turn: with no active turn, or when
    /// `expected_submission_id` names a submission other than the active one (the turn the user
    /// meant to stop already ended and a later one started), nothing is sent and `Ok(false)` is
    /// returned. `Ok(true)` means the cancel was written. If the prompt then stays unanswered for
    /// two seconds, the native process is killed.
    ///
    /// # Errors
    /// * Rejects stale generation or disconnected transport.
    pub fn interrupt_active(
        &mut self,
        generation: u64,
        expected_submission_id: Option<&str>,
    ) -> Result<bool, AcpError> {
        if generation != self.binding.generation {
            return Err(AcpError::Stale);
        }
        if self.fenced || self.server.is_closed() {
            return Err(AcpError::Disconnected);
        }
        let Some(turn) = self.active_turn.as_mut() else {
            return Ok(false);
        };
        if expected_submission_id.is_some_and(|expected| expected != turn.attempt.submission_id) {
            return Ok(false);
        }
        self.server.arm_cancel(turn.rpc_id)?;
        turn.cancel_requested = true;
        self.server.notify(
            "session/cancel",
            &json!({
                "sessionId": self.binding.native_session_id,
            }),
        )?;
        self.cancel_pending_permissions();
        // agy stops the whole cascade tree on `session/cancel`, subagents included.
        self.end_turn_interactions();
        Ok(true)
    }

    /// Apply a mid-session model or permission-mode change via ACP RPC.
    ///
    /// # Errors
    /// * Returns `Rejected` if the native agent refuses the setting, `Unsupported` for a mode
    ///   the session does not offer, `Disconnected` if closed, or `Uncertain` if no
    ///   acknowledgement arrives in time, which also closes the transport.
    pub fn configure(&mut self, setting: &HarnessSessionSetting) -> Result<(), AcpError> {
        let pending = self.begin_configure(setting)?;
        let model = pending.wait()?;
        self.finish_configure(model.as_deref());
        Ok(())
    }

    /// Write a model or permission-mode change; the acknowledgement is awaited separately so
    /// callers need not hold shared state while the native agent answers.
    ///
    /// # Errors
    /// * Returns `Unsupported` for a mode the session does not offer, or `Disconnected`.
    pub fn begin_configure(
        &mut self,
        setting: &HarnessSessionSetting,
    ) -> Result<PendingConfigure, AcpError> {
        if self.fenced || self.server.is_closed() {
            return Err(AcpError::Disconnected);
        }
        if self.selecting_for.is_some() {
            return Err(AcpError::Busy);
        }
        match setting {
            HarnessSessionSetting::Model { model_id } => Ok(PendingConfigure {
                call: self.server.begin_call(
                    "session/set_model",
                    &json!({
                        "sessionId": self.binding.native_session_id,
                        "modelId": model_id,
                    }),
                )?,
                model: Some(model_id.clone()),
            }),
            HarnessSessionSetting::PermissionMode { mode } => {
                let mode_id = self.resolve_mode(*mode)?;
                Ok(PendingConfigure {
                    call: self.server.begin_call(
                        "session/set_mode",
                        &json!({
                            "sessionId": self.binding.native_session_id,
                            "modeId": mode_id,
                        }),
                    )?,
                    model: None,
                })
            }
        }
    }

    /// Record an acknowledged configuration change.
    pub fn finish_configure(&mut self, model: Option<&str>) {
        if let Some(model_id) = model {
            self.selected_model = Some(model_id.to_owned());
        }
    }

    /// Native mode id for a Bcode permission mode, checked against the advertised modes.
    fn resolve_mode(&self, mode: HarnessPermissionMode) -> Result<String, AcpError> {
        let candidates: &[&str] = match mode {
            HarnessPermissionMode::Default => &["default"],
            HarnessPermissionMode::AcceptEdits => &["accept-edits", "acceptEdits", "accept_edits"],
            HarnessPermissionMode::Plan => &["plan"],
        };
        match &self.available_modes {
            Some(available) if !available.is_empty() => candidates
                .iter()
                .find(|candidate| available.contains(**candidate))
                .map(|candidate| (*candidate).to_owned())
                .ok_or(AcpError::Unsupported),
            _ => Ok(candidates[0].to_owned()),
        }
    }

    /// Drain inbound ACP events and return up to `limit` normalized observations.
    ///
    /// A `limit` of 0 counts as 1.
    ///
    /// # Errors
    /// * Fails if retention backpressure forbids advancing.
    pub fn observe(
        &mut self,
        limit: usize,
    ) -> Result<(Vec<HarnessObservation>, HarnessCompleteness), AcpError> {
        if !self.retention.ready() {
            return Err(AcpError::Uncertain);
        }
        let max_items = limit.max(1);
        self.pump_transport(MAX_PUMPED_EVENTS_PER_CYCLE);

        let mut out = Vec::new();
        let mut bytes = 0_usize;
        while out.len() < max_items {
            let Some(next) = self.staged.front() else {
                break;
            };
            let size = serde_json::to_vec(next).map_or(0, |encoded| encoded.len());
            if !out.is_empty() && bytes.saturating_add(size) > MAX_HARNESS_WIRE_BYTES / 2 {
                break;
            }
            bytes = bytes.saturating_add(size);
            if let Some(obs) = self.staged.pop_front() {
                out.push(obs);
            }
        }

        let completeness = if self.gap_pending {
            self.gap_pending = false;
            HarnessCompleteness::Gap
        } else if self.staged.is_empty() {
            HarnessCompleteness::Complete
        } else {
            HarnessCompleteness::Partial
        };
        Ok((out, completeness))
    }

    /// Current orthogonal execution status snapshot.
    #[must_use]
    pub fn status(&self) -> HarnessExecutionStatus {
        let connectivity = if self.fenced || self.server.is_closed() {
            HarnessConnectivity::Disconnected
        } else {
            HarnessConnectivity::Connected
        };
        let activity = if connectivity == HarnessConnectivity::Connected {
            // Sending session/cancel does not settle the prompt.
            if self.active_turn.is_some() {
                HarnessActivity::Running
            } else {
                HarnessActivity::Idle
            }
        } else {
            // Without the native process nothing proves what an in-flight turn did.
            HarnessActivity::Unknown
        };
        let attention = if self.pending_permissions.is_empty() && self.bridged.is_empty() {
            HarnessAttention::None
        } else {
            HarnessAttention::Approval
        };
        HarnessExecutionStatus {
            connectivity,
            activity,
            attention,
            continuation: HarnessContinuation::Unknown,
            completeness: if self.gap_pending {
                HarnessCompleteness::Gap
            } else {
                HarnessCompleteness::Complete
            },
        }
    }

    /// Return current status for read-only reconciliation.
    ///
    /// # Errors
    /// * Never returns an error.
    pub fn reconcile(&mut self) -> Result<HarnessExecutionStatus, AcpError> {
        self.pump_transport(16);
        Ok(self.status())
    }

    /// Send `session/close` (an ACP request, when advertised) and close the transport. The
    /// reply is not awaited: stdin closes next and the supervisor grants the native process a
    /// bounded grace before forcing termination.
    pub fn send_close(&mut self) {
        self.mcp_bridge = None;
        if self.server.capabilities().close && !self.server.is_closed() {
            let _ = self.server.send_request_detached(
                "session/close",
                &json!({
                    "sessionId": self.binding.native_session_id,
                }),
            );
        }
        self.server.close();
    }

    fn pump_transport(&mut self, max_events: usize) {
        if self.fenced {
            // A fenced transport never normalizes further native output.
            let _ = self.server.drain_events(usize::MAX);
        } else {
            for event in self.server.drain_events(max_events) {
                if self.fenced {
                    break;
                }
                match event {
                    InboundEvent::Notification { method, params } => {
                        self.handle_notification(&method, &params);
                    }
                    InboundEvent::ServerRequest { id, method, params } => {
                        self.handle_server_request(id, &method, &params);
                    }
                    InboundEvent::AsyncReply { id, message } => {
                        self.handle_async_reply(id, &message);
                    }
                    InboundEvent::MalformedFrame(code) => {
                        self.stage_notice_once(code, "Skipped malformed native ACP frame");
                    }
                }
            }
            self.sync_subagents();
            // Frames received before the loss must be normalized before the loss is reported,
            // so final text and terminal results are never ordered after the disconnect.
            if self.server.has_queued_events() {
                return;
            }
        }

        if self.server.is_overflowed() && !self.fenced {
            self.fenced = true;
            self.gap_pending = true;
            self.active_turn = None;
            self.withdraw_all_permissions();
            self.end_turn_interactions();
            self.display.clear();
            self.stage_notice_once(
                "native_queue_overflow",
                "Antigravity output exceeded bounded queue; transport closed",
            );
        }

        if self.server.is_closed() && !self.reported_disconnect {
            self.reported_disconnect = true;
            // Native output after the last received frame is lost; never claim completeness,
            // and never synthesize a terminal outcome for an in-flight turn.
            self.gap_pending = true;
            self.active_turn = None;
            self.withdraw_all_permissions();
            self.end_turn_interactions();
            if let Some(flushed) = self.display.flush_active() {
                self.push_observation(flushed, Vec::new());
            }
            self.display.clear();
            let status = self.status();
            self.push_observation(HarnessObservationKind::Status { status }, Vec::new());
        }
    }

    fn handle_notification(&mut self, method: &str, params: &Value) {
        if method != "session/update" {
            return;
        }
        if let Some(sid) = params.get("sessionId").and_then(Value::as_str)
            && sid != self.binding.native_session_id
        {
            // Native session identity mismatch fences the transport immediately.
            self.fenced = true;
            self.gap_pending = true;
            self.server.close();
            self.stage_notice_once(
                "native_session_mismatch",
                "Antigravity reported an unexpected session identity",
            );
            return;
        }
        let Some(update) = params.get("update") else {
            return;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return;
        };
        match kind {
            "agent_message_chunk" => {
                if let Some(text) = extract_chunk_text(update)
                    && let Some(flushed) = self.display.push_chunk(HarnessLiveStream::Text, text)
                {
                    self.push_observation(flushed, Vec::new());
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = extract_chunk_text(update)
                    && let Some(flushed) =
                        self.display.push_chunk(HarnessLiveStream::Reasoning, text)
                {
                    self.push_observation(flushed, Vec::new());
                }
            }
            "tool_call" | "tool_call_update" => {
                if self.active_turn.is_some() && launches_subagents(update) {
                    self.subagents.set_active(true);
                }
                let observations = self.display.project_tool_update(update);
                for obs in observations {
                    self.push_observation(obs, Vec::new());
                }
            }
            "config_option_update" => {
                if let Some(options) = update.get("configOptions").and_then(Value::as_array) {
                    for opt in options {
                        if opt.get("id").and_then(Value::as_str) == Some("model")
                            && let Some(val) = opt.get("currentValue").and_then(Value::as_str)
                        {
                            self.display.set_model(Some(val));
                        }
                    }
                }
            }
            // Routine/unrecognized ACP updates that do not need transcript items.
            _ => {}
        }
    }

    fn handle_server_request(&mut self, id: Value, method: &str, params: &Value) {
        if method != "session/request_permission" {
            let _ = self
                .server
                .reply_error(&id, -32601, "Unsupported client method");
            return;
        }
        if let Some(sid) = params.get("sessionId").and_then(Value::as_str)
            && sid != self.binding.native_session_id
        {
            let _ = self
                .server
                .reply_error(&id, -32602, "Mismatched session identity");
            return;
        }
        if let Some(flushed) = self.display.flush_active() {
            self.push_observation(flushed, Vec::new());
        }

        if self
            .active_turn
            .as_ref()
            .is_some_and(|turn| turn.cancel_requested)
        {
            self.cancel_permission(&id);
            return;
        }
        let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
        let tool_name = native_tool_name(tool_call);
        let input_preview = format_permission_preview(tool_call);
        let title = tool_call
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Native tool permission");

        let mut allow_option_id = None;
        let mut deny_option_id = None;
        let mut choices = Vec::new();
        if let Some(options) = params.get("options").and_then(Value::as_array) {
            for opt in options.iter().take(MAX_HARNESS_ITEMS) {
                let Some(option_id) = bounded_id(opt.get("optionId")) else {
                    continue;
                };
                let label = opt
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&option_id)
                    .to_owned();
                let kind = opt.get("kind").and_then(Value::as_str).unwrap_or_default();
                // Only one-shot options answer one approval; `*_always` options would persist
                // a native rule the user never chose. Ids are a fallback only without a kind.
                let is_allow_once = kind == "allow_once"
                    || (kind.is_empty() && option_id.eq_ignore_ascii_case("allow"));
                let is_reject_once = kind == "reject_once"
                    || (kind.is_empty()
                        && (option_id.eq_ignore_ascii_case("deny")
                            || option_id.eq_ignore_ascii_case("reject")));
                if allow_option_id.is_none() && is_allow_once {
                    allow_option_id = Some(option_id.clone());
                } else if deny_option_id.is_none() && is_reject_once {
                    deny_option_id = Some(option_id.clone());
                }
                choices.push(HarnessChoice {
                    choice_id: option_id,
                    label,
                    description: None,
                });
            }
        }

        let request_id = format!("acp-perm-{}", uuid::Uuid::new_v4());
        let interaction = HarnessInteraction {
            request_id: request_id.clone(),
            session_id: self.binding.session_id.clone(),
            generation: self.binding.generation,
            kind: HarnessInteractionKind::Approval,
            prompt: format!("Approve native tool: {title}"),
            scope: tool_name
                .clone()
                .unwrap_or_else(|| "native_tool".to_owned()),
            choices,
            tool_name,
            input_preview,
        };
        if interaction.validate().is_err() {
            self.cancel_permission(&id);
            return;
        }
        self.pending_permissions.insert(
            request_id,
            PendingPermission {
                rpc_id: id,
                interaction: interaction.clone(),
                allow_option_id,
                deny_option_id,
            },
        );
        self.push_observation(
            HarnessObservationKind::Interaction { interaction },
            Vec::new(),
        );
    }

    fn handle_async_reply(&mut self, id: u64, message: &Value) {
        let Some(turn) = self.active_turn.as_ref() else {
            return;
        };
        if turn.rpc_id != id {
            return;
        }
        let turn = self.active_turn.take().expect("checked above");
        // The prompt is over; answer any leftover permission requests so none stay open
        // natively, and withdraw them from the host.
        self.cancel_pending_permissions();
        self.end_turn_interactions();

        if let Some(flushed) = self.display.flush_active() {
            self.push_observation(flushed, Vec::new());
        }

        let frame_id = self.frame_id(id);
        if let Some(err) = message.get("error") {
            let code = classify_acp_error(err);
            self.push_observation(
                HarnessObservationKind::Diagnostic {
                    code: code.to_owned(),
                    message: diagnostic_message(code).to_owned(),
                },
                vec![frame_id.clone()],
            );
            self.push_observation(
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal {
                        attempt: turn.attempt,
                        native_turn_id: None,
                        native_frame_id: Some(frame_id.clone()),
                        disposition: HarnessTerminalDisposition::Failed,
                        output: None,
                    },
                },
                vec![frame_id],
            );
            return;
        }

        let result = message.get("result").unwrap_or(&Value::Null);
        if let Some(usage) = result.get("usage")
            && let Some(obs) = Display::project_prompt_usage(usage)
        {
            self.push_observation(obs, vec![frame_id.clone()]);
        }

        let stop_reason = result
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn");
        let disposition = if stop_reason == "cancelled" {
            HarnessTerminalDisposition::Interrupted
        } else {
            HarnessTerminalDisposition::Completed
        };

        let output = self.display.last_finalized_text().map(str::to_owned);
        if let Some(text) = &output {
            self.push_observation(
                HarnessObservationKind::Result { text: text.clone() },
                vec![frame_id.clone()],
            );
        }

        self.push_observation(
            HarnessObservationKind::Execution {
                event: HarnessExecutionEvent::SubmissionTerminal {
                    attempt: turn.attempt,
                    native_turn_id: None,
                    native_frame_id: Some(frame_id.clone()),
                    disposition,
                    output,
                },
            },
            vec![frame_id],
        );
    }

    /// Withdraw pending permission interactions without answering them natively (the
    /// transport is gone or fenced).
    fn withdraw_all_permissions(&mut self) {
        let keys: Vec<String> = self.pending_permissions.keys().cloned().collect();
        for request_id in keys {
            self.pending_permissions.remove(&request_id);
            self.push_observation(
                HarnessObservationKind::InteractionWithdrawn { request_id },
                Vec::new(),
            );
        }
    }

    fn cancel_permission(&mut self, id: &Value) {
        let _ = self
            .server
            .reply_result(id, &json!({ "outcome": { "outcome": "cancelled" } }));
    }

    /// Answer every pending permission request with the ACP `cancelled` outcome and withdraw
    /// the matching host interactions.
    fn cancel_pending_permissions(&mut self) {
        let pending = std::mem::take(&mut self.pending_permissions);
        for (request_id, permission) in pending {
            self.cancel_permission(&permission.rpc_id);
            self.push_observation(
                HarnessObservationKind::InteractionWithdrawn { request_id },
                Vec::new(),
            );
        }
    }

    /// The turn ended (completed, cancelled or lost): end the questions it still asks the user
    /// through the tool bridge, stop polling for the subagents it launched and withdraw their
    /// outstanding approvals.
    fn end_turn_interactions(&mut self) {
        if let Some(bridge) = &self.mcp_bridge {
            bridge.end_questions();
        }
        self.subagents.set_active(false);
        self.answered.clear();
        self.bridge_version = None;
        let bridged = std::mem::take(&mut self.bridged);
        for request_id in bridged.into_keys() {
            self.push_observation(
                HarnessObservationKind::InteractionWithdrawn { request_id },
                Vec::new(),
            );
        }
    }

    /// Apply the bridge's latest view of the turn's native subagents: report status changes,
    /// offer newly waiting steps as approvals and withdraw steps that stopped waiting.
    fn sync_subagents(&mut self) {
        if !self.subagents.is_active() {
            return;
        }
        let update = self.subagents.read();
        for request_id in &update.failed_answers {
            // Offer the step again if it is still waiting.
            self.answered.remove(request_id);
            self.bridge_version = None;
            self.push_observation(
                HarnessObservationKind::Diagnostic {
                    code: "antigravity_subagent_answer_failed".to_owned(),
                    message: "Could not deliver an answer to an Antigravity subagent approval; it is offered again while it still waits".to_owned(),
                },
                Vec::new(),
            );
        }
        if update.unavailable {
            self.stage_notice_once(
                "antigravity_subagent_approvals_unavailable",
                "Antigravity subagents are running, but Bcode cannot reach Antigravity's local subagent API. A subagent that needs approval will wait indefinitely; interrupt the turn if it stops making progress",
            );
        }
        if self.bridge_version == Some(update.version) {
            return;
        }
        self.bridge_version = Some(update.version);
        let mut waiting = BTreeMap::new();
        for view in &update.subagents {
            self.report_subagent_status(view);
            if let Some(step) = &view.window.waiting {
                waiting.insert(subagent_request_id(&view.subagent.cascade_id, step), view);
            }
        }
        let gone: Vec<String> = self
            .bridged
            .keys()
            .filter(|request_id| !waiting.contains_key(*request_id))
            .cloned()
            .collect();
        for request_id in gone {
            self.bridged.remove(&request_id);
            self.push_observation(
                HarnessObservationKind::InteractionWithdrawn { request_id },
                Vec::new(),
            );
        }
        self.answered
            .retain(|request_id| waiting.contains_key(request_id));
        for (request_id, view) in waiting {
            if self.bridged.contains_key(&request_id) || self.answered.contains(&request_id) {
                continue;
            }
            let Some(step) = view.window.waiting.clone() else {
                continue;
            };
            let interaction = self.subagent_interaction(&request_id, view, &step);
            if interaction.validate().is_err() {
                continue;
            }
            self.push_observation(
                HarnessObservationKind::Interaction {
                    interaction: interaction.clone(),
                },
                Vec::new(),
            );
            self.bridged.insert(
                request_id,
                BridgedApproval {
                    cascade_id: view.subagent.cascade_id.clone(),
                    waiting: step,
                    interaction,
                },
            );
        }
    }

    fn report_subagent_status(&mut self, view: &SubagentView) {
        let status = subagent_status_line(view);
        let cascade_id = &view.subagent.cascade_id;
        if self.subagent_status.get(cascade_id) == Some(&status) {
            return;
        }
        if self.subagent_status.len() >= MAX_SUBAGENT_STATUSES
            && !self.subagent_status.contains_key(cascade_id)
        {
            self.subagent_status.pop_first();
        }
        self.subagent_status
            .insert(cascade_id.clone(), status.clone());
        self.push_observation(
            HarnessObservationKind::Subagent {
                native_agent_id: cascade_id.clone(),
                status,
            },
            Vec::new(),
        );
    }

    fn subagent_interaction(
        &self,
        request_id: &str,
        view: &SubagentView,
        step: &WaitingApproval,
    ) -> HarnessInteraction {
        let role = subagent_role(view);
        let what = step
            .description
            .as_deref()
            .or(step.target.as_deref())
            .or(step.tool_name.as_deref())
            .unwrap_or("native tool");
        let (what, _) = truncate_text(what, MAX_STATUS_TARGET_BYTES);
        HarnessInteraction {
            request_id: request_id.to_owned(),
            session_id: self.binding.session_id.clone(),
            generation: self.binding.generation,
            kind: HarnessInteractionKind::Approval,
            prompt: format!("Approve native tool for Antigravity subagent {role}: {what}"),
            scope: step
                .tool_name
                .clone()
                .unwrap_or_else(|| "native_tool".to_owned()),
            choices: vec![
                HarnessChoice {
                    choice_id: "allow".to_owned(),
                    label: "Allow".to_owned(),
                    description: None,
                },
                HarnessChoice {
                    choice_id: "deny".to_owned(),
                    label: "Deny".to_owned(),
                    description: None,
                },
            ],
            tool_name: step.tool_name.clone(),
            input_preview: step
                .arguments_json
                .as_deref()
                .map(|arguments| truncate_text(arguments, MAX_HARNESS_PREVIEW_BYTES).0),
        }
    }

    fn stage_notice_once(&mut self, code: &'static str, message: &str) {
        if self.reported_notices.insert(code) {
            self.push_observation(
                HarnessObservationKind::Diagnostic {
                    code: code.to_owned(),
                    message: message.to_owned(),
                },
                Vec::new(),
            );
        }
    }

    /// Native correlation for one ACP request of this connection. JSON-RPC ids restart with
    /// every `agy` process, and a resumed session's first prompt reuses the same id, so the id
    /// is scoped by ownership generation (as observation ids are): canonical storage treats a
    /// native correlation as one native turn for the whole session and refuses a second
    /// generation's result for it.
    fn frame_id(&self, rpc_id: u64) -> String {
        format!("acp-rpc-{}-{rpc_id}", self.binding.generation)
    }

    fn push_observation(&mut self, kind: HarnessObservationKind, native_correlations: Vec<String>) {
        self.observation_seq = self.observation_seq.saturating_add(1);
        let observation = HarnessObservation {
            observation_id: format!(
                "acp-obs-{}-{}",
                self.binding.generation, self.observation_seq
            ),
            session_id: self.binding.session_id.clone(),
            generation: self.binding.generation,
            native_correlations,
            completeness: HarnessCompleteness::Complete,
            kind,
        };
        if observation.validate().is_ok() {
            self.staged.push_back(observation);
        }
    }
}

/// ACP `mcpServers` entry of the tool bridge.
fn mcp_server_entry(bridge: &McpBridgeServer) -> Value {
    json!({
        "type": "http",
        "name": SERVER_NAME,
        "url": bridge.url(),
        "headers": [{ "name": "Authorization", "value": bridge.authorization() }],
    })
}

fn parse_available_modes(open_result: &Value) -> Option<BTreeSet<String>> {
    open_result
        .get("modes")
        .and_then(|modes| modes.get("availableModes"))
        .and_then(Value::as_array)
        .map(|modes| {
            modes
                .iter()
                .take(MAX_HARNESS_ITEMS)
                .filter_map(|mode| bounded_id(mode.get("id")))
                .collect::<BTreeSet<_>>()
        })
}

fn classify_acp_error(err: &Value) -> &'static str {
    if crate::auth::is_auth_required_error(Some(err)) {
        return "native_unauthorized";
    }
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if msg.contains("rate") || msg.contains("quota") || msg.contains("429") {
        "native_rate_limited"
    } else if msg.contains("context") || msg.contains("token") {
        "native_context_window"
    } else {
        "native_turn_failed"
    }
}

const fn diagnostic_message(code: &str) -> &'static str {
    match code.as_bytes() {
        b"native_unauthorized" => "Antigravity authentication is required",
        b"native_rate_limited" => "Antigravity rate limit or quota reached",
        b"native_context_window" => "Antigravity context window exceeded",
        _ => "Antigravity native turn failed",
    }
}

/// Stable request id of one waiting subagent step.
fn subagent_request_id(cascade_id: &str, step: &WaitingApproval) -> String {
    format!(
        "agy-subagent-{cascade_id}-{}-{}",
        step.trajectory_id, step.step_index
    )
}

fn subagent_role(view: &SubagentView) -> &str {
    view.subagent.role.as_deref().unwrap_or("(unnamed)")
}

/// One-line status of a subagent: its role and what it is doing.
fn subagent_status_line(view: &SubagentView) -> String {
    let role = subagent_role(view);
    if let Some(step) = &view.window.waiting {
        let target = step
            .target
            .as_deref()
            .or(step.tool_name.as_deref())
            .unwrap_or("native tool");
        let (target, _) = truncate_text(target, MAX_STATUS_TARGET_BYTES);
        return format!("{role} · waiting for approval: {target}");
    }
    if !view.subagent.running {
        return format!("{role} · idle");
    }
    view.window.running_tool.as_deref().map_or_else(
        || format!("{role} · running"),
        |tool| format!("{role} · running {tool}"),
    )
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn absent_and_null_models_are_unreported_but_conflicts_stop_selection() {
        for reply in [
            json!({}),
            json!({"currentModelId": null}),
            json!({"models":{"currentModelId":null}}),
        ] {
            assert_eq!(check_selection(&reply, Some("opus")), Ok(None));
        }
        for model in ["opus", "other"] {
            for reply in [
                json!({"models":{"currentModelId":model}}),
                json!({"models":{"currentModelId":null}, "currentModelId":model}),
            ] {
                let expected = if model == "opus" {
                    Ok(Some("opus"))
                } else {
                    Err(AcpError::Rejected)
                };
                assert_eq!(check_selection(&reply, Some("opus")), expected);
            }
        }
    }
}
