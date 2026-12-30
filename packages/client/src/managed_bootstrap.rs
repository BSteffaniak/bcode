//! Provider-independent bootstrap with a sealed managed-only method surface.
//!
//! No raw connection or inner model client is exposed, except through
//! [`ManagedSessionCommandHandle::host_client`]. The daemon still owns authorization; this
//! facade prevents deferred model credentials from becoming an ordinary model fallback.
mod auth_flow;
pub use auth_flow::ManagedSessionAuthFlow;
mod attachment;
#[cfg(test)]
mod execution_tests;
#[cfg(test)]
mod setup_tests;
pub use attachment::{ManagedSessionCommandHandle, ManagedSessionConnection};

use crate::{BcodeClient, ClientError, ClientRuntimeContext, PluginServiceResponse};
use bcode_plugin_sdk::managed_session::{
    self as managed, CallOperation, contract::client as endpoint,
};
use std::path::PathBuf;

const MAX_CONFIGURATION_REQUEST: usize = 4096;
// Matches the generic configuration service's bounded, nonsecret setup proposal budget.
const MAX_SETUP_REQUEST: usize = 256 * 1024;
/// Upper bound on a configuration response read back from the daemon.
const MAX_CONFIGURATION_RESPONSE: usize = 1024 * 1024;
/// Longer than the daemon lets all steps of one start take: listing, sign-in check, and opening.
const START_ANSWER: std::time::Duration = std::time::Duration::from_mins(2);

/// Managed-only client retaining the normal config, endpoint, state-root and handshake pipeline.
///
/// This client cannot be converted to a model client or raw connection. Construct a normal
/// `BcodeClient` to materialize model authentication before ordinary model operations.
///
/// ```compile_fail
/// let client = bcode_client::ManagedSessionClient::default_endpoint();
/// // Deferred authentication never exposes an ordinary model connection.
/// let connection = client.connect("ordinary-model-caller");
/// ```
pub struct ManagedSessionClient {
    inner: BcodeClient,
}

/// What a failed native start means for the user, and what to do about it.
const fn native_start_failure(failure: bcode_harness_models::HarnessFailure) -> &'static str {
    use bcode_harness_models::HarnessFailure;
    match failure {
        HarnessFailure::Authentication => {
            "The tool is not signed in. Sign in to it, then choose the model again."
        }
        HarnessFailure::Unsupported | HarnessFailure::InvalidRequest => {
            "The tool did not accept that model. Choose another model, or update the tool."
        }
        HarnessFailure::Unavailable => {
            "The tool could not be started. Check that it is installed and runs, then try again."
        }
        HarnessFailure::Policy => "The tool's settings do not allow that model.",
        HarnessFailure::StaleGeneration | HarnessFailure::Conflict => {
            "The conversation changed while starting the tool. Try again."
        }
        HarnessFailure::Uncertain => {
            "The tool did not confirm the model change. Try again; nothing was sent."
        }
    }
}

impl ManagedSessionClient {
    /// Load the complete current configuration while deferring only model credential materialization.
    /// Configuration/context/profile/auth metadata failures remain connection-blocking errors.
    #[must_use]
    pub fn default_endpoint() -> Self {
        let context = (|| {
            let (config, launch) = crate::load_current_client_config()?;
            let mut context = configured_context(&config, crate::current_working_directory())?;
            context.config_launch = Some(Box::new(launch));
            Ok(context)
        })();
        Self {
            inner: BcodeClient::default_endpoint_with_context(context),
        }
    }

    /// Opt into the slow daemon startup notice described by [`BcodeClient::with_startup_notice`].
    #[must_use]
    pub fn with_startup_notice(mut self, report: fn()) -> Self {
        self.inner = self.inner.with_startup_notice(report);
        self
    }

    /// Configure the maximum wait for application IPC responses, also on connections made later.
    #[must_use]
    pub fn with_request_timeout(mut self, request_timeout: std::time::Duration) -> Self {
        self.inner = self.inner.with_request_timeout(request_timeout);
        self
    }

