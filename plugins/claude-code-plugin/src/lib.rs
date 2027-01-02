#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Claude Code execution backend. The host owns admission and canonical persistence.
mod attribution;
mod auth;
mod broker_offers;
mod candidates;
mod capabilities;
mod config;
mod diagnostics;
mod environment;
mod execution;
mod host_sign_ins;
mod live;
mod machine_credentials;
mod machine_sign_in;
mod model_selection;
mod native_calls;
mod normalize;
mod observation_wake;
mod parent_bridge;
mod recovery;
mod retention;
mod sign_ins;
mod tool_bridge;
pub(crate) use attribution::RetainedAttribution;
pub use auth::native_login_handoff_data;
#[cfg(test)]
mod tests;

use bcode_claude_code::{ClaudeClient, ClaudeSession, Event, Settlement};
#[cfg(test)]
use bcode_harness_models::HarnessAuthCustody;
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAttemptIdentity, HarnessAttention, HarnessCapability,
    HarnessCompleteness, HarnessContractError, HarnessControlRequest, HarnessDeliveryState,
    HarnessFailure, HarnessInspection, HarnessInstance, HarnessInteractionKind,
    HarnessModelsRequest, HarnessModelsResponse, HarnessModelsResponseKind, HarnessObservation,
    HarnessObservationKind, HarnessObservationPage, HarnessObserveRequest, HarnessOpenRequest,
    HarnessOperation, HarnessPlacement, HarnessPreparedSession, HarnessReceipt,
    HarnessReconcileRequest, HarnessReconciliation, HarnessRecoveryRequest,
    HarnessRecoveryResponse, HarnessRequest, HarnessRequestKind, HarnessResponse,
    HarnessServiceResponse, HarnessServiceResponseKind, HarnessSessionTarget, HarnessSubmission,
    HarnessSupportLevel, MAX_HARNESS_WIRE_BYTES, ManagedToolQueueRequest, ManagedToolQueueResponse,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::definition::product_invocation;
use bcode_plugin_sdk::harness::{
    RetryMemory, ToolQueueAttempt, admit_harness_request, hold_tool_queue_drain,
};
use bcode_plugin_sdk::{ProductInvocationContext, activation};
use bmux_plugin_sdk::author::{self, Call, Declarations, Error, Plugin};
use config::{Config, InstanceConfig, InvocationCredential};
use normalize::Normalizer;
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

const PLUGIN_ID: &str = "bcode.claude-code";
const MAX_PROCESSES: usize = 32;
const MAX_RETAINED_MUTATIONS: usize = 256;
const MAX_RETAINED_OBSERVATIONS: usize = 256;
/// Staged native records pumped per durable page cycle; execution evidence still
/// stops the batch until the host acknowledges it.
const MAX_PUMPED_RECORDS_PER_PAGE: usize = 256;
/// When only transient live text is ready mid-stream, coalesce briefly (~100Hz) so nearby
/// deltas share a page without perceptible latency.
const LIVE_COALESCE: std::time::Duration = std::time::Duration::from_millis(10);
/// Vendor namespace for closed-vocabulary host-tool bridge telemetry observations.
const HOST_TOOLS_VENDOR_NAMESPACE: &str = "claude_code.host_tools";

struct StreamState {
    /// Signalled whenever native evidence arrives, so a waiting `observe` can return.
    wake: Arc<observation_wake::ObservationWake>,
    normalizer: Normalizer,
    observations: VecDeque<HarnessObservation>,
    /// Evidence was lost and the host has not yet committed a page saying so. It clears once
    /// that page is committed: a gap is reported, never a permanent state.
    gap: bool,
    /// Retention page that reports the current gap.
    gap_page: Option<String>,
    acknowledged: Option<String>,
    retention: retention::PageRetention,
    retired_attempts: Vec<HarnessAttemptIdentity>,
    native_calls: native_calls::NativeCalls,
}
impl StreamState {
    fn select_account(&mut self, mut account: sign_ins::Selection) -> Result<(), HarnessFailure> {
        let notice = self
            .normalizer
            .observation(account.notice())
            .ok_or(HarnessFailure::Unavailable)?;
        account.commit()?;
        self.normalizer.sign_in = Some(account);
        self.normalizer.report_api_key = false;
        self.push(vec![notice]);
        Ok(())
    }

    fn tool_diagnostic(&mut self, _identity: &str, diagnostic: diagnostics::Diagnostic) -> bool {
        // A bridge/request identity can recur across turns (bind, revoke, refresh).
        // Each emitted diagnostic is a distinct observation, not a mutation replay.
        // Host-tool bridge telemetry is operational evidence, not conversation content: it is
        // retained as closed-vocabulary vendor detail so it never becomes a transcript notice.
        let Some(observation) = self.normalizer.observation(HarnessObservationKind::Vendor {
            namespace: HOST_TOOLS_VENDOR_NAMESPACE.into(),
            detail: serde_json::json!({
                "code": diagnostic.code(),
                "message": diagnostic.message(),
            }),
        }) else {
            self.report_gap();
            return false;
        };
        self.push(vec![observation])
    }

    /// Queue observations for the host. Returns whether all were kept; when the host has
    /// fallen too far behind they are dropped and a gap is reported, but the native session
    /// continues either way.
    fn push(&mut self, observations: Vec<HarnessObservation>) -> bool {
        // Native evidence may be staged without producing observations yet; either way
        // the next page can differ, so wake any waiting observer.
        self.wake.notify();
        if self.observations.len().saturating_add(observations.len()) > MAX_RETAINED_OBSERVATIONS {
            self.report_gap();
            return false;
        }
        if observations
            .iter()
            .any(|value| value.completeness == HarnessCompleteness::Gap)
        {
            self.report_gap();
        }
        self.observations.extend(observations);
        true
    }

    /// Report lost evidence on the next committed page.
    fn report_gap(&mut self) {
        self.gap = true;
        self.gap_page = None;
    }
}
impl StreamState {
    fn disconnected(&mut self) {
        self.native_calls.clear();
        self.report_gap();
        let evidence = self.normalizer.connection_lost();
        let _ = self.push(evidence);
    }

    /// Apply the request's acknowledgement and hydration, then pump staged native records into
    /// the unoffered queue. Repeating the same request does not reapply either and offers
    /// nothing, though it can pump further staged records.
    fn advance(
        &mut self,
        prepared: &HarnessPreparedSession,
        observe: &HarnessObserveRequest,
    ) -> Result<(), HarnessFailure> {
        if !retained_target_matches(&self.normalizer.target, prepared, &observe.target) {
            return Err(HarnessFailure::StaleGeneration);
        }
        self.native_calls.decide(&observe.native_verdicts);
        let acknowledged = self.retention.apply(observe.retention.as_ref())?;
        for observation in &acknowledged {
            if self.observations.front().map(|item| &item.observation_id)
                != Some(&observation.observation_id)
            {
                return Err(HarnessFailure::Conflict);
            }
            self.observations.pop_front();
            self.normalizer
                .acknowledge_execution(&observation.observation_id);
            self.normalizer.acknowledge_record(observation);
            self.acknowledged = Some(observation.observation_id.clone());
        }
        if !acknowledged.is_empty() {
            self.retired_attempts
                .extend(self.normalizer.retire_acknowledged());
        }
        if self.gap_page.is_some() && self.gap_page.as_deref() == self.retention.acknowledged_page()
        {
            self.gap = false;
            self.gap_page = None;
        }
        if let Some(retention) = &observe.retention {
            self.normalizer
                .apply_hydration(&retention.hydration)
                .map_err(|_| HarnessFailure::Conflict)?;
        }
        if !self.retention.pending() {
            // Leave queue headroom: one native record can expand into several observations.
            let budget = usize::from(observe.limit)
                .min(MAX_RETAINED_OBSERVATIONS / 2)
                .saturating_sub(self.observations.len())
                .max(1);
            let staged = self
                .normalizer
                .pump_batch(budget, MAX_PUMPED_RECORDS_PER_PAGE);
            if !staged.is_empty() {
                self.push(staged);
            }
        }
        let (staged, unacknowledged, hydrating) = self.normalizer.pump_state();
        tracing::trace!(target: "bcode_claude_code_plugin", staged, unacknowledged, hydrating,
            retention_pending = self.retention.pending(), queued = self.observations.len(),
            acknowledged = acknowledged.len(), gap = self.gap, "observe advanced");
        Ok(())
    }

    /// Whether the next page carries evidence or a request the host must receive now.
    fn ready_to_offer(&self) -> bool {
        self.durable_ready() || self.normalizer.live_pending()
    }

    /// Ready for reasons other than transient live text.
    fn durable_ready(&self) -> bool {
        self.gap
            || self.retention.pending()
            || !self.observations.is_empty()
            || self.native_calls.unoffered()
            || !self.normalizer.hydration_requests().is_empty()
    }

    fn observation_page(
        &mut self,
        prepared: &HarnessPreparedSession,
        observe: &HarnessObserveRequest,
        settlement: &Settlement,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        self.advance(prepared, observe)?;
        let mut observations = Vec::new();
        let mut bytes = 0_usize;
        for observation in self.observations.iter().take(usize::from(observe.limit)) {
            let size = serde_json::to_vec(observation)
                .map_err(|_| HarnessFailure::InvalidRequest)?
                .len();
            if bytes.saturating_add(size) > MAX_HARNESS_WIRE_BYTES / 2 {
                break;
            }
            bytes += size;
            observations.push(observation.clone());
        }
        let hydration_requests = self.normalizer.hydration_requests();
        // A page with nothing to transfer (idle waits and live-only streaming pages) carries
        // no retention page. Retaining it would force one canonical page commit per
        // coalesced live window; without retention identical empty pages commit as exact
        // retries. Any observation, pending page, gap or hydration request keeps the
        // exact post-commit retention protocol.
        let retain = !observations.is_empty()
            || self.retention.pending()
            || self.gap
            || !hydration_requests.is_empty();
        let (retention, observations) = if retain {
            let (retention, observations) = self.retention.offer(observations)?;
            if self.gap && self.gap_page.is_none() {
                self.gap_page = Some(retention.page_id.clone());
            }
            (Some(retention), observations)
        } else {
            (None, observations)
        };
        let mut execution_status = normalize::status(settlement);
        if *settlement != Settlement::Uncertain
            && self
                .normalizer
                .pending
                .values()
                .any(|(interaction, _)| interaction.kind == HarnessInteractionKind::Assistance)
        {
            execution_status.attention = HarnessAttention::Assistance;
        }
        Ok(HarnessServiceResponseKind::Observations {
            response: HarnessObservationPage {
                // Transient: offered once, never retained and not covered by the digest.
                live: self.normalizer.take_live(),
                approval_inputs: self.normalizer.approval_inputs(&observations),
                native_calls: self.native_calls.offer(),
                retention,
                hydration_requests,
                inventory_page: self.normalizer.inventory_page(),
                next_after: observations
                    .last()
                    .map(|item| item.observation_id.clone())
                    .or_else(|| (!retain).then(|| observe.after.clone()).flatten()),
                observations,
                completeness: if self.gap {
                    HarnessCompleteness::Gap
                } else {
                    HarnessCompleteness::Complete
                },
                status: execution_status,
            },
        })
    }
}

