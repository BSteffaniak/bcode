//! Dynamic controller routing and host-owned ephemeral lifecycle.
//!
//! Only the plugin interprets requests and controller state. The owning application
//! must authorize each operation and consume terminal effects canonically.

use std::collections::BTreeMap;
use std::time::Duration;

use bcode_plugin_models::interaction_controller::wire::ControllerCall;
use bcode_plugin_models::interaction_controller::{
    INTERACTION_CONTROLLER_VERSION, InteractionControllerDiscovery,
    InteractionControllerDiscoveryRequest, InteractionControllerInput,
    InteractionControllerRequest, InteractionControllerRoute, InteractionControllerSnapshot,
    InteractionControllerTransition, InteractionOutput, MAX_CONTROLLER_BYTES,
    MAX_CONTROLLER_ROUTES, controller_contract,
};
use serde::Serialize;
use serde_json::Value;

use bcode_plugin_models::interaction_controller::wire::DurableCall;
use bcode_plugin_models::interaction_controller::{
    DURABLE_INTERACTION_VERSION, DurableInteractionBinding, DurableInteractionCapability,
    DurableInteractionRequest, DurableInteractionResponse, DurableInvocationCompletion,
    ProducerInteractionCheckpoint, durable_contract, validate_durable_size,
};

use crate::{PluginInvocationScope, PluginRuntimeHost};

const CONTROLLER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HOST_CONTROLLERS: usize = 128;

pub use bcode_plugin_models::interaction_controller::InteractionControllerError;