    /// Wait for the start of an agent until the daemon itself tells how it went.
    ///
    /// The daemon gives an agent a limited time for each step of a start and always answers.
    /// Giving up before that would call a start uncertain that merely goes on. A longer configured
    /// wait stays, and a lost connection is noticed at once as ever.
    #[must_use]
    pub fn waiting_for_start(self) -> Self {
        let wait = self.start_wait();
        self.with_request_timeout(wait)
    }

    fn start_wait(&self) -> std::time::Duration {
        self.request_timeout().max(START_ANSWER)
    }

    /// Return the maximum wait for one application IPC response.
    #[must_use]
    pub const fn request_timeout(&self) -> std::time::Duration {
        self.inner.request_timeout()
    }

    /// Whether a failed start means that the tool did not answer, rather than that it refused:
    /// another start, of another session, may succeed.
    #[must_use]
    pub fn start_may_succeed_later(error: &ClientError) -> bool {
        use bcode_harness_models::HarnessFailure;
        matches!(error, ClientError::Protocol(message)
            if [HarnessFailure::Unavailable, HarnessFailure::Uncertain]
                .into_iter()
                .any(|failure| native_start_failure(failure) == message))
    }

    /// The canonical managed binding of `session_id`, or `None` for an ordinary session.
    ///
    /// Reads retained canonical state only; it neither attaches nor invokes a native plugin.
    /// # Errors
    /// Returns transport, admission or malformed-binding failures.
    pub async fn session_binding(
        &self,
        session_id: bcode_session_models::SessionId,
    ) -> Result<Option<managed::ManagedSessionTargetSnapshot>, ClientError> {
        self.inner.managed_session_binding(session_id).await
    }

    /// Discover terminal-auth metadata for one explicitly selected canonical session/instance.
    ///
    /// Uses the existing session command binding and exact plugin service declaration selector.
    /// Metadata is not readiness or permission; this performs no login, attachment or native launch.
    /// Consumes this client, like `session_auth_flow`; use a separately configured managed client
    /// when opening the subsequent sealed auth flow.
    /// # Errors
    /// Returns canonical binding, explicit instance mismatch, discovery or ambiguous-service errors.
    pub async fn session_terminal_auth_interface(
        self,
        session_id: bcode_session_models::SessionId,
        instance_id: &str,
    ) -> Result<Option<String>, ClientError> {
        let commands = ManagedSessionCommandHandle {
            client: std::sync::Arc::new(self),
            session_id,
            command_connection: std::sync::Arc::default(),
        };
        let binding = commands.binding().await?;
        if binding.instance.instance_id != instance_id {
            return Err(ClientError::Protocol(
                "terminal auth metadata requires the exact canonical managed instance".into(),
            ));
        }
        commands.terminal_auth_interface().await
    }

    /// Revalidate a selected installation and obtain a plugin-owned configuration proposal.
    /// This performs no configuration commit, login or session creation.
    /// # Errors
    /// Rejects changed candidates, unavailable services and uncorrelated native proposals.
    pub async fn prepare_candidate(
        &self,
        request: bcode_harness_models::HarnessPrepareCandidateRequest,
    ) -> Result<bcode_harness_models::HarnessPrepareCandidateResponse, ClientError> {
        request
            .validate()
            .map_err(|_| ClientError::Protocol("invalid candidate preparation".into()))?;
        let response = self
            .execution_request::<endpoint::PrepareCandidateEndpoint>(
                &endpoint::PrepareCandidateRequest {
                    request: request.clone(),
                },
            )
            .await?;
        response
            .validate_for(&request, &request.candidate.plugin_id)
            .map_err(|_| ClientError::Protocol("invalid candidate preparation response".into()))?;
        Ok(response)
    }