fn retained_target_matches(
    retained: &HarnessSessionTarget,
    prepared: &HarnessPreparedSession,
    proposed: &HarnessSessionTarget,
) -> bool {
    if proposed.validate().is_err() {
        return false;
    }
    retained == proposed
        || matches!(proposed, HarnessSessionTarget::Prepared { session: value } if value == prepared)
}

struct Process {
    instance: HarnessInstance,
    open: HarnessOpenRequest,
    prepared: HarnessPreparedSession,
    /// Init-advertised native models; the only keys accepted by mid-session switching.
    models: Vec<bcode_claude_code::NativeModel>,
    client: ClaudeClient,
    stream: Arc<Mutex<StreamState>>,
    submissions: BTreeMap<String, (HarnessSubmission, HarnessReceipt)>,
    responses: RetryMemory<()>,
    controls: RetryMemory<()>,
    /// The latest close, once the process was reaped.
    released_close: Option<HarnessControlRequest>,
    /// The settings that sign it in, which it may read again as long as it runs.
    _settings: Option<tempfile::TempPath>,
}
impl Process {
    const fn closed(&self) -> bool {
        self.released_close.is_some()
    }
}
/// The managed Claude Code harness.
///
/// Operations on retained state run on the plugin's own runtime, which also drives the
/// retained native sessions, and serialize on that state; the host only awaits their answers.
/// Candidate discovery and login preparation run on that runtime without the state.
#[derive(Default)]
pub struct ClaudeCodePlugin {
    runtime: RetainedRuntime,
    state: Arc<tokio::sync::Mutex<PluginState>>,
}

#[derive(Default)]
pub(crate) struct PluginState {
    /// An operation panicked, so a mutation may be half recorded: refuse further work.
    failed: bool,
    accounts: sign_ins::Accounts,
    processes: BTreeMap<String, Process>,
    /// Failed opens are uncertain and cannot be silently repeated during this runtime.
    opens: BTreeMap<String, HarnessOpenRequest>,
    /// Native-auth-required opens reserve identity without launching a conversation.
    auth_prepared: BTreeMap<String, (HarnessInstance, HarnessPreparedSession)>,
    model_selections: BTreeMap<String, model_selection::RetainedSelection>,
    auth: auth::AuthFlows,
    /// What the host chose for the process of a session that is to be opened, by session.
    next_sign_ins: BTreeMap<String, host_sign_ins::Next>,
    tool_queues: BTreeMap<String, Arc<Mutex<tool_bridge::Queue>>>,
    /// Closed processes that made room for others, the oldest first.
    released: VecDeque<recovery::Released>,
}
impl PluginState {
    fn record_host_tools_status(process: &Process, identity: String) {
        let client = process.client.clone();
        let stream = Arc::clone(&process.stream);
        tokio::spawn(async move {
            let status = client.host_tools_status().await.unwrap_or("unavailable");
            if let Ok(mut stream) = stream.lock() {
                let _ = stream.tool_diagnostic(
                    &identity,
                    diagnostics::Diagnostic::NativeStatus(diagnostics::Connection::from_label(
                        status,
                    )),
                );
                drop(stream);
            }
        });
    }

    fn refresh_host_tools(process: &Process, identity: String) {
        let client = process.client.clone();
        let stream = Arc::clone(&process.stream);
        let counts = client.sdk_metadata_counts();
        if let Ok(mut state) = stream.lock() {
            let _ = state.tool_diagnostic(
                &format!("{identity}-metadata-before-refresh"),
                diagnostics::Diagnostic::Metadata { counts },
            );
            let _ = state.tool_diagnostic(
                &format!("{identity}-metadata-unavailable"),
                diagnostics::Diagnostic::MetadataUnavailable,
            );
        }
        tokio::spawn(async move {
            let outcome = client.refresh_sdk_catalogs_acknowledged().await;
            let counts = client.sdk_metadata_counts();
            if let Ok(mut state) = stream.lock() {
                let _ = state.tool_diagnostic(
                    &format!("{identity}-refresh"),
                    diagnostics::Diagnostic::Refresh(diagnostics::Refresh::classify(&outcome)),
                );
                let _ = state.tool_diagnostic(
                    &format!("{identity}-metadata"),
                    diagnostics::Diagnostic::Metadata { counts },
                );
            }
        });
    }

    fn complete_tool_queue(
        &self,
        scope: &bcode_harness_models::ManagedToolQueueScope,
        response: bcode_harness_models::ManagedToolResponse,
    ) -> Option<bcode_harness_models::ManagedToolQueueResponse> {
        let catalog_diagnostic = diagnostics::CatalogResponse::classify(&response.outcome);
        let diagnostic_id = response.request_id.clone();
        let completed = self
            .tool_queues
            .get(&scope.session_id)?
            .lock()
            .ok()?
            .complete(scope, response)
            .ok()?;
        if let Some((callback_id, response)) = completed {
            let process = self.processes.get(&scope.session_id)?;
            let client = process.client.clone();
            let stream = Arc::clone(&process.stream);
            tokio::spawn(async move {
                let delivered = client.respond(&callback_id, response).await.is_ok();
                if let Some(message) = catalog_diagnostic {
                    let identity = format!("{diagnostic_id}-catalog");
                    if let Ok(mut stream) = stream.lock() {
                        let _ = stream.tool_diagnostic(
                            &identity,
                            diagnostics::Diagnostic::CatalogDelivery {
                                response: message,
                                written: delivered,
                            },
                        );
                        drop(stream);
                    }
                }
            });
        }
        Some(bcode_harness_models::ManagedToolQueueResponse::Completed)
    }

    fn attempt_tool_queue(&mut self, request: ManagedToolQueueRequest) -> ToolQueueAttempt {
        let wait_millis = request.wait_millis();
        let changes = self
            .tool_queues
            .get(&request.scope().session_id)
            .and_then(|queue| queue.lock().ok().map(|queue| queue.changes()));
        ToolQueueAttempt::new(self.tool_queue(request), wait_millis, changes)
    }

    fn tool_queue(
        &mut self,
        request: bcode_harness_models::ManagedToolQueueRequest,
    ) -> bcode_harness_models::ManagedToolQueueResponse {
        use bcode_harness_models::{
            ManagedToolQueueRequest as Request, ManagedToolQueueResponse as Response,
        };
        (|| {
            let scope = request.scope().clone();
            match request {
                Request::Bind { .. } => {
                    // Only the host queue route admits this Bind. Existing inert SDK
                    // registration can activate after ordinary Open has prepared its target.
                    if let Some(process) = self.processes.get(&scope.session_id) {
                        let current = self.tool_queues.get(&scope.session_id)?;
                        if process.closed() || process.open.generation != scope.generation {
                            return None;
                        }
                        let mut queue = current.lock().ok()?;
                        if queue.scope() == Some(&scope) {
                            return Some(Response::Bound);
                        }
                        // The host must have revoked the prior principal. This queue existed
                        // at process launch; a process restored without it cannot gain tools.
                        if queue.scope().is_some() || !queue.bind(scope.clone()) {
                            return None;
                        }
                        drop(queue);
                        // The task waits outside this exclusive service call and queue lock.
                        // Until catalog delivery, observations explicitly mark metadata unavailable.
                        Self::refresh_host_tools(process, scope.bridge_id.clone());
                        Self::record_host_tools_status(process, scope.bridge_id.clone());
                        return Some(Response::Bound);
                    }
                    self.tool_queues.retain(|id, queue| {
                        self.processes.contains_key(id)
                            || queue.lock().is_ok_and(|queue| queue.scope().is_some())
                    });
                    if self.tool_queues.len() >= 128 {
                        return None;
                    }
                    let queue = self
                        .tool_queues
                        .entry(scope.session_id.clone())
                        .or_default();
                    if !queue.lock().ok()?.bind(scope) {
                        return None;
                    }
                    Some(Response::Bound)
                }
                Request::Drain { .. } => {
                    if let Some(process) = self.processes.get(&scope.session_id)
                        && (process.closed() || process.open.generation != scope.generation)
                    {
                        return None;
                    }
                    let requests = self
                        .tool_queues
                        .get(&scope.session_id)?
                        .lock()
                        .ok()?
                        .drain(&scope)?;
                    Some(Response::Requests { requests })
                }
                Request::Complete { response, .. } => self.complete_tool_queue(&scope, response),
                Request::Revoke { .. } => {
                    let replies = self
                        .tool_queues
                        .get(&scope.session_id)?
                        .lock()
                        .ok()?
                        .revoke(&scope)?;
                    if let Some(process) = self.processes.get(&scope.session_id) {
                        if let Ok(mut stream) = process.stream.lock() {
                            let _ = stream.tool_diagnostic(
                                &format!("{}-revoked", scope.bridge_id),
                                diagnostics::Diagnostic::QueueRevoked,
                            );
                        }
                        let client = process.client.clone();
                        tokio::spawn(async move {
                            for (id, response) in replies {
                                let _ = client.respond(&id, response).await;
                            }
                        });
                    }
                    Some(Response::Revoked)
                }
            }
        })()
        .unwrap_or(Response::Rejected)
    }
}

impl Plugin for ClaudeCodePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_harness_models::contract::v1::Harness>()
            .provide::<dyn bcode_harness_models::candidates_contract::v1::HarnessCandidates>()
            .provide::<dyn bcode_harness_models::models_contract::v1::HarnessModels>()
            .provide::<dyn bcode_machine_models::agent::v1::AgentSignIn>()
            .provide::<dyn bcode_harness_models::terminal_auth_contract::v1::HarnessTerminalAuth>()
            .provide::<dyn bcode_harness_models::sign_ins_contract::v1::HarnessSignIns>()
            .provide::<dyn bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue>()
            .provide::<dyn bcode_harness_models::recovery_contract::v1::HarnessRecovery>()
            .provide::<dyn bcode_machine_models::credential::v1::MachineCredential>()
            .provide::<dyn bcode_broker_models::offers::v1::BrokerOffers>()
            .provide::<dyn bcode_broker_models::refusals::v1::BrokerRefusals>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.release().await
    }
}