struct SizeBudget(usize);
impl std::io::Write for SizeBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| std::io::Error::other("interaction controller size limit exceeded"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Validate encoded size without allocating a second serialized payload.
///
/// # Errors
/// Returns `LimitExceeded` for serialization failure or encoded size overflow.
pub fn validate_controller_size(value: &impl Serialize) -> Result<(), InteractionControllerError> {
    serde_json::to_writer(SizeBudget(MAX_CONTROLLER_BYTES), value)
        .map_err(|_| InteractionControllerError::LimitExceeded)
}

fn validate_route(route: &InteractionControllerRoute, producer: &str) -> bool {
    route.producer_id == producer
        && !producer.trim().is_empty()
        && !route.exchange_schema.trim().is_empty()
        && !route.interaction_kind.trim().is_empty()
        && route.min_schema_version > 0
        && route.min_schema_version <= route.max_schema_version
        && validate_controller_size(route).is_ok()
}

/// Discover only the exchange's exact loaded producer, never a global plugin sweep.
///
/// # Errors
/// Rejects unavailable producers, unknown versions, malformed/conflicting routes and bounds.
pub async fn discover_controller(
    plugins: &PluginRuntimeHost,
    producer: &str,
    schema: &str,
    schema_version: u32,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<InteractionControllerRoute, InteractionControllerError> {
    if !plugins
        .registry()
        .service_registry()
        .providers_for(controller_contract::INTERFACE_ID_STR)
        .is_some_and(|providers| providers.contains(producer))
    {
        return Err(InteractionControllerError::Unsupported);
    }
    let discovery: InteractionControllerDiscovery = plugins
        .invoke_endpoint_scoped_cancellable::<controller_contract::client::DiscoverEndpoint>(
            producer,
            &controller_contract::client::DiscoverRequest {
                request: InteractionControllerDiscoveryRequest {
                    version: INTERACTION_CONTROLLER_VERSION,
                }
                .into(),
            },
            scope,
            CONTROLLER_TIMEOUT,
            cancellation,
        )
        .await
        .map_err(|_| InteractionControllerError::Unavailable)?
        .into();
    select_controller_route(&discovery, producer, schema, schema_version)
}

fn select_controller_route(
    discovery: &InteractionControllerDiscovery,
    producer: &str,
    schema: &str,
    version: u32,
) -> Result<InteractionControllerRoute, InteractionControllerError> {
    validate_controller_size(discovery)?;
    if discovery.version != INTERACTION_CONTROLLER_VERSION
        || discovery.routes.len() > MAX_CONTROLLER_ROUTES
        || discovery
            .routes
            .iter()
            .any(|route| !validate_route(route, producer))
    {
        return Err(InteractionControllerError::InvalidContract);
    }
    let mut matching = discovery
        .routes
        .iter()
        .filter(|route| route.supports(producer, schema, version));
    let route = matching
        .next()
        .ok_or(InteractionControllerError::Unsupported)?;
    if matching.next().is_some() {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(route.clone())
}

/// Discover the exact producer's durable opt-in route. No persistence or authority
/// is granted. Only the selected producer is queried, with scoped cancellation.
///
/// # Errors
/// Rejects unavailable services, malformed/ambiguous capabilities and unknown routes.
pub async fn discover_durable_controller(
    plugins: &PluginRuntimeHost,
    producer: &str,
    schema: &str,
    schema_version: u32,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<DurableInteractionCapability, InteractionControllerError> {
    let response = invoke_durable(
        plugins,
        producer,
        &DurableInteractionRequest::Discover {
            version: DURABLE_INTERACTION_VERSION,
        },
        scope,
        cancellation,
    )
    .await?;
    select_durable_capability(&response, producer, schema, schema_version)
}

fn select_durable_capability(
    response: &DurableInteractionResponse,
    producer: &str,
    schema: &str,
    version: u32,
) -> Result<DurableInteractionCapability, InteractionControllerError> {
    validate_durable_size(response)?;
    let DurableInteractionResponse::Capabilities(capabilities) = response else {
        return Err(InteractionControllerError::InvalidContract);
    };
    if capabilities.len() > MAX_CONTROLLER_ROUTES {
        return Err(InteractionControllerError::LimitExceeded);
    }
    for capability in capabilities {
        // Reuse the model's identity and compatibility validation without implying
        // canonical existence or execution permission for these synthetic facts.
        let check = DurableInteractionBinding {
            session_id: "validation".into(),
            turn_id: "validation".into(),
            invocation_id: "validation".into(),
            request_sequence: 1,
            exchange_id: "validation".into(),
            tool_name: "validation".into(),
            request_digest: "0".repeat(64),
            exchange_schema_version: capability.route.min_schema_version,
            capability: capability.clone(),
        };
        check.validate()?;
        if !validate_route(&capability.route, producer) {
            return Err(InteractionControllerError::InvalidContract);
        }
    }
    let mut matching = capabilities
        .iter()
        .filter(|capability| capability.route.supports(producer, schema, version));
    let capability = matching
        .next()
        .ok_or(InteractionControllerError::Unsupported)?;
    if matching.next().is_some() {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(capability.clone())
}

/// Call one durable operation on `producer`, reporting every failure as unavailable.
async fn call_durable<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    plugins: &PluginRuntimeHost,
    producer: &str,
    request: &E::Request,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<E::Response, InteractionControllerError> {
    plugins
        .invoke_endpoint_scoped_cancellable::<E>(
            producer,
            request,
            scope,
            CONTROLLER_TIMEOUT,
            cancellation,
        )
        .await
        .map_err(|_| InteractionControllerError::Unavailable)
}

async fn invoke_durable(
    plugins: &PluginRuntimeHost,
    producer: &str,
    request: &DurableInteractionRequest,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<DurableInteractionResponse, InteractionControllerError> {
    use durable_contract::client::{
        CancelEndpoint, CancelRequest, CompleteEndpoint, CompleteRequest, DiscoverEndpoint,
        DiscoverRequest, ExportEndpoint, ExportRequest, RespondEndpoint, RespondRequest,
        RestoreEndpoint, RestoreRequest,
    };
    request.validate()?;
    if cancellation.is_cancelled() {
        return Err(InteractionControllerError::Unavailable);
    }
    if !plugins
        .registry()
        .service_registry()
        .providers_for(durable_contract::INTERFACE_ID_STR)
        .is_some_and(|providers| providers.contains(producer))
    {
        return Err(InteractionControllerError::Unsupported);
    }
    let response = match DurableCall::try_from(request.clone())? {
        DurableCall::Discover(request) => DurableInteractionResponse::Capabilities(
            call_durable::<DiscoverEndpoint>(
                plugins,
                producer,
                &DiscoverRequest { request },
                scope,
                cancellation,
            )
            .await?
            .capabilities
            .into_iter()
            .map(Into::into)
            .collect(),
        ),
        DurableCall::Export(request) => DurableInteractionResponse::Exported(
            call_durable::<ExportEndpoint>(
                plugins,
                producer,
                &ExportRequest { request },
                scope,
                cancellation,
            )
            .await?
            .into(),
        ),
        DurableCall::Restore(request) => DurableInteractionResponse::Restored(
            call_durable::<RestoreEndpoint>(
                plugins,
                producer,
                &RestoreRequest { request },
                scope,
                cancellation,
            )
            .await?
            .try_into()?,
        ),
        DurableCall::Complete(request) => DurableInteractionResponse::Completed(
            call_durable::<CompleteEndpoint>(
                plugins,
                producer,
                &CompleteRequest { request },
                scope,
                cancellation,
            )
            .await?
            .into(),
        ),
        DurableCall::Respond(request) => DurableInteractionResponse::Restored(
            call_durable::<RespondEndpoint>(
                plugins,
                producer,
                &RespondRequest { request },
                scope,
                cancellation,
            )
            .await?
            .try_into()?,
        ),
        DurableCall::Cancel(request) => DurableInteractionResponse::Restored(
            call_durable::<CancelEndpoint>(
                plugins,
                producer,
                &CancelRequest { request },
                scope,
                cancellation,
            )
            .await?
            .try_into()?,
        ),
    };
    validate_durable_size(&response)?;
    Ok(response)
}

fn validate_durable_scope(
    binding: &DurableInteractionBinding,
    scope: &PluginInvocationScope,
) -> Result<(), InteractionControllerError> {
    binding.validate()?;
    if !matches!(scope, PluginInvocationScope::Session { session_id, turn_id: Some(turn_id), .. }
        if session_id == &binding.session_id && turn_id == &binding.turn_id)
    {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(())
}

async fn check_durable_capability(
    plugins: &PluginRuntimeHost,
    binding: &DurableInteractionBinding,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<(), InteractionControllerError> {
    validate_durable_scope(binding, &scope)?;
    let capability = discover_durable_controller(
        plugins,
        &binding.capability.route.producer_id,
        &binding.capability.route.exchange_schema,
        binding.exchange_schema_version,
        scope,
        cancellation,
    )
    .await?;
    if capability != binding.capability {
        return Err(InteractionControllerError::Unsupported);
    }
    Ok(())
}

fn validate_export_response(
    binding: &DurableInteractionBinding,
    revision: u64,
    response: DurableInteractionResponse,
) -> Result<ProducerInteractionCheckpoint, InteractionControllerError> {
    validate_durable_size(&response)?;
    let DurableInteractionResponse::Exported(checkpoint) = response else {
        return Err(InteractionControllerError::InvalidContract);
    };
    checkpoint.validate()?;
    if &checkpoint.binding != binding || checkpoint.revision != revision {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(checkpoint)
}

fn validate_restore_response(
    binding: &DurableInteractionBinding,
    response: DurableInteractionResponse,
) -> Result<InteractionControllerTransition, InteractionControllerError> {
    validate_durable_size(&response)?;
    let DurableInteractionResponse::Restored(transition) = response else {
        return Err(InteractionControllerError::InvalidContract);
    };
    validate_transition(&binding.capability.route, &transition)?;
    Ok(transition)
}

const fn terminal(output: &InteractionOutput) -> bool {
    matches!(
        output,
        InteractionOutput::Submitted { .. } | InteractionOutput::Cancelled
    )
}

fn validate_export_restore_output(
    original: &InteractionOutput,
    restored: &InteractionOutput,
) -> Result<(), InteractionControllerError> {
    if terminal(original) != terminal(restored) || (terminal(original) && original != restored) {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(())
}

/// Pure producer export followed by restore validation. Callers must commit before
/// acknowledging the revision. This never installs a registry entry.
///
/// # Errors
/// Rejects scope/capability mismatch, invalid transitions, altered revision/binding,
/// mismatched terminal output, cancellation, unavailable services and size limits.
pub async fn export_durable_controller(
    plugins: &PluginRuntimeHost,
    binding: &DurableInteractionBinding,
    revision: u64,
    transition: &InteractionControllerTransition,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<ProducerInteractionCheckpoint, InteractionControllerError> {
    validate_transition(&binding.capability.route, transition)?;
    check_durable_capability(plugins, binding, scope.clone(), cancellation).await?;
    let response = invoke_durable(
        plugins,
        &binding.capability.route.producer_id,
        &DurableInteractionRequest::Export {
            version: DURABLE_INTERACTION_VERSION,
            binding: binding.clone(),
            revision,
            transition: transition.clone(),
        },
        scope.clone(),
        cancellation,
    )
    .await?;
    let checkpoint = validate_export_response(binding, revision, response)?;
    let restored =
        restore_durable_unchecked(plugins, binding, &checkpoint, scope, cancellation).await?;
    validate_export_restore_output(&transition.output, &restored.output)?;
    Ok(checkpoint)
}

async fn restore_durable_unchecked(
    plugins: &PluginRuntimeHost,
    binding: &DurableInteractionBinding,
    checkpoint: &ProducerInteractionCheckpoint,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<InteractionControllerTransition, InteractionControllerError> {
    let response = invoke_durable(
        plugins,
        &binding.capability.route.producer_id,
        &DurableInteractionRequest::Restore {
            version: DURABLE_INTERACTION_VERSION,
            binding: binding.clone(),
            checkpoint: checkpoint.clone(),
        },
        scope,
        cancellation,
    )
    .await?;
    validate_restore_response(binding, response)
}

/// Restore through the exact compatible producer without installing registry state.
/// The application supplies canonical checkpoint revision and current authority.
///
/// # Errors
/// Rejects scope/binding/capability/response-version mismatches, malformed or oversized
/// state, unavailable services and cancellation. Producer validates opaque payload.
pub async fn restore_durable_controller(
    plugins: &PluginRuntimeHost,
    binding: &DurableInteractionBinding,
    checkpoint: &ProducerInteractionCheckpoint,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<InteractionControllerTransition, InteractionControllerError> {
    checkpoint.validate()?;
    if &checkpoint.binding != binding {
        return Err(InteractionControllerError::InvalidContract);
    }
    check_durable_capability(plugins, binding, scope.clone(), cancellation).await?;
    restore_durable_unchecked(plugins, binding, checkpoint, scope, cancellation).await
}

fn validate_completion_response(
    binding: &DurableInteractionBinding,
    completion_id: &str,
    response: DurableInteractionResponse,
) -> Result<DurableInvocationCompletion, InteractionControllerError> {
    validate_durable_size(&response)?;
    let DurableInteractionResponse::Completed(completion) = response else {
        return Err(InteractionControllerError::InvalidContract);
    };
    completion.validate()?;
    if &completion.binding != binding || completion.completion_id != completion_id {
        return Err(InteractionControllerError::InvalidContract);
    }
    let response: bcode_tool::ToolInvocationResponse =
        serde_json::from_value(completion.response.clone())
            .map_err(|_| InteractionControllerError::InvalidContract)?;
    if let Some(bcode_tool::ToolInvocationResult::Artifact { artifact }) = response.result
        && (artifact.producer_plugin_id != binding.capability.route.producer_id
            || artifact.tool_call_id.as_deref() != Some(binding.invocation_id.as_str()))
    {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(completion)
}

/// Pure deterministic producer completion of a terminal checkpoint. No original
/// tool dispatch, canonical append, registry mutation, or authority acquisition.
///
/// # Errors
/// Rejects nonterminal checkpoints, incompatible producers, malformed responses,
/// spoofed completion/invocation identities, unavailable services and cancellation.
pub async fn complete_durable_controller(
    plugins: &PluginRuntimeHost,
    binding: &DurableInteractionBinding,
    checkpoint: &ProducerInteractionCheckpoint,
    completion_id: &str,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<DurableInvocationCompletion, InteractionControllerError> {
    let request = DurableInteractionRequest::Complete {
        version: DURABLE_INTERACTION_VERSION,
        binding: binding.clone(),
        checkpoint: checkpoint.clone(),
        completion_id: completion_id.into(),
    };
    request.validate()?;
    let restored =
        restore_durable_controller(plugins, binding, checkpoint, scope.clone(), cancellation)
            .await?;
    if !terminal(&restored.output) {
        return Err(InteractionControllerError::NotPending);
    }
    let response = invoke_durable(
        plugins,
        &binding.capability.route.producer_id,
        &request,
        scope,
        cancellation,
    )
    .await?;
    validate_completion_response(binding, completion_id, response)
}

/// Pure producer application of one raw consumer response to a nonterminal checkpoint.
///
/// Returns the terminal transition the producer derived; the caller exports and commits
/// it before any acknowledgement. No registry mutation, tool dispatch or canonical append.
///
/// # Errors
/// Rejects terminal checkpoints, incompatible producers, producers without this operation,
/// responses the producer refuses, nonterminal or malformed transitions, unavailable services
/// and cancellation.
pub async fn respond_durable_controller(
    plugins: &PluginRuntimeHost,
    binding: &DurableInteractionBinding,
    checkpoint: &ProducerInteractionCheckpoint,
    payload: &Value,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<InteractionControllerTransition, InteractionControllerError> {
    let request = DurableInteractionRequest::Respond {
        version: DURABLE_INTERACTION_VERSION,
        binding: binding.clone(),
        checkpoint: checkpoint.clone(),
        payload: payload.clone(),
    };
    request.validate()?;
    let restored =
        restore_durable_controller(plugins, binding, checkpoint, scope.clone(), cancellation)
            .await?;
    if terminal(&restored.output) {
        return Err(InteractionControllerError::NotPending);
    }
    let response = invoke_durable(
        plugins,
        &binding.capability.route.producer_id,
        &request,
        scope,
        cancellation,
    )
    .await?;
    let transition = validate_restore_response(binding, response)?;
    if !terminal(&transition.output) {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(transition)
}

/// Pure producer cancellation of a nonterminal checkpoint whose original invocation
/// was cancelled.
///
/// Returns the producer's `Cancelled` terminal transition; the caller exports and
/// commits it. No registry mutation, tool dispatch or canonical append.
///
/// # Errors
/// Rejects terminal checkpoints, incompatible producers, producers without this operation,
/// transitions whose output is not `Cancelled`, unavailable services and cancellation.
pub async fn cancel_durable_controller(
    plugins: &PluginRuntimeHost,
    binding: &DurableInteractionBinding,
    checkpoint: &ProducerInteractionCheckpoint,
    scope: PluginInvocationScope,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<InteractionControllerTransition, InteractionControllerError> {
    let request = DurableInteractionRequest::Cancel {
        version: DURABLE_INTERACTION_VERSION,
        binding: binding.clone(),
        checkpoint: checkpoint.clone(),
    };
    request.validate()?;
    let restored =
        restore_durable_controller(plugins, binding, checkpoint, scope.clone(), cancellation)
            .await?;
    if terminal(&restored.output) {
        return Err(InteractionControllerError::NotPending);
    }
    let response = invoke_durable(
        plugins,
        &binding.capability.route.producer_id,
        &request,
        scope,
        cancellation,
    )
    .await?;
    let transition = validate_restore_response(binding, response)?;
    if transition.output != InteractionOutput::Cancelled {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(transition)
}

struct ControllerEntry {
    owner: String,
    session_id: String,
    state: Value,
    snapshot: InteractionControllerSnapshot,
    last_input: Option<InteractionControllerInput>,
}

/// Authorized pending exchange facts supplied by the application owner.
#[derive(Clone, Copy)]
pub struct InteractionControllerOpen<'a> {
    /// Verified consumer identity.
    pub owner: &'a str,
    /// Canonical owning session identity.
    pub session_id: &'a str,
    /// Canonical pending exchange identity.
    pub exchange_id: &'a str,
    /// Exact plugin producer identity.
    pub producer: &'a str,
    /// Exact exchange schema.
    pub schema: &'a str,
    /// Exchange schema version.
    pub schema_version: u32,
    /// Opaque request payload.
    pub payload: &'a Value,
}

/// Owned invocation ticket; never confers canonical exchange authority.
pub struct ControllerOpenTicket {
    cancellation: bcode_plugin_sdk::ServiceCancellation,
    generation: u64,
    owner: String,
    session_id: String,
    exchange_id: String,
    producer: String,
    schema: String,
    schema_version: u32,
    payload: Value,
}

/// Initialization either returns existing semantics or reserves a lifecycle ticket.
pub enum ControllerOpenPreparation {
    /// Existing controller for the same owner and pinned exchange.
    Existing(InteractionControllerSnapshot),
    /// Plugin invocation must run outside the lifecycle lock.
    Invoke(ControllerOpenTicket),
}

/// Owned revision-fenced input ticket, valid only while its lifecycle remains live.
pub struct ControllerInputTicket {
    cancellation: bcode_plugin_sdk::ServiceCancellation,
    generation: u64,
    owner: String,
    session_id: String,
    input: InteractionControllerInput,
    request: InteractionControllerRequest,
}

/// Revision admission either returns an exact retry or proposes a plugin call.
pub enum ControllerInputPreparation {
    /// Exact duplicate already admitted.
    Existing(InteractionControllerSnapshot),
    /// Plugin invocation must run outside the lifecycle lock.
    Invoke(ControllerInputTicket),
}

/// Disposable lifecycle with generation fencing. Locks are held only for prepare,
/// commit, and cleanup, never across plugin execution or callbacks.
#[derive(Default)]
pub struct InteractionControllerHost {
    entries: BTreeMap<String, ControllerEntry>,
    openings: BTreeMap<String, (u64, String, String)>,
    generations: BTreeMap<String, u64>,
    next_generation: u64,
    cancellations: BTreeMap<String, bcode_plugin_sdk::ServiceCancellation>,
}

impl std::fmt::Debug for InteractionControllerHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InteractionControllerHost")
            .field("controllers", &self.entries.len())
            .field("initializations", &self.openings.len())
            .finish_non_exhaustive()
    }
}

impl Drop for InteractionControllerHost {
    fn drop(&mut self) {
        for cancellation in self.cancellations.values() {
            cancellation.cancel();
        }
    }
}

impl InteractionControllerHost {
    /// Remove all state and reservations owned by a detached consumer.
    pub fn remove_owner(&mut self, owner: &str) {
        let ids = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.owner == owner)
            .map(|(id, _)| id.clone())
            .chain(
                self.openings
                    .iter()
                    .filter(|(_, (_, candidate, _))| candidate == owner)
                    .map(|(id, _)| id.clone()),
            )
            .collect::<Vec<_>>();
        for id in ids {
            self.remove_exchange(&id);
        }
    }
    /// Remove all state and reservations for a detached/cancelled session.
    pub fn remove_session(&mut self, session_id: &str) {
        let ids = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.session_id == session_id)
            .map(|(id, _)| id.clone())
            .chain(
                self.openings
                    .iter()
                    .filter(|(_, (_, _, candidate))| candidate == session_id)
                    .map(|(id, _)| id.clone()),
            )
            .collect::<Vec<_>>();
        for id in ids {
            self.remove_exchange(&id);
        }
    }
    /// Invalidate every outstanding ticket for one exchange.
    pub fn remove_exchange(&mut self, exchange_id: &str) {
        if let Some(cancellation) = self.cancellations.remove(exchange_id) {
            cancellation.cancel();
        }
        self.entries.remove(exchange_id);
        self.openings.remove(exchange_id);
        self.generations.remove(exchange_id);
    }
    /// Read bounded public semantics for their owner.
    ///
    /// # Errors
    /// Rejects missing state and unauthorized consumers.
    pub fn snapshot(
        &self,
        owner: &str,
        exchange_id: &str,
    ) -> Result<InteractionControllerSnapshot, InteractionControllerError> {
        let entry = self
            .entries
            .get(exchange_id)
            .ok_or(InteractionControllerError::NotPending)?;
        if entry.owner != owner {
            return Err(InteractionControllerError::Unauthorized);
        }
        Ok(entry.snapshot.clone())
    }
    /// Reserve initialization before running any plugin code.
    ///
    /// # Errors
    /// Rejects conflicting owners, concurrent initialization and resource bounds.
    pub fn prepare_open(
        &mut self,
        request: InteractionControllerOpen<'_>,
    ) -> Result<ControllerOpenPreparation, InteractionControllerError> {
        let InteractionControllerOpen {
            owner,
            session_id,
            exchange_id,
            producer,
            schema,
            schema_version,
            payload,
        } = request;
        if let Some(entry) = self.entries.get(exchange_id) {
            if entry.owner != owner
                || entry.session_id != session_id
                || !entry
                    .snapshot
                    .route
                    .supports(producer, schema, schema_version)
                || entry.snapshot.schema_version != schema_version
            {
                return Err(InteractionControllerError::Conflict);
            }
            return Ok(ControllerOpenPreparation::Existing(entry.snapshot.clone()));
        }
        if self.openings.contains_key(exchange_id) {
            return Err(InteractionControllerError::Conflict);
        }
        if self.entries.len() + self.openings.len() >= MAX_HOST_CONTROLLERS {
            return Err(InteractionControllerError::LimitExceeded);
        }
        validate_controller_size(&(owner, session_id, exchange_id, producer, schema, payload))?;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or(InteractionControllerError::LimitExceeded)?;
        let generation = self.next_generation;
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        self.cancellations
            .insert(exchange_id.to_owned(), cancellation.clone());
        self.openings.insert(
            exchange_id.to_owned(),
            (generation, owner.to_owned(), session_id.to_owned()),
        );
        self.generations.insert(exchange_id.to_owned(), generation);
        Ok(ControllerOpenPreparation::Invoke(ControllerOpenTicket {
            cancellation,
            generation,
            owner: owner.to_owned(),
            session_id: session_id.to_owned(),
            exchange_id: exchange_id.to_owned(),
            producer: producer.to_owned(),
            schema: schema.to_owned(),
            schema_version,
            payload: payload.clone(),
        }))
    }
    /// Commit an initialized controller only if cleanup has not invalidated its ticket.
    ///
    /// # Errors
    /// Rejects stale lifecycle tickets and malformed initialization effects.
    pub fn commit_open(
        &mut self,
        ticket: ControllerOpenTicket,
        result: Result<
            (InteractionControllerRoute, InteractionControllerTransition),
            InteractionControllerError,
        >,
    ) -> Result<InteractionControllerSnapshot, InteractionControllerError> {
        if self.generations.get(&ticket.exchange_id) != Some(&ticket.generation)
            || !self.openings.contains_key(&ticket.exchange_id)
        {
            return Err(InteractionControllerError::NotPending);
        }
        self.openings.remove(&ticket.exchange_id);
        let (route, transition) = match result {
            Ok(result) => result,
            Err(error) => {
                self.remove_exchange(&ticket.exchange_id);
                return Err(error);
            }
        };
        let validation = validate_transition(&route, &transition).and(
            if matches!(
                transition.output,
                InteractionOutput::None | InteractionOutput::Redraw
            ) {
                Ok(())
            } else {
                Err(InteractionControllerError::InvalidContract)
            },
        );
        if let Err(error) = validation {
            self.remove_exchange(&ticket.exchange_id);
            return Err(error);
        }
        let snapshot = InteractionControllerSnapshot {
            version: INTERACTION_CONTROLLER_VERSION,
            exchange_id: ticket.exchange_id.clone(),
            route,
            schema_version: ticket.schema_version,
            revision: 0,
            snapshot: transition.snapshot,
            output: transition.output,
        };
        if let Err(error) = validate_controller_size(&snapshot) {
            self.remove_exchange(&ticket.exchange_id);
            return Err(error);
        }
        self.entries.insert(
            ticket.exchange_id,
            ControllerEntry {
                owner: ticket.owner,
                session_id: ticket.session_id,
                state: transition.state,
                snapshot: snapshot.clone(),
                last_input: None,
            },
        );
        Ok(snapshot)
    }
    /// Prepare revision-checked input without invoking plugin code.
    ///
    /// # Errors
    /// Rejects future contracts, unauthorized consumers and stale/conflicting revisions.
    pub fn prepare_input(
        &self,
        owner: &str,
        input: &InteractionControllerInput,
    ) -> Result<ControllerInputPreparation, InteractionControllerError> {
        validate_controller_size(input)?;
        if input.version != INTERACTION_CONTROLLER_VERSION {
            return Err(InteractionControllerError::InvalidContract);
        }
        let entry = self
            .entries
            .get(&input.exchange_id)
            .ok_or(InteractionControllerError::NotPending)?;
        validate_input_admission(entry, owner, input)?;
        if entry.last_input.as_ref() == Some(input) {
            return Ok(ControllerInputPreparation::Existing(entry.snapshot.clone()));
        }
        let generation = *self
            .generations
            .get(&input.exchange_id)
            .ok_or(InteractionControllerError::NotPending)?;
        Ok(ControllerInputPreparation::Invoke(ControllerInputTicket {
            cancellation: self
                .cancellations
                .get(&input.exchange_id)
                .cloned()
                .ok_or(InteractionControllerError::NotPending)?,
            generation,
            owner: owner.to_owned(),
            session_id: entry.session_id.clone(),
            input: input.clone(),
            request: InteractionControllerRequest::Input {
                version: INTERACTION_CONTROLLER_VERSION,
                route: entry.snapshot.route.clone(),
                state: entry.state.clone(),
                input: input.input.clone(),
            },
        }))
    }
    /// Commit only while the original lifecycle and expected revision remain live.
    ///
    /// # Errors
    /// Rejects cleanup-fenced results, conflicting duplicates and malformed transitions.
    pub fn commit_input(
        &mut self,
        ticket: &ControllerInputTicket,
        transition: InteractionControllerTransition,
    ) -> Result<InteractionControllerSnapshot, InteractionControllerError> {
        if self.generations.get(&ticket.input.exchange_id) != Some(&ticket.generation) {
            return Err(InteractionControllerError::NotPending);
        }
        let entry = self
            .entries
            .get_mut(&ticket.input.exchange_id)
            .ok_or(InteractionControllerError::NotPending)?;
        validate_input_admission(entry, &ticket.owner, &ticket.input)?;
        if entry.last_input.as_ref() != Some(&ticket.input) {
            apply_transition(entry, &ticket.input, transition)?;
        }
        Ok(entry.snapshot.clone())
    }
}

impl ControllerOpenTicket {
    /// Invoke discovery and initialization outside every host lifecycle lock.
    ///
    /// # Errors
    /// Rejects unsupported discovery, malformed contracts, timeouts and unavailable plugins.
    pub async fn invoke(
        &self,
        plugins: &PluginRuntimeHost,
    ) -> Result<
        (InteractionControllerRoute, InteractionControllerTransition),
        InteractionControllerError,
    > {
        let scope = PluginInvocationScope::session(&self.session_id).with_client_id(&self.owner);
        let route = discover_controller(
            plugins,
            &self.producer,
            &self.schema,
            self.schema_version,
            scope.clone(),
            &self.cancellation,
        )
        .await?;
        let transition = invoke_transition(
            plugins,
            &self.producer,
            &InteractionControllerRequest::Open {
                version: INTERACTION_CONTROLLER_VERSION,
                route: route.clone(),
                schema_version: self.schema_version,
                payload: self.payload.clone(),
            },
            scope,
            CONTROLLER_TIMEOUT,
            &self.cancellation,
        )
        .await?;
        Ok((route, transition))
    }
}
impl ControllerInputTicket {
    /// Invoke a stateless plugin transition outside every host lifecycle lock.
    ///
    /// # Errors
    /// Rejects malformed contracts, timeouts and unavailable plugins.
    pub async fn invoke(
        &self,
        plugins: &PluginRuntimeHost,
    ) -> Result<InteractionControllerTransition, InteractionControllerError> {
        let InteractionControllerRequest::Input { route, .. } = &self.request else {
            return Err(InteractionControllerError::InvalidContract);
        };
        invoke_transition(
            plugins,
            &route.producer_id,
            &self.request,
            PluginInvocationScope::session(&self.session_id).with_client_id(&self.owner),
            CONTROLLER_TIMEOUT,
            &self.cancellation,
        )
        .await
    }
}

fn validate_input_admission(
    entry: &ControllerEntry,
    owner: &str,
    input: &InteractionControllerInput,
) -> Result<(), InteractionControllerError> {
    if entry.owner != owner {
        return Err(InteractionControllerError::Unauthorized);
    }
    if entry.last_input.as_ref() == Some(input) {
        return Ok(());
    }
    if entry.snapshot.revision != input.expected_revision
        || matches!(
            entry.snapshot.output,
            InteractionOutput::Submitted { .. } | InteractionOutput::Cancelled
        )
    {
        return Err(InteractionControllerError::Conflict);
    }
    Ok(())
}

fn apply_transition(
    entry: &mut ControllerEntry,
    input: &InteractionControllerInput,
    transition: InteractionControllerTransition,
) -> Result<(), InteractionControllerError> {
    validate_transition(&entry.snapshot.route, &transition)?;
    let revision = entry
        .snapshot
        .revision
        .checked_add(1)
        .ok_or(InteractionControllerError::LimitExceeded)?;
    let mut snapshot = entry.snapshot.clone();
    snapshot.revision = revision;
    snapshot.snapshot = transition.snapshot;
    snapshot.output = transition.output;
    validate_controller_size(&snapshot)?;
    entry.snapshot = snapshot;
    entry.state = transition.state;
    entry.last_input = Some(input.clone());
    Ok(())
}

fn validate_transition(
    route: &InteractionControllerRoute,
    transition: &InteractionControllerTransition,
) -> Result<(), InteractionControllerError> {
    validate_controller_size(transition)?;
    if transition.version != INTERACTION_CONTROLLER_VERSION
        || transition.interaction_kind != route.interaction_kind
    {
        return Err(InteractionControllerError::InvalidContract);
    }
    Ok(())
}

/// Send one controller request to its producer as the `open` or `input` operation it is,
/// within `timeout` and the caller's cancellation.
///
/// # Errors
/// Rejects oversized requests, unavailable or failing producers, and transitions that do
/// not read back.
pub async fn invoke_transition(
    plugins: &PluginRuntimeHost,
    producer: &str,
    request: &InteractionControllerRequest,
    scope: PluginInvocationScope,
    timeout: Duration,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<InteractionControllerTransition, InteractionControllerError> {
    use controller_contract::client::{InputEndpoint, InputRequest, OpenEndpoint, OpenRequest};
    validate_controller_size(request)?;
    let transition = match ControllerCall::try_from(request.clone())? {
        ControllerCall::Open(request) => {
            plugins
                .invoke_endpoint_scoped_cancellable::<OpenEndpoint>(
                    producer,
                    &OpenRequest { request },
                    scope,
                    timeout,
                    cancellation,
                )
                .await
        }
        ControllerCall::Input(request) => {
            plugins
                .invoke_endpoint_scoped_cancellable::<InputEndpoint>(
                    producer,
                    &InputRequest { request },
                    scope,
                    timeout,
                    cancellation,
                )
                .await
        }
    }
    .map_err(|_| InteractionControllerError::Unavailable)?;
    transition.try_into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_models::interaction_controller::InteractionInput;
    use serde_json::json;

    fn durable_binding() -> DurableInteractionBinding {
        DurableInteractionBinding {
            session_id: "session".into(),
            turn_id: "turn".into(),
            invocation_id: "call".into(),
            request_sequence: 1,
            exchange_id: "exchange".into(),
            tool_name: "tool".into(),
            request_digest: "a".repeat(64),
            exchange_schema_version: 1,
            capability: DurableInteractionCapability {
                route: route(),
                checkpoint_schema: "checkpoint".into(),
                checkpoint_version: 1,
                continuation_schema: "complete".into(),
                continuation_version: 1,
            },
        }
    }

    fn durable_checkpoint() -> ProducerInteractionCheckpoint {
        ProducerInteractionCheckpoint {
            binding: durable_binding(),
            revision: 4,
            payload: json!({"answer": true}),
        }
    }

    fn durable_completion() -> DurableInvocationCompletion {
        DurableInvocationCompletion {
            binding: durable_binding(),
            completion_id: "done".into(),
            response: serde_json::to_value(bcode_tool::ToolInvocationResponse {
                output: "done".into(),
                is_error: false,
                content: vec![],
                full_output: None,
                result: Some(bcode_tool::ToolInvocationResult::Artifact {
                    artifact: bcode_tool::ToolArtifact {
                        artifact_id: "artifact".into(),
                        producer_plugin_id: "producer".into(),
                        schema: "outcome".into(),
                        schema_version: 1,
                        tool_call_id: Some("call".into()),
                        title: None,
                        metadata: Value::Null,
                        refs: vec![],
                    },
                }),
            })
            .unwrap(),
        }
    }

    #[test]
    fn durable_discovery_rejects_ambiguous_malformed_oversized_or_foreign_capabilities() {
        let capability = durable_binding().capability;
        let discover = |capabilities| {
            select_durable_capability(
                &DurableInteractionResponse::Capabilities(capabilities),
                "producer",
                "schema",
                1,
            )
        };
        assert_eq!(discover(vec![capability.clone()]), Ok(capability.clone()));
        assert_eq!(
            discover(vec![]),
            Err(InteractionControllerError::Unsupported)
        );
        assert_eq!(
            select_durable_capability(
                &DurableInteractionResponse::Capabilities(vec![capability.clone()]),
                "producer",
                "unknown",
                1
            ),
            Err(InteractionControllerError::Unsupported)
        );
        assert!(discover(vec![capability.clone(), capability.clone()]).is_err());
        let mut foreign = capability.clone();
        foreign.route.producer_id = "other".into();
        assert!(discover(vec![foreign]).is_err());
        let mut malformed = capability.clone();
        malformed.continuation_version = 0;
        assert!(discover(vec![malformed]).is_err());
        assert_eq!(
            discover(vec![capability.clone(); MAX_CONTROLLER_ROUTES + 1]),
            Err(InteractionControllerError::LimitExceeded)
        );
        let mut oversized = capability;
        oversized.checkpoint_schema = "x".repeat(MAX_CONTROLLER_BYTES);
        assert_eq!(
            discover(vec![oversized]),
            Err(InteractionControllerError::LimitExceeded)
        );
        assert!(
            select_durable_capability(
                &DurableInteractionResponse::Exported(durable_checkpoint()),
                "producer",
                "request",
                1
            )
            .is_err()
        );
    }

    #[test]
    fn durable_export_restore_validate_identity_revision_variant_version_and_bounds() {
        assert_eq!(
            validate_export_restore_output(&InteractionOutput::Redraw, &InteractionOutput::None),
            Ok(())
        );
        assert!(
            validate_export_restore_output(&InteractionOutput::None, &InteractionOutput::Cancelled)
                .is_err()
        );
        assert!(
            validate_export_restore_output(&InteractionOutput::Cancelled, &InteractionOutput::None)
                .is_err()
        );
        assert!(
            validate_export_restore_output(
                &InteractionOutput::Submitted {
                    payload: json!({"answer":1})
                },
                &InteractionOutput::Submitted {
                    payload: json!({"answer":2})
                }
            )
            .is_err()
        );
        let binding = durable_binding();
        let checkpoint = durable_checkpoint();
        assert_eq!(
            validate_export_response(
                &binding,
                4,
                DurableInteractionResponse::Exported(checkpoint.clone())
            ),
            Ok(checkpoint.clone())
        );
        assert!(
            validate_export_response(
                &binding,
                5,
                DurableInteractionResponse::Exported(checkpoint.clone())
            )
            .is_err()
        );
        let mut other = checkpoint.clone();
        other.binding.invocation_id = "other".into();
        assert!(
            validate_export_response(&binding, 4, DurableInteractionResponse::Exported(other))
                .is_err()
        );
        let mut transition = InteractionControllerTransition {
            version: 1,
            interaction_kind: "kind".into(),
            state: json!({}),
            snapshot: json!({}),
            output: InteractionOutput::None,
        };
        assert_eq!(
            validate_restore_response(
                &binding,
                DurableInteractionResponse::Restored(transition.clone())
            ),
            Ok(transition.clone())
        );
        transition.version = 2;
        assert!(
            validate_restore_response(
                &binding,
                DurableInteractionResponse::Restored(transition.clone())
            )
            .is_err()
        );
        transition.version = 1;
        transition.interaction_kind = "foreign".into();
        assert!(
            validate_restore_response(
                &binding,
                DurableInteractionResponse::Restored(transition.clone())
            )
            .is_err()
        );
        transition.interaction_kind = "kind".into();
        transition.state = json!("x".repeat(MAX_CONTROLLER_BYTES));
        assert_eq!(
            validate_restore_response(&binding, DurableInteractionResponse::Restored(transition)),
            Err(InteractionControllerError::LimitExceeded)
        );
        assert!(
            validate_restore_response(&binding, DurableInteractionResponse::Exported(checkpoint))
                .is_err()
        );
        assert!(validate_durable_scope(&binding, &PluginInvocationScope::Global).is_err());
    }

    #[test]
    fn durable_completion_rejects_spoofed_identity_result_and_wrong_variant() {
        let binding = durable_binding();
        let completion = durable_completion();
        assert_eq!(
            validate_completion_response(
                &binding,
                "done",
                DurableInteractionResponse::Completed(completion.clone())
            ),
            Ok(completion.clone())
        );
        assert!(
            validate_completion_response(
                &binding,
                "other",
                DurableInteractionResponse::Completed(completion.clone())
            )
            .is_err()
        );
        let mut other = completion.clone();
        other.binding.invocation_id = "other".into();
        assert!(
            validate_completion_response(
                &binding,
                "done",
                DurableInteractionResponse::Completed(other)
            )
            .is_err()
        );
        let mut malformed = completion.clone();
        malformed.response = json!({});
        assert!(
            validate_completion_response(
                &binding,
                "done",
                DurableInteractionResponse::Completed(malformed)
            )
            .is_err()
        );
        let mut spoofed = completion;
        // Mutate the actual tool response contract rather than matching source text.
        let mut response: bcode_tool::ToolInvocationResponse =
            serde_json::from_value(spoofed.response).unwrap();
        let Some(bcode_tool::ToolInvocationResult::Artifact { artifact }) =
            response.result.as_mut()
        else {
            panic!("artifact");
        };
        artifact.tool_call_id = Some("other-call".into());
        spoofed.response = serde_json::to_value(response).unwrap();
        assert!(
            validate_completion_response(
                &binding,
                "done",
                DurableInteractionResponse::Completed(spoofed)
            )
            .is_err()
        );
        assert!(
            validate_completion_response(
                &binding,
                "done",
                DurableInteractionResponse::Exported(durable_checkpoint())
            )
            .is_err()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn durable_question_services_export_restore_complete_with_scoped_cancellation() {
        let producer = crate::StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/question-plugin/bcode-plugin.toml"),
            bcode_question_plugin::plugin_definition,
        );
        let plugins = PluginRuntimeHost::load_discovered_with_static_bundled_and_config(
            &crate::PluginSelection {
                mode: crate::PluginSelectionMode::Explicit,
                enabled: std::collections::BTreeSet::from(["bcode.question".into()]),
                disabled: std::collections::BTreeSet::default(),
            },
            Vec::new(),
            &[producer],
            crate::tests::bundled_test_configs(&[producer]),
        )
        .unwrap();
        let scope = PluginInvocationScope::Session {
            session_id: "session".into(),
            turn_id: Some("turn".into()),
            client_id: None,
            work_id: None,
        };
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let capability = discover_durable_controller(
            &plugins,
            "bcode.question",
            "bcode.question.request",
            1,
            scope.clone(),
            &cancellation,
        )
        .await
        .unwrap();
        let mut binding = durable_binding();
        binding.capability = capability.clone();
        binding.tool_name = "question".into();
        let opened = bcode_question_plugin::question_controller::transition(
            InteractionControllerRequest::Open {
                version: 1,
                route: capability.route,
                schema_version: 1,
                payload: json!({"questions":[{"question":"Choose", "required":true, "custom":false,
                "options":[{"label":"Yes", "value":"yes"}]}]}),
            },
        )
        .unwrap();
        let pending =
            export_durable_controller(&plugins, &binding, 1, &opened, scope.clone(), &cancellation)
                .await
                .unwrap();
        assert_eq!(
            complete_durable_controller(
                &plugins,
                &binding,
                &pending,
                "done",
                scope.clone(),
                &cancellation
            )
            .await,
            Err(InteractionControllerError::NotPending)
        );
        let restored =
            restore_durable_controller(&plugins, &binding, &pending, scope.clone(), &cancellation)
                .await
                .unwrap();
        let selected = bcode_question_plugin::question_controller::transition(
            InteractionControllerRequest::Input {
                version: 1,
                route: binding.capability.route.clone(),
                state: restored.state,
                input: InteractionInput::Activate {
                    control_id:
                        bcode_plugin_models::interaction_controller::InteractionControlId::new(
                            "question-0.option-0",
                        ),
                },
            },
        )
        .unwrap();
        let submitted = bcode_question_plugin::question_controller::transition(
            InteractionControllerRequest::Input {
                version: 1,
                route: binding.capability.route.clone(),
                state: selected.state,
                input: InteractionInput::Submit,
            },
        )
        .unwrap();
        let checkpoint = export_durable_controller(
            &plugins,
            &binding,
            2,
            &submitted,
            scope.clone(),
            &cancellation,
        )
        .await
        .unwrap();
        let completion = complete_durable_controller(
            &plugins,
            &binding,
            &checkpoint,
            "done",
            scope.clone(),
            &cancellation,
        )
        .await
        .unwrap();
        assert_eq!(completion.binding, binding);
        assert_eq!(completion.completion_id, "done");
        let mut unknown = binding;
        unknown.capability.checkpoint_version = 99;
        let mut future = checkpoint;
        future.binding = unknown.clone();
        assert_eq!(
            restore_durable_controller(&plugins, &unknown, &future, scope.clone(), &cancellation)
                .await,
            Err(InteractionControllerError::Unsupported)
        );
        cancellation.cancel();
        let cancelled_discovery = discover_durable_controller(
            &plugins,
            "bcode.question",
            "bcode.question.request",
            1,
            scope,
            &cancellation,
        )
        .await;
        drop(plugins);
        assert_eq!(
            cancelled_discovery,
            Err(InteractionControllerError::Unavailable)
        );
    }

    fn route() -> InteractionControllerRoute {
        InteractionControllerRoute {
            producer_id: "producer".into(),
            exchange_schema: "schema".into(),
            min_schema_version: 1,
            max_schema_version: 2,
            interaction_kind: "kind".into(),
        }
    }
    fn entry() -> ControllerEntry {
        ControllerEntry {
            owner: "owner".into(),
            session_id: "session".into(),
            state: json!({}),
            last_input: None,
            snapshot: InteractionControllerSnapshot {
                version: 1,
                exchange_id: "exchange".into(),
                route: route(),
                schema_version: 1,
                revision: 0,
                snapshot: json!({}),
                output: InteractionOutput::None,
            },
        }
    }
    fn input() -> InteractionControllerInput {
        InteractionControllerInput {
            version: 1,
            exchange_id: "exchange".into(),
            expected_revision: 0,
            input: InteractionInput::Submit,
        }
    }
    #[test]
    fn discovery_fails_closed_on_future_spoofed_conflicting_and_out_of_range_routes() {
        let mut discovery = InteractionControllerDiscovery {
            version: 1,
            routes: vec![route()],
        };
        assert!(select_controller_route(&discovery, "producer", "schema", 2).is_ok());
        assert_eq!(
            select_controller_route(&discovery, "producer", "schema", 3),
            Err(InteractionControllerError::Unsupported)
        );
        discovery.version = 2;
        assert_eq!(
            select_controller_route(&discovery, "producer", "schema", 1),
            Err(InteractionControllerError::InvalidContract)
        );
        discovery.version = 1;
        assert_eq!(
            select_controller_route(&discovery, "other", "schema", 1),
            Err(InteractionControllerError::InvalidContract)
        );
        discovery.routes.push(route());
        assert_eq!(
            select_controller_route(&discovery, "producer", "schema", 1),
            Err(InteractionControllerError::InvalidContract)
        );
    }
    #[test]
    fn terminal_effect_is_stable_and_conflicting_duplicate_does_not_reopen() {
        let mut entry = entry();
        let input = input();
        apply_transition(
            &mut entry,
            &input,
            InteractionControllerTransition {
                version: 1,
                interaction_kind: "kind".into(),
                state: json!({}),
                snapshot: json!({"done": true}),
                output: InteractionOutput::Cancelled,
            },
        )
        .unwrap();
        assert_eq!(validate_input_admission(&entry, "owner", &input), Ok(()));
        let mut conflict = input.clone();
        conflict.input = InteractionInput::Cancel;
        assert_eq!(
            validate_input_admission(&entry, "owner", &conflict),
            Err(InteractionControllerError::Conflict)
        );
        conflict.expected_revision = 1;
        assert_eq!(
            validate_input_admission(&entry, "owner", &conflict),
            Err(InteractionControllerError::Conflict)
        );
        assert_eq!(
            validate_input_admission(&entry, "other", &input),
            Err(InteractionControllerError::Unauthorized)
        );
        assert_eq!(entry.snapshot.output, InteractionOutput::Cancelled);
    }
    #[test]
    fn cleanup_drops_all_ephemeral_state_without_plugin_calls() {
        let mut host = InteractionControllerHost::default();
        host.entries.insert("exchange".into(), entry());
        host.remove_owner("other");
        assert!(host.snapshot("owner", "exchange").is_ok());
        host.remove_owner("owner");
        assert_eq!(
            host.snapshot("owner", "exchange"),
            Err(InteractionControllerError::NotPending)
        );
        host.entries.insert("exchange".into(), entry());
        host.remove_session("session");
        assert!(host.entries.is_empty());
        host.entries.insert("exchange".into(), entry());
        host.remove_exchange("exchange");
        assert!(host.entries.is_empty());
    }
    #[test]
    fn cancellation_fences_open_and_input_tickets_even_after_same_exchange_reopens() {
        let mut host = InteractionControllerHost::default();
        let payload = json!({});
        let facts = || InteractionControllerOpen {
            owner: "owner",
            session_id: "session",
            exchange_id: "exchange",
            producer: "producer",
            schema: "schema",
            schema_version: 1,
            payload: &payload,
        };
        let ControllerOpenPreparation::Invoke(stale_open) = host.prepare_open(facts()).unwrap()
        else {
            panic!("expected ticket");
        };
        host.remove_exchange("exchange");
        let ControllerOpenPreparation::Invoke(live_open) = host.prepare_open(facts()).unwrap()
        else {
            panic!("expected ticket");
        };
        let transition = || InteractionControllerTransition {
            version: 1,
            interaction_kind: "kind".into(),
            state: json!({}),
            snapshot: json!({}),
            output: InteractionOutput::None,
        };
        assert_eq!(
            host.commit_open(stale_open, Ok((route(), transition()))),
            Err(InteractionControllerError::NotPending)
        );
        host.commit_open(live_open, Ok((route(), transition())))
            .unwrap();
        let ControllerInputPreparation::Invoke(stale_input) =
            host.prepare_input("owner", &input()).unwrap()
        else {
            panic!("expected ticket");
        };
        let cancellation = stale_input.cancellation.clone();
        host.remove_owner("owner");
        assert!(cancellation.is_cancelled());
        assert_eq!(
            host.commit_input(&stale_input, transition()),
            Err(InteractionControllerError::NotPending)
        );
        assert!(host.entries.is_empty());
        assert!(host.openings.is_empty());
        assert!(host.generations.is_empty());
    }
    #[test]
    fn concurrent_revision_tickets_admit_identical_retry_but_reject_conflicting_input() {
        let mut host = InteractionControllerHost::default();
        host.entries.insert("exchange".into(), entry());
        host.generations.insert("exchange".into(), 1);
        host.cancellations.insert(
            "exchange".into(),
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        let ControllerInputPreparation::Invoke(first) =
            host.prepare_input("owner", &input()).unwrap()
        else {
            panic!("expected ticket");
        };
        let ControllerInputPreparation::Invoke(duplicate) =
            host.prepare_input("owner", &input()).unwrap()
        else {
            panic!("expected ticket");
        };
        let mut conflict = input();
        conflict.input = InteractionInput::Cancel;
        let ControllerInputPreparation::Invoke(conflicting) =
            host.prepare_input("owner", &conflict).unwrap()
        else {
            panic!("expected ticket");
        };
        let transition = || InteractionControllerTransition {
            version: 1,
            interaction_kind: "kind".into(),
            state: json!({}),
            snapshot: json!({}),
            output: InteractionOutput::Redraw,
        };
        let committed = host.commit_input(&first, transition()).unwrap();
        assert_eq!(host.commit_input(&duplicate, transition()), Ok(committed));
        assert_eq!(
            host.commit_input(&conflicting, transition()),
            Err(InteractionControllerError::Conflict)
        );
        assert_eq!(host.snapshot("owner", "exchange").unwrap().revision, 1);
    }
    #[test]
    fn host_drop_signals_in_flight_plugin_work_without_retaining_ephemeral_state() {
        let mut host = InteractionControllerHost::default();
        let payload = json!({});
        let ControllerOpenPreparation::Invoke(ticket) = host
            .prepare_open(InteractionControllerOpen {
                owner: "owner",
                session_id: "session",
                exchange_id: "exchange",
                producer: "producer",
                schema: "schema",
                schema_version: 1,
                payload: &payload,
            })
            .unwrap()
        else {
            panic!("expected ticket");
        };
        let cancellation = ticket.cancellation;
        assert!(!cancellation.is_cancelled());
        drop(host);
        assert!(cancellation.is_cancelled());
    }
    #[test]
    fn future_input_and_oversized_requests_fail_before_revision_or_state_changes() {
        let mut host = InteractionControllerHost::default();
        host.entries.insert("exchange".into(), entry());
        host.generations.insert("exchange".into(), 1);
        host.cancellations.insert(
            "exchange".into(),
            bcode_plugin_sdk::ServiceCancellation::default(),
        );
        let mut future = input();
        future.version = 2;
        assert!(matches!(
            host.prepare_input("owner", &future),
            Err(InteractionControllerError::InvalidContract)
        ));
        future.version = 1;
        future.input = InteractionInput::Change {
            control_id: bcode_plugin_models::interaction_controller::InteractionControlId::new(
                "control",
            ),
            value: bcode_plugin_models::interaction_controller::InteractionValue::String(
                "x".repeat(MAX_CONTROLLER_BYTES),
            ),
        };
        assert!(matches!(
            host.prepare_input("owner", &future),
            Err(InteractionControllerError::LimitExceeded)
        ));
        assert_eq!(host.snapshot("owner", "exchange").unwrap().revision, 0);
    }
    #[test]
    fn encoded_bounds_count_escape_expansion_and_transition_validation_is_atomic() {
        assert!(validate_controller_size(&"x".repeat(MAX_CONTROLLER_BYTES - 2)).is_ok());
        assert_eq!(
            validate_controller_size(&"x".repeat(MAX_CONTROLLER_BYTES - 1)),
            Err(InteractionControllerError::LimitExceeded)
        );
        assert_eq!(
            validate_controller_size(&"\n".repeat(MAX_CONTROLLER_BYTES / 2)),
            Err(InteractionControllerError::LimitExceeded)
        );
        let mut entry = entry();
        assert_eq!(
            apply_transition(
                &mut entry,
                &input(),
                InteractionControllerTransition {
                    version: 2,
                    interaction_kind: "kind".into(),
                    state: json!({}),
                    snapshot: json!({}),
                    output: InteractionOutput::Cancelled
                }
            ),
            Err(InteractionControllerError::InvalidContract)
        );
        assert_eq!(entry.snapshot.revision, 0);
        assert_eq!(entry.snapshot.output, InteractionOutput::None);
    }
}