    /// Inspect enabled plugins' native installation candidates without instance configuration.
    /// No executable paths, environment overrides, login or provider credentials are accepted.
    /// # Errors
    /// Rejects invalid correlation, excessive fanout and malformed plugin-owned candidates.
    pub async fn discover_candidates(
        &self,
        request: managed::ManagedCandidatesRequest,
    ) -> Result<managed::ManagedCandidatesResponse, ClientError> {
        request
            .validate()
            .map_err(|message| ClientError::Protocol(message.into()))?;
        let response = self
            .execution_request::<endpoint::DiscoverCandidatesEndpoint>(
                &endpoint::DiscoverCandidatesRequest {
                    request: request.clone(),
                },
            )
            .await?;
        if response.request_id != request.request_id || response.plugins.len() > 16 {
            return Err(ClientError::Protocol(
                "invalid candidate discovery response".into(),
            ));
        }
        let native = bcode_harness_models::HarnessCandidatesRequest {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id: request.request_id,
        };
        let mut plugins = std::collections::BTreeSet::new();
        for plugin in &response.plugins {
            if !plugins.insert(&plugin.plugin_id)
                || plugin.validate_for(&native, &plugin.plugin_id).is_err()
            {
                return Err(ClientError::Protocol(
                    "invalid candidate producer or correlation".into(),
                ));
            }
        }
        Ok(response)
    }

    /// Read local registrations without modifying declarative configuration.
    /// # Errors
    /// Returns transport, unsupported-state and registration-store failures.
    pub async fn native_registration_snapshot(
        &self,
    ) -> Result<bcode_harness_models::RegistrationSnapshot, ClientError> {
        self.execution_request::<endpoint::RegistrationSnapshotEndpoint>(&())
            .await
    }

    /// Resolve declared and locally added registrations using the authenticated launch selection.
    /// # Errors
    /// Returns source-verification, transport and registration-store failures.
    pub async fn native_registration_resolution(
        &self,
    ) -> Result<bcode_harness_models::RegistrationResolution, ClientError> {
        self.execution_request::<endpoint::RegistrationResolutionEndpoint>(&())
            .await
    }

    /// Revalidate and save one reviewed native installation without changing configuration.
    /// # Errors
    /// Rejects changed candidates, stale revisions, policy conflicts and transport failures.
    pub async fn commit_native_registration(
        &self,
        request: managed::ManagedRegistrationCommitRequest,
    ) -> Result<bcode_harness_models::RegistrationSnapshot, ClientError> {
        self.execution_request::<endpoint::CommitRegistrationEndpoint>(
            &endpoint::CommitRegistrationRequest { request },
        )
        .await
    }

    /// List enabled provider identities for execution discovery without materializing model credentials.
    /// # Errors
    /// Returns application or transport failures; never performs provider requests.
    pub async fn model_provider_ids(&self) -> Result<Vec<String>, ClientError> {
        Ok(self
            .inner
            .plugin_services()
            .await?
            .into_iter()
            .filter(|service| service.interface_id == bcode_model::contract::INTERFACE_ID_STR)
            .map(|service| service.plugin_id)
            .collect())
    }

    /// Discover exact execution members without materializing an unrelated provider account.
    /// Native advertisements retain unknown entitlement/readiness unless independently proven.
    /// # Errors
    /// Rejects invalid requests, mismatched responses, transport and application failures.
    pub async fn discover_execution_catalog(
        &self,
        request: managed::ManagedExecutionCatalogRequest,
    ) -> Result<managed::ManagedExecutionCatalog, ClientError> {
        request
            .validate()
            .map_err(|message| ClientError::Protocol(message.into()))?;
        let response = self
            .execution_request::<endpoint::ExecutionCatalogEndpoint>(
                &endpoint::ExecutionCatalogRequest {
                    request: request.clone(),
                },
            )
            .await?;
        if response.request_id != request.request_id
            || response.models.len() > 16 * bcode_harness_models::MAX_HARNESS_MODELS + 4096
            || response.issues.len() > 17
        {
            return Err(ClientError::Protocol(
                "invalid execution catalog response".into(),
            ));
        }
        Ok(response)
    }