/// The Anthropic API key a configured instance may bill to, contributed at activation.
impl activation::point::Behavior for ClaudeCodePlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[], &[auth_contribution()]))
    }
}

fn auth_contribution() -> bcode_provider_auth_models::AuthProviderContribution {
    use bcode_provider_auth_models::{
        AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthProviderContribution,
    };
    AuthProviderContribution {
        purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
        external_sources: Vec::new(),
        schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
        provider_id: "claude-code".into(),
        display_name: "Claude Code".into(),
        methods: host_sign_ins::auth_methods(),
    }
}

bcode_plugin_sdk::harness_provider!(ClaudeCodePlugin, serve);

impl bcode_harness_models::candidates_contract::v1::HarnessCandidates for ClaudeCodePlugin {
    async fn discover_candidates(
        &self,
        cx: &Call,
        request: bcode_harness_models::HarnessCandidatesRequest,
    ) -> author::Result<bcode_harness_models::HarnessCandidatesResponse> {
        if request.validate().is_err() {
            return Err(Error::service(
                "invalid_request",
                "Incompatible candidate discovery request",
            ));
        }
        let environment = inspects_environment(cx);
        self.on_runtime(async move { candidates::discover_response(&request, environment).await })
            .await?
    }

    async fn prepare_candidate(
        &self,
        cx: &Call,
        request: bcode_harness_models::HarnessPrepareCandidateRequest,
    ) -> author::Result<bcode_harness_models::HarnessPrepareCandidateResponse> {
        if request.validate().is_err() || request.candidate.plugin_id != PLUGIN_ID {
            return Err(Error::service(
                "invalid_request",
                "Incompatible candidate preparation request",
            ));
        }
        let environment = inspects_environment(cx);
        self.on_runtime(async move { candidates::prepare_response(&request, environment).await })
            .await?
    }
}

impl bcode_harness_models::models_contract::v1::HarnessModels for ClaudeCodePlugin {
    async fn discover_models(
        &self,
        cx: &Call,
        request: HarnessModelsRequest,
    ) -> author::Result<HarnessModelsResponse> {
        self.serve_models(
            cx,
            bcode_harness_models::models_contract::OP_DISCOVER_MODELS.as_str(),
            request,
        )
        .await
    }

    async fn open_selected(
        &self,
        cx: &Call,
        request: HarnessModelsRequest,
    ) -> author::Result<HarnessModelsResponse> {
        self.serve_models(
            cx,
            bcode_harness_models::models_contract::OP_OPEN_SELECTED.as_str(),
            request,
        )
        .await
    }
}

/// Explicit native login preparation: it launches only the version probe, never the login, and
/// needs no plugin state.
impl bcode_harness_models::terminal_auth_contract::v1::HarnessTerminalAuth for ClaudeCodePlugin {
    async fn prepare_login(
        &self,
        cx: &Call,
        request: bcode_harness_models::HarnessLoginRequest,
    ) -> author::Result<bcode_harness_models::HarnessLoginReply> {
        let context = product_invocation(cx)?;
        self.installed_handoff(&context, request).await
    }
}

impl ClaudeCodePlugin {
    /// The login plan for the version that is installed now.
    async fn installed_handoff(
        &self,
        context: &ProductInvocationContext,
        request: bcode_harness_models::HarnessLoginRequest,
    ) -> author::Result<bcode_harness_models::HarnessLoginReply> {
        let (mut reply, options) = prepare_handoff(context, request)?;
        // The client must find the version that is installed now, which an update makes differ
        // from the configured one.
        reply.plan.expected_version = self
            .on_runtime(async move { options.verify().await })
            .await?
            .map_err(|_| {
                Error::service("unavailable", "Native executable reports no usable version")
            })?;
        Ok(reply)
    }
}

macro_rules! tool_queue_operations {
    ($($operation:ident),+ $(,)?) => {
        /// Every refusal is the same `Rejected`: the queue never says why.
        impl bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue for ClaudeCodePlugin {
            $(async fn $operation(
                &self,
                cx: &Call,
                request: ManagedToolQueueRequest,
            ) -> author::Result<ManagedToolQueueResponse> {
                self.serve_tool_queue(cx, stringify!($operation), request).await
            })+
        }
    };
}
tool_queue_operations!(bind, drain, complete, revoke);

impl bcode_harness_models::recovery_contract::v1::HarnessRecovery for ClaudeCodePlugin {
    async fn prepare_resume(
        &self,
        cx: &Call,
        request: HarnessRecoveryRequest,
    ) -> author::Result<HarnessRecoveryResponse> {
        self.serve_recovery(
            cx,
            bcode_harness_models::recovery_contract::OP_PREPARE_RESUME.as_str(),
            request,
        )
        .await
    }

    async fn release_transport(
        &self,
        cx: &Call,
        request: HarnessRecoveryRequest,
    ) -> author::Result<HarnessRecoveryResponse> {
        self.serve_recovery(
            cx,
            bcode_harness_models::recovery_contract::OP_RELEASE_TRANSPORT.as_str(),
            request,
        )
        .await
    }
}

fn configuration(context: &ProductInvocationContext) -> author::Result<Config> {
    context
        .config
        .typed()
        .map(Config::settled)
        .map_err(|_| Error::service("invalid_config", "Invalid Claude harness configuration"))
}

/// Whether installations are inspected with the daemon's sign-in variables, as they would run.
fn inspects_environment(cx: &Call) -> bool {
    product_invocation(cx)
        .and_then(|context| configuration(&context))
        .is_ok_and(|config| config.environment_sign_in)
}

fn state_unavailable() -> Error {
    Error::service("unavailable", "Claude harness state unavailable")
}

impl ClaudeCodePlugin {
    /// End the retained native sessions and the runtime reading them.
    async fn release(&self) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| Error::failed(error.to_string()))?;
        // Every operation ended with the runtime, so none holds the state.
        *self.state.lock().await = PluginState::default();
        Ok(())
    }

    /// Run `work` on the plugin's runtime, started by the first operation needing it, and
    /// await it from the host's executor.
    ///
    /// Work outlives an abandoned wait: a native mutation in progress is always recorded.
    async fn on_runtime<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> author::Result<T> {
        let runtime = self.runtime.get().map_err(|_| state_unavailable())?;
        runtime.spawn(work).await.map_err(|_| state_unavailable())
    }

    /// Run `work` with the retained state, one operation at a time.
    async fn on_state<T, F>(
        &self,
        work: impl FnOnce(StateGuard) -> F + Send + 'static,
    ) -> author::Result<T>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let state = Arc::clone(&self.state);
        self.on_runtime(async move { Ok(work(StateGuard::lock(state).await?).await) })
            .await?
    }

    async fn serve(
        &self,
        cx: &Call,
        operation: HarnessOperation,
        request: HarnessRequest,
    ) -> author::Result<HarnessServiceResponse> {
        admit_harness_request(&request, operation, PLUGIN_ID)?;
        let context = product_invocation(cx)?;
        let Some(selected) = configuration(&context)?
            .instances
            .remove(&request.instance.instance_id)
        else {
            return reply(&request, failure(HarnessFailure::Unavailable));
        };
        let credential = if launches_native_process(&request.kind) {
            InvocationCredential::read(&context, &selected, &request.instance).await
        } else {
            InvocationCredential::none()
        };
        if let HarnessRequestKind::Observe { request: observe } = &request.kind
            && observe.wait_millis > 0
        {
            let (state, request) = (Arc::clone(&self.state), request.clone());
            let cancellation = cx.cancellation().cloned().unwrap_or_default();
            self.on_runtime(async move {
                wait_for_observations(&state, &request, &cancellation).await;
            })
            .await?;
        }
        self.on_state(move |mut state| async move {
            let kind = Box::pin(state.invoke(&request, &selected, &credential))
                .await
                .unwrap_or_else(failure);
            reply(&request, kind)
        })
        .await?
    }

    async fn serve_models(
        &self,
        cx: &Call,
        operation: &str,
        request: HarnessModelsRequest,
    ) -> author::Result<HarnessModelsResponse> {
        if request.validate().is_err()
            || request.instance.plugin_id != PLUGIN_ID
            || request.kind.operation() != operation
        {
            return Err(Error::service(
                "invalid_request",
                "Model contract or operation mismatch",
            ));
        }
        let context = product_invocation(cx)?;
        let selected = match configuration(&context)?
            .instances
            .remove(&request.instance.instance_id)
        {
            Some(selected) => {
                let credential =
                    InvocationCredential::read(&context, &selected, &request.instance).await;
                Some((selected, credential))
            }
            None => None,
        };
        self.on_state(move |mut state| async move {
            let result = match selected {
                Some((selected, credential)) => {
                    state.invoke_models(&request, &selected, &credential).await
                }
                None => Err(HarnessFailure::Unavailable),
            };
            let response = HarnessModelsResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: request.request_id.clone(),
                instance_id: request.instance.instance_id.clone(),
                kind: result
                    .unwrap_or_else(|response| HarnessModelsResponseKind::Failure { response }),
            };
            response.validate_for(&request).map_err(|_| {
                Error::service("invalid_response", "Model response violates contract")
            })?;
            Ok(response)
        })
        .await?
    }

    /// Serve one tool queue request; a drain the host lets wait is held outside the state lock
    /// until a request is queued or the binding ends.
    async fn serve_tool_queue(
        &self,
        cx: &Call,
        operation: &str,
        request: ManagedToolQueueRequest,
    ) -> author::Result<ManagedToolQueueResponse> {
        if request.validate().is_err() || request.operation() != operation {
            return Ok(ManagedToolQueueResponse::Rejected);
        }
        let state = Arc::clone(&self.state);
        let cancellation = cx.cancellation().cloned().unwrap_or_default();
        let hold = Duration::from_millis(u64::from(request.wait_millis()));
        self.on_runtime(async move {
            hold_tool_queue_drain(
                || {
                    let (state, request) = (Arc::clone(&state), request.clone());
                    async move { Ok(StateGuard::lock(state).await?.attempt_tool_queue(request)) }
                },
                tokio::time::sleep(hold),
                &cancellation,
            )
            .await
        })
        .await?
    }

    async fn serve_recovery(
        &self,
        cx: &Call,
        operation: &str,
        request: HarnessRecoveryRequest,
    ) -> author::Result<HarnessRecoveryResponse> {
        let unavailable = || {
            Error::service(
                "recovery_unavailable",
                "Exact recovery evidence unavailable",
            )
        };
        if request.validate().is_err()
            || request.instance.plugin_id != PLUGIN_ID
            || request.kind.operation() != operation
        {
            return Err(unavailable());
        }
        let context = product_invocation(cx)?;
        let selected = configuration(&context)
            .map_err(|_| unavailable())?
            .instances
            .remove(&request.instance.instance_id)
            .ok_or_else(unavailable)?;
        self.on_state(move |mut state| async move { state.recovery_evidence(request, &selected) })
            .await?
            .map_err(|_| unavailable())
    }
}