    /// Start an exact selected managed session through canonical host admission only.
    /// No legacy Open, provider fallback or local native invocation is attempted on failure.
    /// # Errors
    /// Rejects invalid requests, daemon refusal (including unsupported selections), native
    /// start failures and uncorrelated responses.
    pub async fn start_selected_session(
        &self,
        request: managed::ManagedSelectedStartRequest,
    ) -> Result<managed::ManagedSelectedStartResponse, ClientError> {
        request
            .validate()
            .map_err(|message| ClientError::Protocol(message.into()))?;
        let response = self
            .execution_request::<endpoint::StartSelectedEndpoint>(&endpoint::StartSelectedRequest {
                request: request.clone(),
            })
            .await?;
        let native = bcode_harness_models::HarnessModelsRequest {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id: request.open.open_id.clone(),
            instance: request.instance.clone(),
            kind: bcode_harness_models::HarnessModelsRequestKind::OpenSelected {
                open: Box::new(request.open),
                selection: bcode_harness_models::HarnessModelSelection {
                    model_id: request.selection.model_id.clone(),
                },
            },
        };
        response
            .response
            .validate_for(&native)
            .map_err(|_| ClientError::Protocol("invalid selected start response".into()))?;
        // A native start failure is not a changed selection; say what the tool reported.
        if let bcode_harness_models::HarnessModelsResponseKind::Failure { response: failure } =
            &response.response.kind
        {
            return Err(ClientError::Protocol(native_start_failure(*failure).into()));
        }
        if response.selection.requested.model_id != request.selection.model_id
            || response.selection.requested.route != request.selection.route
            || response.selection.requested.account_reference != request.selection.account_reference
            || response.selection.target.route
                != request
                    .selection
                    .route
                    .clone()
                    .ok_or_else(|| ClientError::Protocol("selected route is missing".into()))?
            || response.selection.target.model.model_id != request.selection.model_id
            || matches!(
                &response.response.kind,
                bcode_harness_models::HarnessModelsResponseKind::Failure { .. }
            )
        {
            return Err(ClientError::Protocol(
                "selected start response changed selection".into(),
            ));
        }
        if let bcode_harness_models::HarnessModelsResponseKind::Selected { evidence, .. } =
            &response.response.kind
            && response.selection.target.confirmed_model_id != evidence.effective_model_id
        {
            return Err(ClientError::Protocol(
                "selected response changed effective-model evidence".into(),
            ));
        }
        let kind_matches = matches!(
            &response.response.kind,
            bcode_harness_models::HarnessModelsResponseKind::Selected { .. }
        );
        if !kind_matches {
            return Err(ClientError::Protocol(
                "selected start did not acknowledge selection".into(),
            ));
        }
        Ok(response)
    }

    /// The enabled configured instances and the explicitly configured default.
    ///
    /// # Errors
    ///
    /// Returns transport and service failures; the plugin's own refusal (for example disabled
    /// configuration) is the inner error.
    pub async fn configured_instances(
        &self,
    ) -> Result<
        Result<
            bcode_harness_models::HarnessInstanceCatalog,
            bcode_harness_models::HarnessConfigurationFailure,
        >,
        ClientError,
    > {
        use bcode_harness_models::configuration_contract::client::CatalogEndpoint;
        self.configuration_call::<CatalogEndpoint>(&()).await
    }

    /// Resolve one explicit configured instance or the explicitly requested default. This
    /// grants no execution authority: a returned instance is re-admitted before any effect.
    ///
    /// # Errors
    ///
    /// Returns transport and service failures; the plugin's own refusal is the inner error.
    pub async fn prepare_configured_instance(
        &self,
        selection: bcode_harness_models::HarnessInstanceSelection,
    ) -> Result<
        Result<
            bcode_harness_models::HarnessPreparedInstance,
            bcode_harness_models::HarnessConfigurationFailure,
        >,
        ClientError,
    > {
        use bcode_harness_models::configuration_contract::client::{
            PrepareEndpoint, PrepareRequest,
        };
        self.configuration_call::<PrepareEndpoint>(&PrepareRequest { selection })
            .await
    }