/// The retained state held by one operation, marked failed when that operation panics.
struct StateGuard(tokio::sync::OwnedMutexGuard<PluginState>);

impl StateGuard {
    async fn lock(state: Arc<tokio::sync::Mutex<PluginState>>) -> author::Result<Self> {
        let state = Self(state.lock_owned().await);
        if state.failed {
            return Err(state_unavailable());
        }
        Ok(state)
    }
}

impl std::ops::Deref for StateGuard {
    type Target = PluginState;

    fn deref(&self) -> &PluginState {
        &self.0
    }
}

impl std::ops::DerefMut for StateGuard {
    fn deref_mut(&mut self) -> &mut PluginState {
        &mut self.0
    }
}

impl Drop for StateGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.failed = true;
        }
    }
}

/// Whether an operation may launch the native CLI, and so needs its billing credential.
const fn launches_native_process(kind: &HarnessRequestKind) -> bool {
    matches!(
        kind,
        HarnessRequestKind::Open { .. }
            | HarnessRequestKind::AuthStatus { .. }
            | HarnessRequestKind::AuthBegin { .. }
            | HarnessRequestKind::AuthContinue { .. }
            | HarnessRequestKind::AuthCancel { .. }
    )
}

/// Wait outside the state lock until the observed session has something to offer, the
/// bounded wait elapses, or the invocation is cancelled. Native records that produce no
/// observations are absorbed while waiting, so the page is not released early by them.
async fn wait_for_observations(
    state: &tokio::sync::Mutex<PluginState>,
    request: &HarnessRequest,
    cancellation: &bmux_plugin_sdk::ServiceCancellation,
) {
    let HarnessRequestKind::Observe { request: observe } = &request.kind else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(u64::from(observe.wait_millis));
    let ready = async {
        let mut coalesce_until = None;
        loop {
            let readiness = state
                .lock()
                .await
                .advance_observation(&request.instance, observe);
            match readiness {
                ObservationReadiness::Run => return,
                ObservationReadiness::Waiting(wake, seen) => wake.changed(seen).await,
                ObservationReadiness::LiveOnly(wake, seen) => {
                    // Let nearby deltas share one page for the whole window. Every native
                    // frame wakes this wait; the readiness check above returns early once
                    // durable evidence is ready or the live buffer nears its bounds.
                    let until =
                        *coalesce_until.get_or_insert_with(|| Instant::now() + LIVE_COALESCE);
                    if tokio::time::timeout_at(until, wake.changed(seen))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    };
    let waiter = cancellation.waiter();
    let cancelled = std::future::poll_fn(|cx| waiter.poll_cancelled(cx));
    tokio::select! {
        () = ready => {}
        () = tokio::time::sleep_until(deadline) => {}
        () = cancelled => {}
    }
}

/// What a waiting `observe` should do next.
enum ObservationReadiness {
    /// Run the operation now: durable evidence is ready, live text must not wait, or a
    /// failure must be reported.
    Run,
    /// Only transient live text is ready; a short coalescing wait is allowed.
    LiveOnly(Arc<observation_wake::ObservationWake>, u64),
    /// Nothing is ready; wait for the native reader.
    Waiting(Arc<observation_wake::ObservationWake>, u64),
}

impl PluginState {
    async fn invoke(
        &mut self,
        request: &HarnessRequest,
        selected: &InstanceConfig,
        credential: &InvocationCredential,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        selected.credential_selection(&request.instance)?;
        if request.instance.executable != selected.executable.to_string_lossy()
            || request.instance.config_namespace != selected.config_directory.to_string_lossy()
        {
            return Err(HarnessFailure::Policy);
        }
        match &request.kind {
            HarnessRequestKind::Inspect => {
                let options = selected.inspection_options(&request.instance)?;
                let mut capabilities = capabilities::capabilities(options.settlement_support);
                capabilities.authentication =
                    if sign_ins::Accounts::plan(selected, &request.instance)?.is_some() {
                        capabilities::plan_auth_capability()
                    } else if options.billing_route == bcode_claude_code::BillingRoute::ApiKey {
                        capabilities::api_auth_capability()
                    } else {
                        native_auth_capability(options.auth_support)
                    };
                Ok(HarnessServiceResponseKind::Inspection {
                    response: HarnessInspection {
                        native_version: selected.exact_version.clone(),
                        executable_identity: request.instance.executable.clone(),
                        config_namespace: request.instance.config_namespace.clone(),
                        capabilities,
                    },
                })
            }
            HarnessRequestKind::Open { request: open } => {
                self.open(&request.instance, open, selected, credential)
                    .await
            }
            HarnessRequestKind::Submit { target, submission } => {
                self.submit(&request.instance, target, submission).await
            }
            HarnessRequestKind::Observe { request: observe } => {
                self.observe(&request.instance, observe)
            }
            HarnessRequestKind::Respond { target, response } => {
                self.respond(&request.instance, target, response).await
            }
            HarnessRequestKind::Interrupt { request: control }
            | HarnessRequestKind::Close { request: control } => {
                self.control(
                    &request.instance,
                    control,
                    matches!(&request.kind, HarnessRequestKind::Close { .. }),
                )
                .await
            }
            HarnessRequestKind::Reconcile { request: reconcile } => {
                self.reconcile(&request.instance, reconcile)
            }
            HarnessRequestKind::Configure { request: configure } => {
                self.configure(&request.instance, configure).await
            }
            HarnessRequestKind::AuthStatus { verify: false } => {
                let options = self
                    .accounts
                    .probe(selected, &request.instance, credential)?;
                // If an active, connected Claude Code process is already running for this exact
                // instance and native-account auth is supported, return locally ready immediately
                // without spawning a redundant `claude auth status` subprocess.
                if options.billing_route == bcode_claude_code::BillingRoute::NativeAccount
                    && options.auth_support != bcode_claude_code::NativeAuthSupport::Unknown
                    && self.has_live_process_for(&request.instance)
                {
                    return Ok(live_native_auth_ready(&request.instance));
                }
                self.auth.invoke(request, &options).await
            }
            HarnessRequestKind::AuthStatus { verify: true }
            | HarnessRequestKind::AuthBegin { .. }
            | HarnessRequestKind::AuthContinue { .. }
            | HarnessRequestKind::AuthCancel { .. } => {
                if sign_ins::Accounts::plan(selected, &request.instance)?.is_some() {
                    return Err(HarnessFailure::Unsupported);
                }
                let options = selected.options_with_context(
                    &request.instance,
                    selected.config_directory.clone(),
                    None,
                    credential,
                )?;
                self.auth.invoke(request, &options).await
            }
        }
    }
    async fn submit(
        &mut self,
        instance: &HarnessInstance,
        target: &HarnessSessionTarget,
        submission: &HarnessSubmission,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        let process = self.process(instance, target)?;
        if let Some((original, receipt)) = process.submissions.get(&submission.submission_id) {
            return if original == submission {
                Ok(HarnessServiceResponseKind::Receipt {
                    response: receipt.clone(),
                })
            } else {
                Err(HarnessFailure::Conflict)
            };
        }
        if process.closed() {
            return Err(HarnessFailure::Unavailable);
        }
        if process.submissions.len() >= MAX_RETAINED_MUTATIONS {
            // Never evict exact UUID/attempt ownership while this process can emit frames.
            return Err(HarnessFailure::Unavailable);
        }
        if matches!(target, HarnessSessionTarget::Prepared { .. })
            && process
                .stream
                .lock()
                .map_err(|_| HarnessFailure::Unavailable)?
                .normalizer
                .submitted
        {
            return Err(HarnessFailure::Conflict);
        }
        if !matches!(submission.placement, HarnessPlacement::NextTurn) {
            return Err(HarnessFailure::Unsupported);
        }
        if process
            .stream
            .lock()
            .map_err(|_| HarnessFailure::Unavailable)?
            .normalizer
            .submitted
            && !process.client.can_submit_next_turn()
        {
            return Err(HarnessFailure::Conflict);
        }
        let mut receipt = HarnessReceipt {
            submission_id: submission.submission_id.clone(),
            attempt_id: submission.attempt_id.clone(),
            session_id: submission.session_id.clone(),
            generation: submission.generation,
            state: HarnessDeliveryState::DeliveryAttempted,
            native_request_id: None,
        };
        let (native_uuid, before) = {
            let mut stream = process
                .stream
                .lock()
                .map_err(|_| HarnessFailure::Unavailable)?;
            let uuid = stream
                .normalizer
                .retain_submission(submission)
                .map_err(|_| HarnessFailure::Conflict)?;
            let before = (
                std::mem::replace(&mut stream.normalizer.submitted, true),
                stream.normalizer.turn_id.take(),
            );
            drop(stream);
            (uuid, before)
        };
        process.submissions.insert(
            submission.submission_id.clone(),
            (submission.clone(), receipt.clone()),
        );
        // A completed write is not a native acceptance acknowledgement.
        let native_selection = match target {
            HarnessSessionTarget::Prepared { session: value } => {
                value.requested_native_session_id.as_deref()
            }
            HarnessSessionTarget::Confirmed { session: value } => {
                Some(value.native_session_id.as_str())
            }
        };
        let sent = process
            .client
            .submit_with_uuid(&submission.text, native_selection, native_uuid)
            .await;
        receipt.state = match sent.as_ref().map_err(submit_refusal) {
            Ok(_) => HarnessDeliveryState::DeliveryAttempted,
            Err(None) => HarnessDeliveryState::Uncertain,
            Err(Some(refusal)) => {
                // Nothing was sent, so nothing may wait for its end.
                process.submissions.remove(&submission.submission_id);
                if let Ok(mut stream) = process.stream.lock() {
                    stream.normalizer.forget_submission(submission, before);
                }
                return Err(refusal);
            }
        };
        process.submissions.insert(
            submission.submission_id.clone(),
            (submission.clone(), receipt.clone()),
        );
        Ok(HarnessServiceResponseKind::Receipt { response: receipt })
    }
    fn observe(
        &mut self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        let process = self.retained_process(instance, &observe.target)?;
        let mut stream = process
            .stream
            .lock()
            .map_err(|_| HarnessFailure::Unavailable)?;
        let page =
            stream.observation_page(&process.prepared, observe, &process.client.settlement());
        answer_native_calls(&process.client, &mut stream);
        let page = page?;
        let retired = std::mem::take(&mut stream.retired_attempts);
        drop(stream);
        for attempt in retired {
            let uuid = bcode_claude_code::SubmissionUuid::new(attempt.attempt_id.clone())
                .map_err(|_| HarnessFailure::Uncertain)?;
            process.client.retire_acknowledged_submission(&uuid);
            if process
                .submissions
                .get(&attempt.submission_id)
                .is_some_and(|(submission, _)| submission.attempt_id == attempt.attempt_id)
            {
                process.submissions.remove(&attempt.submission_id);
            }
        }
        Ok(page)
    }
    async fn respond(
        &mut self,
        instance: &HarnessInstance,
        target: &HarnessSessionTarget,
        response: &HarnessResponse,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        let process = self.process(instance, target)?;
        if process.responses.get(&response.response_id).is_some() {
            return Err(HarnessFailure::Uncertain);
        }
        if process.closed() {
            return Err(HarnessFailure::Unavailable);
        }
        let native = {
            let stream = process
                .stream
                .lock()
                .map_err(|_| HarnessFailure::Unavailable)?;
            if stream.normalizer.assistance_grant != process.open.parent_assistance {
                return Err(HarnessFailure::StaleGeneration);
            }
            stream
                .normalizer
                .response(response)
                .map_err(|_| HarnessFailure::StaleGeneration)?
        };
        if !process.responses.begin(&response.response_id, ()) {
            return Err(HarnessFailure::Unavailable);
        }
        let sent = process.client.respond(&response.request_id, native).await;
        if outcome_known(&sent) {
            process.responses.settle(&response.response_id, ());
        }
        sent.map_err(|_| HarnessFailure::Uncertain)?;
        process
            .stream
            .lock()
            .map_err(|_| HarnessFailure::Unavailable)?
            .normalizer
            .complete_callback(&response.request_id);
        Ok(HarnessServiceResponseKind::Acknowledged {
            mutation_id: response.response_id.clone(),
        })
    }
    async fn control(
        &mut self,
        instance: &HarnessInstance,
        control: &HarnessControlRequest,
        close: bool,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        // A process whose transport already ended can still be closed: its reap is the
        // release evidence that lets the conversation resume.
        let process = if close {
            // It is closed for whoever asks: the host asks again when it could not record that.
            if let Some(released) = self.released_close(instance, &control.target) {
                *released.close = control.clone();
                return Ok(HarnessServiceResponseKind::Acknowledged {
                    mutation_id: control.mutation_id.clone(),
                });
            }
            self.retained_process(instance, &control.target)?
        } else {
            self.process(instance, &control.target)?
        };
        if process.controls.get(&control.mutation_id).is_some() {
            return Err(HarnessFailure::Uncertain);
        }
        if !process.controls.begin(&control.mutation_id, ()) && !close {
            return Err(HarnessFailure::Unavailable);
        }
        if close {
            {
                let mut stream = process
                    .stream
                    .lock()
                    .map_err(|_| HarnessFailure::Unavailable)?;
                let withdrawn = stream.normalizer.invalidate_callbacks();
                // Offered on a later page if one is drained; overflow already marks a gap.
                let _ = stream.push(withdrawn);
            }
            process.client.terminate();
            // Signal/acknowledgement is not release. Only a successful supervisor OS
            // wait allows this process to become eligible for local capacity release.
            process
                .client
                .wait_reaped()
                .await
                .map_err(|_| HarnessFailure::Uncertain)?;
            process.released_close = Some(control.clone());
        } else {
            let sent = process.client.interrupt().await;
            if outcome_known(&sent) {
                process.controls.settle(&control.mutation_id, ());
            }
            sent.map_err(|_| HarnessFailure::Uncertain)?;
        }
        Ok(HarnessServiceResponseKind::Acknowledged {
            mutation_id: control.mutation_id.clone(),
        })
    }
    /// Apply one mid-session native setting. Acknowledged only after the correlated native
    /// control response; a retained mutation identity is never re-sent.
    async fn configure(
        &mut self,
        instance: &HarnessInstance,
        configure: &bcode_harness_models::HarnessConfigureRequest,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        use bcode_harness_models::{HarnessPermissionMode, HarnessSessionSetting};
        let process = self.process(instance, &configure.target)?;
        if process.controls.get(&configure.mutation_id).is_some() {
            return Err(HarnessFailure::Uncertain);
        }
        let result = match &configure.setting {
            HarnessSessionSetting::Model { model_id } => {
                // The picker also offers full IDs that Claude Code takes without listing them.
                if !process.models.iter().any(|model| &model.value == model_id)
                    && !bcode_claude_code::is_full_model_id(model_id)
                {
                    return Err(HarnessFailure::InvalidRequest);
                }
                if !process.client.can_submit_next_turn() {
                    // Never queue a switch behind an active foreground turn.
                    return Err(HarnessFailure::Conflict);
                }
                if !process.controls.begin(&configure.mutation_id, ()) {
                    return Err(HarnessFailure::Unavailable);
                }
                process
                    .client
                    .select_model(&process.models, model_id)
                    .await
                    .map(|_| ())
            }
            HarnessSessionSetting::PermissionMode { mode } => {
                if !process.controls.begin(&configure.mutation_id, ()) {
                    return Err(HarnessFailure::Unavailable);
                }
                process
                    .client
                    .set_permission_mode(match mode {
                        HarnessPermissionMode::Default => {
                            bcode_claude_code::PermissionMode::Default
                        }
                        HarnessPermissionMode::Plan => bcode_claude_code::PermissionMode::Plan,
                        HarnessPermissionMode::AcceptEdits => {
                            bcode_claude_code::PermissionMode::AcceptEdits
                        }
                    })
                    .await
            }
        };
        if outcome_known(&result) {
            process.controls.settle(&configure.mutation_id, ());
        }
        result.map_err(|error| configure_failure(&error))?;
        Ok(HarnessServiceResponseKind::Acknowledged {
            mutation_id: configure.mutation_id.clone(),
        })
    }
    fn reconcile(
        &self,
        instance: &HarnessInstance,
        reconcile: &HarnessReconcileRequest,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        let Some(process) = self.processes.get(&reconcile.session_id) else {
            return Ok(HarnessServiceResponseKind::Reconciled {
                response: HarnessReconciliation::Uncertain,
            });
        };
        let target = process
            .stream
            .lock()
            .map_err(|_| HarnessFailure::Unavailable)?
            .normalizer
            .target
            .clone();
        if target.generation() != reconcile.generation || process.instance != *instance {
            return Err(HarnessFailure::StaleGeneration);
        }
        let HarnessSessionTarget::Confirmed { session: binding } = target else {
            return Ok(HarnessServiceResponseKind::Reconciled {
                response: HarnessReconciliation::Uncertain,
            });
        };
        if reconcile
            .open_id
            .as_ref()
            .is_some_and(|id| id != &process.open.open_id)
            || reconcile
                .binding
                .as_ref()
                .is_some_and(|value| value != &binding)
        {
            return Err(HarnessFailure::Conflict);
        }
        let receipt = reconcile
            .submission_id
            .as_ref()
            .and_then(|id| process.submissions.get(id))
            .map(|(_, receipt)| receipt.clone());
        if let (Some(attempt), Some(receipt)) = (&reconcile.attempt_id, &receipt)
            && attempt != &receipt.attempt_id
        {
            return Err(HarnessFailure::Conflict);
        }
        if reconcile.submission_id.is_some() && receipt.is_none() {
            return Ok(HarnessServiceResponseKind::Reconciled {
                response: HarnessReconciliation::Uncertain,
            });
        }
        Ok(HarnessServiceResponseKind::Reconciled {
            response: HarnessReconciliation::Known {
                binding,
                receipt,
                status: normalize::status(&process.client.settlement()),
            },
        })
    }
    /// Advance a retained session's observation state for a waiting `observe`. Returns the
    /// wake handle and current sequence while the page can still wait; `Run` means the
    /// ordinary operation should run now (durable evidence ready, live text that must not
    /// wait, or a failure it will report).
    fn advance_observation(
        &self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
    ) -> ObservationReadiness {
        let Some(process) = self.processes.get(observe.target.session_id()) else {
            return ObservationReadiness::Run;
        };
        if process.instance != *instance || process.closed() {
            return ObservationReadiness::Run;
        }
        let Ok(mut stream) = process.stream.lock() else {
            return ObservationReadiness::Run;
        };
        let advanced = stream.advance(&process.prepared, observe);
        answer_native_calls(&process.client, &mut stream);
        if advanced.is_err()
            || stream.durable_ready()
            || stream.normalizer.live_near_capacity()
            || stream.normalizer.live_should_flush_immediately()
        {
            return ObservationReadiness::Run;
        }
        let wake = Arc::clone(&stream.wake);
        let seen = wake.sequence();
        if stream.ready_to_offer() {
            ObservationReadiness::LiveOnly(wake, seen)
        } else {
            ObservationReadiness::Waiting(wake, seen)
        }
    }

    fn has_live_process_for(&self, instance: &HarnessInstance) -> bool {
        self.processes.values().any(|process| {
            !process.closed()
                && process.instance.executable == instance.executable
                && process.instance.config_namespace == instance.config_namespace
                && process.instance.auth == instance.auth
                && process.client.settlement() != Settlement::Uncertain
        })
    }

    fn retained_process(
        &mut self,
        instance: &HarnessInstance,
        target: &HarnessSessionTarget,
    ) -> Result<&mut Process, HarnessFailure> {
        let process = self
            .processes
            .get_mut(target.session_id())
            .ok_or(HarnessFailure::Uncertain)?;
        if process.instance != *instance {
            return Err(HarnessFailure::Conflict);
        }
        let valid = {
            let stream = process
                .stream
                .lock()
                .map_err(|_| HarnessFailure::Unavailable)?;
            retained_target_matches(&stream.normalizer.target, &process.prepared, target)
        };
        if !valid {
            return Err(HarnessFailure::StaleGeneration);
        }
        Ok(process)
    }

    fn process(
        &mut self,
        instance: &HarnessInstance,
        target: &HarnessSessionTarget,
    ) -> Result<&mut Process, HarnessFailure> {
        let process = self.retained_process(instance, target)?;
        if process.closed() || !process.client.is_control_ready() {
            return Err(HarnessFailure::Uncertain);
        }
        Ok(process)
    }
    /// A later generation opening a conversation whose process this plugin closed and reaped
    /// replaces it; the closed process is only a record of an earlier generation.
    fn release_superseded_process(&mut self, open: &HarnessOpenRequest) {
        if self
            .processes
            .get(&open.session_id)
            .is_some_and(|process| process.closed() && process.open.generation < open.generation)
        {
            self.release_closed_processes();
        }
    }

    fn release_closed_processes(&mut self) {
        let closed: Vec<_> = self
            .processes
            .iter()
            .filter(|(_, process)| process.closed())
            .map(|(id, _)| id.clone())
            .collect();
        for id in closed {
            if let Some(process) = self.processes.remove(&id) {
                self.remember_released(process);
            }
            self.opens.remove(&id);
            self.model_selections.remove(&id);
            self.tool_queues.remove(&id);
        }
    }

    async fn open(
        &mut self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
        selected: &InstanceConfig,
        credential: &InvocationCredential,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        self.open_with_model(instance, open, selected, credential, None)
            .await
    }

    fn retained_open_response(
        &self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
    ) -> Result<Option<HarnessServiceResponseKind>, HarnessFailure> {
        if let Some(process) = self.processes.get(&open.session_id) {
            if process.closed() || !process.client.is_control_ready() {
                return Err(HarnessFailure::Uncertain);
            }
            if process.instance != *instance || process.open != *open {
                return Err(HarnessFailure::Conflict);
            }
            return Ok(Some(open_response(
                &process
                    .stream
                    .lock()
                    .map_err(|_| HarnessFailure::Unavailable)?
                    .normalizer
                    .target,
            )));
        }
        if let Some((retained_instance, prepared)) = self.auth_prepared.get(&open.session_id) {
            if retained_instance != instance || self.opens.get(&open.session_id) != Some(open) {
                return Err(HarnessFailure::Conflict);
            }
            return Ok(Some(HarnessServiceResponseKind::Prepared {
                response: prepared.clone(),
            }));
        }
        Ok(None)
    }

    // Reserve a host identity for managed auth without claiming a native conversation exists.
    async fn prepare_auth_only(
        &mut self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
        options: &bcode_claude_code::LaunchOptions,
    ) -> Result<Option<HarnessPreparedSession>, HarnessFailure> {
        let status = bcode_claude_code::auth_status(options)
            .await
            .map_err(|_| HarnessFailure::Unavailable)?;
        if status.logged_in {
            return Ok(None);
        }
        let native_version = bcode_claude_code::installed_version(
            &options.executable,
            &options.cwd,
            &options.environment,
        )
        .await
        .map_err(|_| HarnessFailure::Unavailable)?;
        let prepared = HarnessPreparedSession {
            open_id: open.open_id.clone(),
            session_id: open.session_id.clone(),
            instance_id: instance.instance_id.clone(),
            generation: open.generation,
            native_version,
            requested_native_session_id: Some(open.session_id.clone()),
        };
        prepared
            .validate()
            .map_err(|_| HarnessFailure::InvalidRequest)?;
        self.opens.insert(open.session_id.clone(), open.clone());
        self.auth_prepared.insert(
            open.session_id.clone(),
            (instance.clone(), prepared.clone()),
        );
        Ok(Some(prepared))
    }

    fn retain_open_selection(
        &mut self,
        open: &HarnessOpenRequest,
        model: Option<&bcode_harness_models::HarnessModelSelection>,
    ) {
        self.opens.insert(open.session_id.clone(), open.clone());
        if let Some(model) = model {
            self.model_selections.insert(
                open.session_id.clone(),
                model_selection::RetainedSelection {
                    selection: model.clone(),
                    evidence: None,
                },
            );
        }
    }

    /// What the host chose for the process that `open` starts, and the settings that give it. The
    /// plan of an operator alone decides for its instance.
    fn begin_next(
        &mut self,
        open: &HarnessOpenRequest,
        has_plan: bool,
        options: &mut bcode_claude_code::LaunchOptions,
    ) -> Result<(Option<host_sign_ins::Next>, Option<tempfile::TempPath>), HarnessFailure> {
        let next = (self.next_sign_ins.remove(&open.session_id))
            .filter(|next| !has_plan && next.generation == open.generation);
        let settings = match &next {
            Some(next) => next.apply(options)?,
            None => None,
        };
        Ok((next, settings))
    }

    async fn open_with_model(
        &mut self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
        selected: &InstanceConfig,
        credential: &InvocationCredential,
        model: Option<&bcode_harness_models::HarnessModelSelection>,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        credential.check_cancelled()?;
        self.release_superseded_process(open);
        if (self.opens.contains_key(&open.session_id)
            || self.processes.contains_key(&open.session_id))
            && !model_selection::same_selection(self.model_selections.get(&open.session_id), model)
        {
            return Err(HarnessFailure::Conflict);
        }
        if let Some(response) = self.retained_open_response(instance, open)? {
            return Ok(response);
        }
        // Closed instances release process capacity. Host admission must fence old canonical
        // open/submission identities across eviction and plugin restart.
        self.release_closed_processes();
        if self.opens.contains_key(&open.session_id) {
            return Err(HarnessFailure::Uncertain);
        }
        if self.opens.len() >= MAX_PROCESSES {
            return Err(HarnessFailure::Unavailable);
        }
        validate_open_selection(instance, open, selected)?;
        let (mut options, account) = self.accounts.open(selected, instance, open, credential)?;
        let (next, settings) = self.begin_next(open, account.is_some(), &mut options)?;
        if account.is_none()
            && model.is_none()
            && settings.is_none()
            && open.resume.is_none()
            && let Some(prepared) = self.prepare_auth_only(instance, open, &options).await?
        {
            return Ok(HarnessServiceResponseKind::Prepared { response: prepared });
        }
        // This DTO is correlation, not proof of authorization: host admission must
        // replace/verify client input against both current owner scopes before dispatch.
        let admitted_assistance_grant = open.parent_assistance.clone();
        if let Some(grant) = &admitted_assistance_grant {
            grant
                .validate_for(open)
                .map_err(|_| HarnessFailure::StaleGeneration)?;
        }
        // The SDK server is inert until an explicit host Bind. Keeping the queue object
        // from launch permits a later authorized owner to bootstrap it without
        // recreating the native process or inferring authority from its arguments.
        let tool_queue = {
            let queue = Arc::clone(self.tool_queues.entry(open.session_id.clone()).or_default());
            if let Ok(mut guard) = queue.lock() {
                guard.seed_advertisements(&open.bridged_tools);
            }
            Some(queue)
        };
        let mut sdk_servers = if admitted_assistance_grant.is_some() {
            vec![parent_bridge::SERVER.to_owned()]
        } else {
            Vec::new()
        };
        if tool_queue.is_some() {
            sdk_servers.push(tool_bridge::SERVER.to_owned());
        }
        credential.check_cancelled()?;
        self.retain_open_selection(open, model);
        let session = if open.resume.is_some() {
            ClaudeSession::spawn_with_sdk_servers(options, sdk_servers).await
        } else {
            ClaudeSession::spawn_new_with_sdk_servers(options, &open.session_id, sdk_servers).await
        }
        .map_err(|error| launch_failure(&error, HarnessFailure::Uncertain))?;
        let PreparedStream {
            client,
            prepared,
            opened,
            stream,
            model_evidence,
            models,
        } = prepare_stream(
            &session,
            instance,
            open,
            selected,
            admitted_assistance_grant,
            model,
        )
        .await?;
        if let Some(retained) = self.model_selections.get_mut(&open.session_id) {
            retained.evidence = model_evidence;
        }
        begin_sign_in(&stream, account, next, credential)?;
        let _reader = tokio::spawn(drain_session(session, Arc::clone(&stream), tool_queue));
        self.processes.insert(
            open.session_id.clone(),
            Process {
                instance: instance.clone(),
                open: open.clone(),
                prepared,
                models,
                client,
                stream,
                submissions: BTreeMap::new(),
                responses: RetryMemory::new(MAX_RETAINED_MUTATIONS),
                controls: RetryMemory::new(MAX_RETAINED_MUTATIONS),
                released_close: None,
                _settings: settings,
            },
        );
        Ok(opened)
    }
}
/// Note which sign-in a process began with, by the plan of an operator or the choice of the host.
fn begin_sign_in(
    stream: &Mutex<StreamState>,
    account: Option<sign_ins::Selection>,
    next: Option<host_sign_ins::Next>,
    credential: &InvocationCredential,
) -> Result<(), HarnessFailure> {
    if account.is_some() {
        credential.check_cancelled()?;
    }
    let mut stream = stream.lock().map_err(|_| HarnessFailure::Unavailable)?;
    if let Some(account) = account {
        stream.select_account(account)?;
    }
    if let Some(next) = next {
        let is_given = next.is_given();
        stream.normalizer.report_api_key &= !is_given && next.note.is_none();
        stream.normalizer.sign_in_ends = Some(if is_given {
            normalize::Ends::All
        } else {
            normalize::Ends::Paid
        });
        stream.normalizer.sign_in_note = next.note;
    }
    drop(stream);
    Ok(())
}

const fn launch_failure(
    error: &bcode_claude_code::Error,
    fallback: HarnessFailure,
) -> HarnessFailure {
    if matches!(error, bcode_claude_code::Error::SubscriptionAuthentication) {
        HarnessFailure::Authentication
    } else {
        fallback
    }
}

fn validate_open_selection(
    instance: &HarnessInstance,
    open: &HarnessOpenRequest,
    selected: &InstanceConfig,
) -> Result<(), HarnessFailure> {
    if let Some(binding) = &open.resume {
        recovery::validate_resume(instance, open, selected)?;
        if !recovery::resumable_version(&binding.native_version, selected)
            || binding.instance_id != instance.instance_id
        {
            return Err(HarnessFailure::Conflict);
        }
    } else {
        // Reserve the exact host UUID; only native confirmation establishes binding.
        bcode_claude_code::validate_session_uuid(&open.session_id)
            .map_err(|_| HarnessFailure::InvalidRequest)?;
    }
    Ok(())
}

fn native_auth_capability(support: bcode_claude_code::NativeAuthSupport) -> HarnessCapability {
    use bcode_claude_code::NativeAuthSupport;
    match support {
        NativeAuthSupport::VerifiedStatusAndLogin => HarnessCapability {
            support: HarnessSupportLevel::Constrained,
            constraints: vec![
                "Native account namespace only; explicit supported CLI login handoff, no invented auth RPC or API-key extraction".into(),
            ],
        },
        NativeAuthSupport::VerifiedStatus => HarnessCapability {
            support: HarnessSupportLevel::Constrained,
            constraints: vec![
                "Exact-version local auth status only; native login handoff is unsupported".into(),
            ],
        },
        NativeAuthSupport::Unknown => HarnessCapability {
            support: HarnessSupportLevel::Unsupported,
            constraints: vec![
                "Exact native auth status/login support has not been verified".into(),
            ],
        },
    }
}

struct PreparedStream {
    model_evidence: Option<bcode_harness_models::HarnessModelEvidence>,
    models: Vec<bcode_claude_code::NativeModel>,
    client: ClaudeClient,
    prepared: HarnessPreparedSession,
    opened: HarnessServiceResponseKind,
    stream: Arc<Mutex<StreamState>>,
}

async fn prepare_stream(
    session: &ClaudeSession,
    instance: &HarnessInstance,
    open: &HarnessOpenRequest,
    selected: &InstanceConfig,
    admitted_assistance_grant: Option<bcode_harness_models::HarnessAssistanceGrant>,
    model: Option<&bcode_harness_models::HarnessModelSelection>,
) -> Result<PreparedStream, HarnessFailure> {
    let client = session.client();
    let initialize = client
        .initialize_with_hooks(native_calls::hooks())
        .await
        .map_err(|_| HarnessFailure::Uncertain)?;
    let model_evidence = if let Some(model) = model {
        let evidence = client
            .select_model_before_prompt(&initialize, &model.model_id)
            .await
            .map_err(|error| match error {
                bcode_claude_code::Error::Refused(bcode_claude_code::Refusal::UnknownModel) => {
                    HarnessFailure::InvalidRequest
                }
                _ => HarnessFailure::Uncertain,
            })?;
        Some(bcode_harness_models::HarnessModelEvidence {
            requested_model_id: evidence.requested,
            effective_model_id: evidence.effective,
        })
    } else {
        None
    };
    if !client.is_control_ready() {
        return Err(HarnessFailure::Uncertain);
    }
    // An unusable model snapshot only disables mid-session switching; it never blocks open.
    let models = bcode_claude_code::available_models(&initialize).unwrap_or_default();
    // Bindings carry the actual probed executable version, which may drift from the
    // configured expected version. Tested-version membership gates verified features.
    let native_version = client.native_version().to_owned();
    let prepared = HarnessPreparedSession {
        open_id: open.open_id.clone(),
        session_id: open.session_id.clone(),
        instance_id: instance.instance_id.clone(),
        generation: open.generation,
        native_version: native_version.clone(),
        requested_native_session_id: Some(open.resume.as_ref().map_or_else(
            || open.session_id.clone(),
            |value| value.native_session_id.clone(),
        )),
    };
    prepared
        .validate()
        .map_err(|_| HarnessFailure::InvalidRequest)?;
    // An exact resume reopens the host-verified binding: `--resume=<id>` pins the native
    // session, so the open answers with that binding (at the new generation) instead of a
    // prepared target. Later native init must then name the same session or fail closed.
    // The binding keeps its recorded native version; the probed version only gates
    // verified features below.
    let initial_target = open.resume.as_ref().map_or_else(
        || HarnessSessionTarget::Prepared {
            session: prepared.clone(),
        },
        |binding| HarnessSessionTarget::Confirmed {
            session: binding.clone(),
        },
    );
    let mut normalizer = Normalizer::with_target(initial_target, open.open_id.clone());
    match client.identity_state() {
        bcode_claude_code::IdentityState::Confirmed { native_session_id } => {
            // Open itself carries confirmed evidence; no duplicate promotion event.
            normalizer
                .confirmation(&native_session_id)
                .map_err(|_| HarnessFailure::Uncertain)?;
        }
        bcode_claude_code::IdentityState::Prepared {
            requested_session_id,
        } if Some(&requested_session_id) == prepared.requested_native_session_id.as_ref() => {}
        _ => return Err(HarnessFailure::Uncertain),
    }
    let opened = open_response(&normalizer.target);
    normalizer.configure_execution(
        selected.verified_session_state && bcode_claude_code::is_tested_version(&native_version),
        open.resume.is_none(),
    );
    normalizer.enable_retention();
    normalizer.report_api_key = matches!(selected.billing, config::ApiBilling::Native { .. });
    normalizer.assistance_grant = admitted_assistance_grant;
    let stream = Arc::new(Mutex::new(StreamState {
        wake: Arc::default(),
        retention: retention::PageRetention::new(format!(
            "claude:{}:{}:{}",
            std::process::id(),
            open.generation,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| HarnessFailure::Unavailable)?
                .as_nanos()
        )),
        acknowledged: None,
        retired_attempts: Vec::new(),
        native_calls: native_calls::NativeCalls::new(&selected.config_directory),
        normalizer,
        observations: VecDeque::new(),
        gap: false,
        gap_page: None,
    }));
    Ok(PreparedStream {
        model_evidence,
        models,
        client,
        prepared,
        opened,
        stream,
    })
}

fn native_init_host_tools_status(value: &Value) -> &'static str {
    let Some(servers) = value.get("mcp_servers").and_then(Value::as_array) else {
        return "unknown";
    };
    if servers.len() > 256 {
        return "unknown";
    }
    let mut selected = servers
        .iter()
        .filter(|server| server["name"] == tool_bridge::SERVER);
    let Some(server) = selected.next() else {
        return "missing";
    };
    if selected.next().is_some() {
        return "unknown";
    }
    match server["status"].as_str() {
        Some("connected") => "connected",
        Some("failed") => "failed",
        Some("pending") => "pending",
        Some("disabled") => "disabled",
        Some("needs-auth") => "needs_auth",
        _ => "unknown",
    }
}

#[cfg(test)]
mod host_tools_diagnostic_tests {
    use super::*;

    #[test]
    fn recurring_bridge_diagnostics_have_distinct_canonical_observation_ids() {
        let prepared = HarnessPreparedSession {
            open_id: "open".into(),
            session_id: "session".into(),
            instance_id: "instance".into(),
            generation: 1,
            native_version: "tested-version".into(),
            requested_native_session_id: None,
        };
        let mut stream = StreamState {
            wake: Arc::default(),
            normalizer: Normalizer::with_target(
                HarnessSessionTarget::Prepared { session: prepared },
                "open".into(),
            ),
            observations: VecDeque::new(),
            gap: false,
            gap_page: None,
            acknowledged: None,
            retention: retention::PageRetention::new("diagnostic-test".into()),
            retired_attempts: Vec::new(),
            native_calls: native_calls::NativeCalls::default(),
        };
        for _ in 0..2 {
            assert!(stream.tool_diagnostic("same-bridge", diagnostics::Diagnostic::QueueRevoked));
        }
        assert_ne!(
            stream.observations[0].observation_id,
            stream.observations[1].observation_id
        );
        assert_eq!(stream.observations[0].kind, stream.observations[1].kind);
        // Bridge telemetry is retained evidence, never a user-facing diagnostic notice.
        assert!(matches!(
            &stream.observations[0].kind,
            HarnessObservationKind::Vendor { detail, .. }
                if detail["code"] == "host_tools_queue_revoked"
        ));
    }

    #[test]
    fn system_init_status_is_sanitized_and_does_not_guess_unknowns() {
        assert_eq!(
            native_init_host_tools_status(&serde_json::json!({"mcp_servers":[{
                "name":"bcode-tools", "status":"connected", "error":"SECRET", "config":{"url":"SECRET"},
            }]})),
            "connected"
        );
        assert_eq!(
            native_init_host_tools_status(&serde_json::json!({"mcp_servers":[]})),
            "missing"
        );
        assert_eq!(
            native_init_host_tools_status(&serde_json::json!({"mcp_servers":[{
                "name":"bcode-tools", "status":"future-status",
            }]})),
            "unknown"
        );
        assert_eq!(
            native_init_host_tools_status(&serde_json::json!({})),
            "unknown"
        );
    }
}

/// Send the host's verdicts to Claude Code. An answer that does not get there leaves the call
/// waiting, and Claude Code refuses it in the end.
fn answer_native_calls(client: &ClaudeClient, stream: &mut StreamState) {
    for (call_id, answer) in stream.native_calls.take_answers() {
        let client = client.clone();
        tokio::spawn(async move {
            let _ = client.respond(&call_id, answer).await;
        });
    }
}

/// Take in what `event` says about native tool calls that wait for the host's rules. Returns
/// whether that is all it says.
async fn handle_native_call(
    client: &ClaudeClient,
    reader_state: &Mutex<StreamState>,
    event: &Event,
) -> bool {
    // A lost lock leaves the callback to the caller, which rejects it.
    let answer = match event {
        Event::Callback {
            request_id,
            request,
        } => {
            let Ok(mut stream) = reader_state.lock() else {
                return false;
            };
            match stream.native_calls.admit(request_id, request) {
                native_calls::Admission::Other => return false,
                native_calls::Admission::Waits => {
                    stream.wake.notify();
                    return true;
                }
                native_calls::Admission::Answer(answer) => (request_id, answer),
            }
        }
        Event::CallbackCancelled { request_id } => {
            return reader_state
                .lock()
                .is_ok_and(|mut stream| stream.native_calls.withdraw(request_id));
        }
        _ => return false,
    };
    let _ = client.respond(answer.0, answer.1).await;
    true
}

async fn handle_tool_callback(
    client: &ClaudeClient,
    reader_state: &Mutex<StreamState>,
    queue: Option<&Arc<Mutex<tool_bridge::Queue>>>,
    request_id: &str,
    request: &bcode_claude_code::CallbackRequest,
) -> bool {
    let Some(queue) = queue else {
        return false;
    };
    let (handled, disposition) = queue.lock().map_or(
        (None, diagnostics::CallbackDisposition::Unavailable),
        |mut queue| {
            let bound = queue.scope().is_some();
            let action = queue.callback(request_id, request);
            let disposition = diagnostics::CallbackDisposition::classify(bound, action.as_ref());
            (action, disposition)
        },
    );
    if matches!(request, bcode_claude_code::CallbackRequest::McpMessage { server_name, message }
                    if server_name == "bcode-tools" && message["method"] == "tools/list")
        && let Ok(mut stream) = reader_state.lock()
    {
        let _ = stream.tool_diagnostic(
            &format!("{request_id}-disposition"),
            diagnostics::Diagnostic::Callback(disposition),
        );
    }
    let Some(action) = handled else {
        return false;
    };
    if let tool_bridge::CallbackAction::Reply(response) = action {
        let _ = client.respond(request_id, response).await;
    }
    true
}

/// Bind the stream to the conversation that Claude Code reported, unless it is already. The process
/// may have ended before its events are read: its conversation exists all the same, and can only be
/// resumed once it is confirmed.
fn confirm_reported_session(
    client: &bcode_claude_code::ClaudeClient,
    reader_state: &Mutex<StreamState>,
) -> Result<Vec<HarnessObservation>, HarnessContractError> {
    let Some(native_session_id) = client.reported_session_id() else {
        return Ok(Vec::new());
    };
    reader_state
        .lock()
        .map_or(Err(HarnessContractError::WrongOwner), |mut stream| {
            stream.normalizer.confirmation(&native_session_id)
        })
}

async fn normalize_session_event(
    client: &bcode_claude_code::ClaudeClient,
    reader_state: &Arc<Mutex<StreamState>>,
    event: Event,
) -> bool {
    let Ok(confirmation) = confirm_reported_session(client, reader_state) else {
        client.terminate();
        return false;
    };
    let unsupported_callback = if let Event::Callback { request_id, .. } = &event {
        Some(request_id.clone())
    } else {
        None
    };
    let reject_callback = reader_state.lock().map_or(None, |mut stream| {
        let mut observations = confirmation;
        observations.extend(stream.normalizer.event(event));
        let reject = unsupported_callback.filter(|id| !stream.normalizer.pending.contains_key(id));
        // Lost bookkeeping is reported as a gap; it never ends a live native session.
        stream.push(observations);
        reject
    });
    if let Some(id) = reject_callback {
        let _ = client
            .respond(&id, bcode_claude_code::CallbackResponse::Error)
            .await;
    }
    true
}

async fn drain_session(
    mut session: ClaudeSession,
    reader_state: Arc<Mutex<StreamState>>,
    tool_queue: Option<Arc<Mutex<tool_bridge::Queue>>>,
) {
    let ended = loop {
        let event = match session.next_event().await {
            Ok(event) => event,
            Err(error) => break Some(error),
        };
        if handle_native_call(&session.client(), &reader_state, &event).await {
            continue;
        }
        if let Event::Message(bcode_claude_code::NativeMessage::System(value)) = &event
            && value["subtype"] == "init"
            && let Ok(mut stream) = reader_state.lock()
        {
            let status = native_init_host_tools_status(value);
            let _ = stream.tool_diagnostic(
                "native-init",
                diagnostics::Diagnostic::SystemInit(diagnostics::Connection::from_label(status)),
            );
            drop(stream);
        }
        if let Event::Callback {
            request_id,
            request,
        } = &event
        {
            if matches!(request, bcode_claude_code::CallbackRequest::McpMessage { server_name, message }
                if server_name == "bcode-tools" && message["method"] == "tools/list")
                && let Ok(mut stream) = reader_state.lock()
            {
                let _ = stream.tool_diagnostic(
                    &format!("{request_id}-catalog-request"),
                    diagnostics::Diagnostic::Metadata {
                        counts: session.client().sdk_metadata_counts(),
                    },
                );
            }
            if handle_tool_callback(
                &session.client(),
                &reader_state,
                tool_queue.as_ref(),
                request_id,
                request,
            )
            .await
            {
                continue;
            }
            let bridge_call = reader_state.lock().map_or(None, |stream| {
                parent_bridge::handle(
                    request_id,
                    request,
                    &stream.normalizer.target,
                    stream
                        .normalizer
                        .assistance_grant
                        .as_ref()
                        .map(|grant| grant.scope.as_str()),
                )
            });
            if let Some(parent_bridge::BridgeCall::Reply(response)) = bridge_call {
                let _ = session.client().respond(request_id, response).await;
                continue;
            }
        }
        if !normalize_session_event(&session.client(), &reader_state, event).await {
            break None;
        }
    };
    if let Some(queue) = &tool_queue
        && let Ok(mut queue) = queue.lock()
        && let Some(scope) = queue.scope().cloned()
    {
        let _ = queue.revoke(&scope);
    }
    // No event may have come after the report, or only ones that are handled above.
    let confirmation =
        confirm_reported_session(&session.client(), &reader_state).unwrap_or_default();
    if let Ok(mut stream) = reader_state.lock() {
        stream.push(confirmation);
        if let Some(error) = ended
            && let Some(observation) = stream.normalizer.observation(connection_ended(&error))
        {
            stream.push(vec![observation]);
        }
        stream.disconnected();
    }
    session.close().await;
}

/// Why the native connection ended, for the conversation.
fn connection_ended(error: &bcode_claude_code::Error) -> HarnessObservationKind {
    let (code, message) = match error {
        bcode_claude_code::Error::Closed => (
            "native_process_ended",
            "the Claude Code process ended; resuming the conversation",
        ),
        bcode_claude_code::Error::Capacity => (
            "native_output_backlog",
            "stopped reading Claude Code because its output backed up; resuming the conversation",
        ),
        bcode_claude_code::Error::SessionIdentity => (
            "native_identity_mismatch",
            "Claude Code reported a different conversation, so Bcode stopped it",
        ),
        _ => (
            "native_protocol_error",
            "Claude Code's output could not be read; resuming the conversation",
        ),
    };
    HarnessObservationKind::Diagnostic {
        code: code.into(),
        message: message.into(),
    }
}

/// Whether it is known what became of something sent to the native side.
const fn outcome_known<T>(sent: &Result<T, bcode_claude_code::Error>) -> bool {
    !matches!(sent, Err(bcode_claude_code::Error::Uncertain))
}

/// Map a native control failure. Admission refusals happen before any native write, and a native
/// refusal changes nothing; a mismatched acknowledgment is reported as uncertain. Nothing is retried.
const fn configure_failure(error: &bcode_claude_code::Error) -> HarnessFailure {
    match error {
        bcode_claude_code::Error::InvalidConfiguration(_) => HarnessFailure::Conflict,
        bcode_claude_code::Error::Refused(bcode_claude_code::Refusal::UnknownModel) => {
            HarnessFailure::InvalidRequest
        }
        bcode_claude_code::Error::Capacity | bcode_claude_code::Error::Refused(_) => {
            HarnessFailure::Unavailable
        }
        _ => HarnessFailure::Uncertain,
    }
}

/// Why a message was not sent, or `None` where it may have been: only the failure of a write that
/// was begun is uncertain, and everything else refuses before it.
const fn submit_refusal(error: &bcode_claude_code::Error) -> Option<HarnessFailure> {
    match error {
        bcode_claude_code::Error::Uncertain | bcode_claude_code::Error::Io(_) => None,
        bcode_claude_code::Error::Busy => Some(HarnessFailure::Conflict),
        _ => Some(HarnessFailure::Unavailable),
    }
}

fn open_response(target: &HarnessSessionTarget) -> HarnessServiceResponseKind {
    match target {
        HarnessSessionTarget::Prepared { session: value } => HarnessServiceResponseKind::Prepared {
            response: value.clone(),
        },
        HarnessSessionTarget::Confirmed { session: value } => HarnessServiceResponseKind::Opened {
            response: value.clone(),
        },
    }
}
fn prepare_handoff(
    context: &ProductInvocationContext,
    request: bcode_harness_models::HarnessLoginRequest,
) -> author::Result<(
    bcode_harness_models::HarnessLoginReply,
    bcode_claude_code::LaunchOptions,
)> {
    if request.validate().is_err() {
        return Err(Error::service(
            "invalid_request",
            "Invalid handoff identity or version",
        ));
    }
    let config: Config =
        context.config.typed().map(Config::settled).map_err(|_| {
            Error::service("invalid_config", "Invalid native handoff configuration")
        })?;
    let Some(selected) = config.instances.get(&request.instance.instance_id) else {
        return Err(Error::service(
            "unavailable",
            "Unknown native handoff instance",
        ));
    };
    let (plan, options) = selected
        .options(&request.instance, selected.config_directory.clone(), None)
        .and_then(|options| {
            if sign_ins::Accounts::plan(selected, &request.instance)?.is_some() {
                return Err(HarnessFailure::Policy);
            }
            Ok((
                native_login_handoff_data(&request.instance, &options)?,
                options,
            ))
        })
        .map_err(|_| {
            Error::service(
                "policy",
                "Native handoff selection unsupported or mismatched",
            )
        })?;
    let reply = bcode_harness_models::HarnessLoginReply {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.request_id,
        plan,
    };
    Ok((reply, options))
}

/// Native-account readiness of an instance with a connected live process.
fn live_native_auth_ready(instance: &HarnessInstance) -> HarnessServiceResponseKind {
    use bcode_provider_auth_models::managed::{
        AuthCustodyMode, AuthNamespace, AuthReadiness, ManagedAuthStatus,
    };
    HarnessServiceResponseKind::AuthStatus {
        response: ManagedAuthStatus {
            namespace: AuthNamespace {
                plugin_id: instance.plugin_id.clone(),
                credential_namespace: instance.auth.credential_namespace.clone(),
            },
            custody: AuthCustodyMode::NativeManaged,
            readiness: AuthReadiness::Ready,
        },
        admission: None,
    }
}

const fn failure(response: HarnessFailure) -> HarnessServiceResponseKind {
    HarnessServiceResponseKind::Failure { response }
}

fn reply(
    request: &HarnessRequest,
    kind: HarnessServiceResponseKind,
) -> author::Result<HarnessServiceResponse> {
    let response = HarnessServiceResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.request_id.clone(),
        operation: request.kind.operation(),
        kind,
    };
    response
        .validate()
        .map_err(|_| Error::service("invalid_response", "Harness response exceeds contract"))?;
    Ok(response)
}

// One declaration serves bundled and native packaging; implementations export no ABI symbols.
bcode_plugin_sdk::declared_plugin!(
    ClaudeCodePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_machine_models::agent::SERVICE_DESCRIPTOR,
            bcode_machine_models::agent_bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::candidates_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::models_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::terminal_auth_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::sign_ins_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::tool_queue_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::recovery_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_machine_models::credential::SERVICE_DESCRIPTOR,
            bcode_machine_models::credential_bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_broker_models::offers::SERVICE_DESCRIPTOR,
            bcode_broker_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_broker_models::refusals::SERVICE_DESCRIPTOR,
            bcode_broker_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);