    /// Combine a native plugin's correlated preparation with the generic configured-instance
    /// entry into one reviewable proposal. Nothing is written.
    ///
    /// # Errors
    ///
    /// Rejects uncorrelated proposals before sending; returns transport and service failures.
    /// The plugin's own refusal is the inner error.
    pub async fn prepare_native_setup(
        &self,
        request: bcode_harness_models::HarnessNativeSetupRequest,
    ) -> Result<
        Result<
            bcode_harness_models::HarnessNativeSetup,
            bcode_harness_models::HarnessConfigurationFailure,
        >,
        ClientError,
    > {
        use bcode_harness_models::configuration_contract::client::{
            PrepareSetupEndpoint, PrepareSetupRequest,
        };
        self.configuration_call::<PrepareSetupEndpoint>(&PrepareSetupRequest { request })
            .await
    }

    /// Perform one `managed-session/v1` authentication operation on a fresh dedicated,
    /// authenticated connection, never the generic service route. The carriers keep their
    /// redacted Debug and zeroize their frames; host-normalized failures are returned unchanged.
    ///
    /// # Errors
    ///
    /// Rejects non-authentication endpoints before connecting; returns connection, daemon
    /// admission and undecodable response failures without retrying.
    pub async fn authentication_call<E: bcode_plugin_sdk::TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, ClientError>
    where
        E::Request: serde::Serialize,
        E::Response: serde::de::DeserializeOwned,
    {
        let request = bcode_ipc::ManagedSessionRequest::new::<E>(request)
            .map_err(|_| ClientError::Protocol("invalid managed authentication request".into()))?;
        if !request.is_auth() {
            return Err(ClientError::Protocol(
                "expected managed authentication operation".into(),
            ));
        }
        let mut connection = self.inner.connect("bcode-managed-auth-request").await?;
        connection
            .managed_session_auth(request)
            .await?
            .decode::<E>()
            .map_err(|_| ClientError::Protocol("invalid managed authentication response".into()))
    }

    /// Call one `harness-configuration/v1` operation with its checked frames.
    async fn configuration_call<E: bmux_plugin_sdk::TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, ClientError> {
        let request = bcode_plugin_sdk::endpoint_request::<E>(request)
            .map_err(|_| ClientError::Protocol("invalid configuration request".into()))?;
        let response = self
            .call_plugin_service(request.interface_id, request.operation, request.payload)
            .await?;
        if response.error.is_some() || response.payload.len() > MAX_CONFIGURATION_RESPONSE {
            return Err(ClientError::Protocol(
                "configured managed instances unavailable".into(),
            ));
        }
        bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response.payload)
            .map_err(|_| ClientError::Protocol("invalid configuration response".into()))
    }

    /// Call managed-session endpoint `E` with its checked frames through the validated route.
    async fn execution_request<E: bcode_plugin_sdk::TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, ClientError>
    where
        E::Request: serde::Serialize,
        E::Response: serde::de::DeserializeOwned,
    {
        let frame = managed::request_frame::<E>(request)
            .map_err(|_| ClientError::Protocol("invalid execution request".into()))?;
        let response = self
            .call_plugin_service(
                managed::INTERFACE_ID_STR.into(),
                E::OPERATION.as_str().into(),
                frame,
            )
            .await?;
        if let Some(error) = response.error {
            return Err(ClientError::Server {
                code: error.code,
                message: error.message,
            });
        }
        if response.payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
            return Err(ClientError::Protocol(
                "execution application response exceeds its bound".into(),
            ));
        }
        managed::decode_response_frame::<E>(&response.payload)
            .map_err(|_| ClientError::Protocol("invalid execution application response".into()))
    }

    /// Invoke only managed-session operations or configured-instance discovery/preparation.
    /// No generic plugin/model service route is exposed through deferred authentication.
    ///
    /// # Errors
    /// Rejects unsupported routes or malformed managed requests before connecting. Also returns
    /// normal configuration, artifact/state-location, handshake and daemon application failures.
    pub async fn call_plugin_service(
        &self,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> Result<PluginServiceResponse, ClientError> {
        validate_route(&interface_id, &operation, &payload)?;
        self.inner
            .call_plugin_service(interface_id, operation, payload)
            .await
    }
}

fn configured_context(
    config: &bcode_config::BcodeConfig,
    working_directory: PathBuf,
) -> Result<ClientRuntimeContext, ClientError> {
    // Metadata validation is provider-auth-owned. Missing credentials are not metadata, but
    // unknown accounts, malformed pools and invalid composition must never be swallowed.
    let selection = config.resolved_model_selection();
    if config
        .model
        .profile
        .as_ref()
        .is_some_and(|name| config.resolved_model_profile(name).is_none())
    {
        return Err(ClientError::Protocol(
            "selected model profile is unavailable".into(),
        ));
    }
    bcode_provider_auth::inspect_auth_selection(
        &bcode_provider_auth::ProviderRequestContextResolution {
            config,
            selection: selection.clone(),
        },
    )
    .map_err(|_| {
        ClientError::Protocol("authentication selection metadata could not be verified".into())
    })?;
    // Validate remembered-source references too, without copying or resolving credential values.
    bcode_provider_auth::startup::selected_environment_for_selection(config, &selection).map_err(
        |_| ClientError::Protocol("remembered environment connection is inconsistent".into()),
    )?;
    let effective = bcode_config::encode_effective_config(config)
        .map_err(|_| ClientError::Protocol("client configuration could not be encoded".into()))?;
    Ok(ClientRuntimeContext {
        working_directory: Some(working_directory),
        effective_config_toml: Some(Box::new(effective)),
        repository_plugins: Some(bcode_repository_plugins::standing().identity(config)),
        selected_provider_plugin_id: selection.provider_plugin_id,
        selected_model_id: selection.model_id,
        requested_model_id: selection.selected_model_id,
        // This context is used exclusively by the sealed managed operation surface. Full
        // declarative config remains available for instance/plugin policy and secret custody.
        ..ClientRuntimeContext::default()
    })
}

/// A native setup proposal must correlate a prepared native candidate and carry the native
/// plugin's settings as a table.
fn validate_native_setup(
    request: &bcode_harness_models::HarnessNativeSetupRequest,
) -> Result<(), ClientError> {
    let invalid = || ClientError::Protocol("invalid native setup proposal".into());
    request.request.validate().map_err(|_| invalid())?;
    request
        .response
        .validate_for(&request.request, &request.request.candidate.plugin_id)
        .map_err(|_| invalid())?;
    if !(request.adapter_configuration.is_null() || request.adapter_configuration.is_object())
        || !matches!(
            request.response.kind,
            bcode_harness_models::HarnessPrepareCandidateResponseKind::Prepared { .. }
        )
    {
        return Err(invalid());
    }
    Ok(())
}

/// Check one `harness-configuration/v1` request frame before it leaves the client.
fn validate_configuration_request(operation: &str, payload: &[u8]) -> Result<(), ClientError> {
    use bcode_harness_models::configuration_contract::{self as contract, client};
    use bcode_plugin_sdk::decode_endpoint_request_payload as decode;
    let invalid = || {
        ClientError::Protocol("managed bootstrap only permits validated managed operations".into())
    };
    let budget = if operation == contract::OP_PREPARE_SETUP.as_str() {
        MAX_SETUP_REQUEST
    } else {
        MAX_CONFIGURATION_REQUEST
    };
    if payload.len() > budget {
        return Err(invalid());
    }
    if operation == contract::OP_CATALOG.as_str() {
        return decode::<client::CatalogEndpoint>(payload)
            .map(drop)
            .map_err(|_| invalid());
    }
    if operation == contract::OP_PREPARE.as_str() {
        let client::PrepareRequest { selection } =
            decode::<client::PrepareEndpoint>(payload).map_err(|_| invalid())?;
        return match selection {
            bcode_harness_models::HarnessInstanceSelection::Default => Ok(()),
            bcode_harness_models::HarnessInstanceSelection::Instance { instance_id }
                if !instance_id.is_empty()
                    && instance_id.len() <= 256
                    && instance_id.trim() == instance_id
                    && !instance_id.chars().any(char::is_control) =>
            {
                Ok(())
            }
            bcode_harness_models::HarnessInstanceSelection::Instance { .. } => Err(invalid()),
        };
    }
    if operation == contract::OP_PREPARE_SETUP.as_str() {
        let client::PrepareSetupRequest { request } =
            decode::<client::PrepareSetupEndpoint>(payload).map_err(|_| invalid())?;
        return validate_native_setup(&request);
    }
    Err(invalid())
}

fn validate_route(interface: &str, operation: &str, payload: &[u8]) -> Result<(), ClientError> {
    let invalid = || {
        ClientError::Protocol("managed bootstrap only permits validated managed operations".into())
    };
    if interface == bcode_harness_models::configuration_contract::INTERFACE_ID_STR {
        return validate_configuration_request(operation, payload);
    }
    if interface != managed::INTERFACE_ID_STR
        || payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES
    {
        return Err(invalid());
    }
    validate_managed_request(operation, payload).map_err(|()| invalid())
}

/// Decode and validate one managed-session request frame before it leaves the client. Only the
/// call, execution catalog, candidate, selected-start, registration, history and recovery
/// operations travel this route; authentication requires the dedicated sensitive connection.
fn validate_managed_request(operation: &str, frame: &[u8]) -> Result<(), ()> {
    use bcode_plugin_sdk::managed_session::{contract, decode_request_frame as decode};
    if let Some(operation) = CallOperation::from_operation(operation) {
        return operation.decode_frame(frame).map(drop).map_err(drop);
    }
    if operation == contract::OP_REGISTRATION_SNAPSHOT.as_str() {
        return decode::<endpoint::RegistrationSnapshotEndpoint>(frame)
            .map(drop)
            .map_err(drop);
    }
    if operation == contract::OP_REGISTRATION_RESOLUTION.as_str() {
        return decode::<endpoint::RegistrationResolutionEndpoint>(frame)
            .map(drop)
            .map_err(drop);
    }
    if operation == contract::OP_COMMIT_REGISTRATION.as_str() {
        let query = decode::<endpoint::CommitRegistrationEndpoint>(frame)
            .map_err(drop)?
            .request;
        query.prepare.validate().map_err(drop)?;
        query
            .expected_registration
            .instance
            .validate()
            .map_err(drop)?;
        if query.expected_revision.len() != 64
            || !query
                .expected_revision
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || !query.expected_registration.adapter_settings.is_object()
        {
            return Err(());
        }
        return Ok(());
    }
    if operation == contract::OP_PREPARE_CANDIDATE.as_str() {
        let query = decode::<endpoint::PrepareCandidateEndpoint>(frame)
            .map_err(drop)?
            .request;
        return query.validate().map_err(drop);
    }
    if operation == contract::OP_DISCOVER_CANDIDATES.as_str() {
        let query = decode::<endpoint::DiscoverCandidatesEndpoint>(frame)
            .map_err(drop)?
            .request;
        return query.validate().map_err(drop);
    }
    if operation == contract::OP_EXECUTION_CATALOG.as_str() {
        let query = decode::<endpoint::ExecutionCatalogEndpoint>(frame)
            .map_err(drop)?
            .request;
        return query.validate().map_err(drop);
    }
    if operation == contract::OP_START_SELECTED.as_str() {
        let query = decode::<endpoint::StartSelectedEndpoint>(frame)
            .map_err(drop)?
            .request;
        return query.validate().map_err(drop);
    }
    if operation == contract::OP_HISTORY.as_str() {
        let query = decode::<endpoint::HistoryEndpoint>(frame)
            .map_err(drop)?
            .request;
        return query.validate().map_err(drop);
    }
    if operation == contract::OP_RECOVER.as_str() {
        let query = decode::<endpoint::RecoverEndpoint>(frame)
            .map_err(drop)?
            .request;
        return query.validate().map_err(drop);
    }
    Err(())
}

#[cfg(test)]
mod tests;
