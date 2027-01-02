//! Bounded, producer-selected plugin transport. No model/provider fallback is allowed.

use std::{sync::Arc, time::Duration};

use super::auth_inspection::AdmissionEvidenceChecks as _;
use bcode_harness_models::{HarnessRequest, HarnessServiceResponse};

tokio::task_local! {
    static CREDENTIAL_CALLER: (crate::harness_dispatch::ManagedCaller, super::HarnessOwner, Arc<bcode_plugin_sdk::managed_session::ManagedSessionCall>);
    /// The owner whose pinned configuration a call uses when no caller was admitted for
    /// credentials (the daemon's own observation). Grants no credentials.
    static CONFIGURATION_OWNER: super::HarnessOwner;
}

/// Run `operation` with `owner`'s pinned configuration but no credential admission: the
/// plugin's credential resolver refuses every request. For the daemon's own observation.
pub async fn with_owner_configuration<T>(
    owner: super::HarnessOwner,
    operation: impl std::future::Future<Output = T>,
) -> T {
    CONFIGURATION_OWNER.scope(owner, operation).await
}

/// Retain authenticated admission independently of native request bytes.
pub async fn with_credential_admission<T>(
    caller: crate::harness_dispatch::ManagedCaller,
    owner: super::HarnessOwner,
    call: bcode_plugin_sdk::managed_session::ManagedSessionCall,
    operation: impl std::future::Future<Output = T>,
) -> T {
    CREDENTIAL_CALLER
        .scope((caller, owner, Arc::new(call)), operation)
        .await
}

/// Selected-plugin semantic transport. Implementations never dispatch Bcode tools or model turns.
pub trait ManagedHarnessTransport: Send + Sync {
    /// Deliver a model-selected Open only after its independent canonical delivery claim.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// envelope cannot be delivered or answered; native effects may still have occurred.
    fn invoke_selected(
        &self,
        request: &bcode_harness_models::HarnessModelsRequest,
    ) -> impl std::future::Future<
        Output = Result<bcode_harness_models::HarnessModelsResponse, ManagedHarnessError>,
    > + Send {
        let _ = request;
        async { Err(ManagedHarnessError::Unsupported) }
    }

    /// Deliver one validated envelope. Failure after invocation may have native effects.
    ///
    /// # Errors
    /// Fails when the envelope cannot be delivered or no usable response is returned.
    fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> impl std::future::Future<Output = Result<HarnessServiceResponse, ManagedHarnessError>> + Send;
}

impl ManagedHarnessTransport for HarnessPluginTransport {
    async fn invoke_selected(
        &self,
        request: &bcode_harness_models::HarnessModelsRequest,
    ) -> Result<bcode_harness_models::HarnessModelsResponse, ManagedHarnessError> {
        let bcode_harness_models::HarnessModelsRequestKind::OpenSelected { open, selection } =
            &request.kind
        else {
            return Err(ManagedHarnessError::Invalid);
        };
        // Selected mutations are inaccessible without an admitted canonical owner scope.
        let admitted = CREDENTIAL_CALLER
            .try_with(|(caller, owner, call)| {
                let matches = call.harness.instance == request.instance
                    && owner.session_id.to_string() == open.session_id
                    && owner.generation == open.generation
                    && call.harness.request_id == request.request_id;
                matches.then(|| (caller.clone(), Arc::clone(call)))
            })
            .ok()
            .flatten();
        if admitted.is_none() {
            return Err(ManagedHarnessError::StaleOwner);
        }
        self.begin_sign_in(&request.request_id, &request.instance, open)
            .await?;
        for open in self
            .delivered_opens(open, &request.instance, admitted.as_ref())
            .await
        {
            let wire_request = bcode_harness_models::HarnessModelsRequest {
                schema_version: request.schema_version,
                request_id: request.request_id.clone(),
                instance: request.instance.clone(),
                kind: bcode_harness_models::HarnessModelsRequestKind::OpenSelected {
                    open: Box::new(open),
                    selection: selection.clone(),
                },
            };
            if wire_request.validate().is_ok() {
                return self.call_models(&wire_request).await;
            }
        }
        Err(ManagedHarnessError::Invalid)
    }

    async fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        if let bcode_harness_models::HarnessRequestKind::Open { request: open } = &request.kind {
            let admitted = CREDENTIAL_CALLER
                .try_with(|(caller, _, call)| (caller.clone(), Arc::clone(call)))
                .ok();
            self.begin_sign_in(&request.request_id, &request.instance, open)
                .await?;
            for open in self
                .delivered_opens(open, &request.instance, admitted.as_ref())
                .await
            {
                let wire_request = HarnessRequest {
                    schema_version: request.schema_version,
                    request_id: request.request_id.clone(),
                    instance: request.instance.clone(),
                    kind: bcode_harness_models::HarnessRequestKind::Open { request: open },
                };
                if wire_request.validate().is_ok() {
                    return self
                        .call(
                            &wire_request.instance.plugin_id,
                            wire_request.kind.operation().as_str(),
                            &wire_request,
                        )
                        .await;
                }
            }
            return Err(ManagedHarnessError::Invalid);
        }
        self.call(
            &request.instance.plugin_id,
            request.kind.operation().as_str(),
            request,
        )
        .await
    }
}

impl HarnessPluginTransport {
    /// Tell the plugin which sign-in the process uses that `open` starts, where it can change that.
    /// The user's choice is made here, once for each process, and never stored with the session's
    /// request.
    async fn begin_sign_in(
        &self,
        request_id: &str,
        instance: &bcode_harness_models::HarnessInstance,
        open: &bcode_harness_models::HarnessOpenRequest,
    ) -> Result<(), ManagedHarnessError> {
        use bcode_harness_models::sign_ins_contract as contract;
        if !crate::sign_in_catalog::changes_sign_ins(&self.state, instance) {
            return Ok(());
        }
        let session = (open.session_id)
            .parse::<bcode_session_models::SessionId>()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let view = self.configuration_view().await?;
        let Some(catalog) =
            crate::sign_in_catalog::catalog(&self.state, &view, Some(session), instance).await?
        else {
            return Ok(());
        };
        let begins = (self.state.usage_limits.sign_ins)
            .begin(
                session,
                open.generation,
                &catalog,
                crate::current_unix_millis(),
            )
            .map_err(|_| ManagedHarnessError::NoSignIn)?;
        let request = bcode_harness_models::HarnessUseSignInRequest {
            instance: instance.clone(),
            session_id: open.session_id.clone(),
            generation: open.generation,
            name: begins.name,
            kept: begins.kept,
            note: begins.note,
        };
        let payload = bcode_harness_models::encode_use_sign_in_request(&request)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let inspect = HarnessRequest {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id: request_id.to_owned(),
            instance: instance.clone(),
            kind: bcode_harness_models::HarnessRequestKind::Inspect,
        };
        let response = tokio::time::timeout(
            CALL_TIMEOUT,
            view.invoke_service_with_authority_scoped(
                &instance.plugin_id,
                contract::INTERFACE_ID_STR,
                contract::OP_USE_NEXT.as_str(),
                payload,
                bcode_plugin::PluginInvocationScope::Global,
                self.credential_authority(&inspect),
            ),
        )
        .await
        .map_err(|_| ManagedHarnessError::Deadline)?
        .map_err(|_| ManagedHarnessError::Unavailable)?;
        drop(view);
        // Without it the process would use another sign-in than the one that was chosen.
        let is_used = response.error.is_none()
            && bcode_harness_models::decode_response_frame::<bool>(&response.payload)
                .map_err(|_| ManagedHarnessError::Invalid)?;
        if is_used {
            Ok(())
        } else {
            Err(ManagedHarnessError::Unavailable)
        }
    }

    /// The Open as it may be delivered to the plugin, most complete first: with the bridged
    /// tool advertisements (when an admitted caller exists and none were given) and the
    /// host-composed context, then without the context, then as admitted. The context is
    /// always the host's own; whatever the admitted request carried is replaced. The first
    /// candidate within the contract's bounds is delivered.
    async fn delivered_opens(
        &self,
        admitted_open: &bcode_harness_models::HarnessOpenRequest,
        instance: &bcode_harness_models::HarnessInstance,
        admitted: Option<&(
            crate::harness_dispatch::ManagedCaller,
            Arc<bcode_plugin_sdk::managed_session::ManagedSessionCall>,
        )>,
    ) -> Vec<bcode_harness_models::HarnessOpenRequest> {
        let mut plain = admitted_open.clone();
        plain.context = None;
        let mut bridged = plain.clone();
        if bridged.bridged_tools.is_empty()
            && let Some((caller, call)) = admitted
        {
            bridged.bridged_tools = super::tool_invocation::build_bridged_tool_advertisements(
                &self.state,
                caller,
                call,
            )
            .await;
        }
        let opened_by_parent_tool = matches!(
            admitted,
            Some((crate::harness_dispatch::ManagedCaller::Invocation { .. }, _))
        );
        let mut candidates = Vec::with_capacity(3);
        let config_dir = crate::user_instructions::config_dir();
        if let Some(context) = super::context::compose(
            &self.state,
            &bridged,
            instance,
            opened_by_parent_tool,
            config_dir.as_deref(),
        )
        .await
        {
            let mut full = bridged.clone();
            full.context = Some(context);
            candidates.push(full);
        }
        if bridged != plain {
            candidates.push(bridged);
        }
        candidates.push(plain);
        candidates
    }
}

/// Secret-safe failures at the managed session application boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ManagedHarnessError {
    /// Request or plugin response violates the portable contract.
    #[error("invalid managed harness contract")]
    Invalid,
    /// The settings of a client cannot be served by this daemon.
    #[error(transparent)]
    ConfigurationRefused(super::configuration_views::ConfigurationRefusal),
    /// Canonical session storage could not commit or inspect trustworthy state.
    #[error("managed harness canonical storage unavailable")]
    Storage,
    /// The current durable generation does not authorize this operation.
    #[error("managed harness ownership generation changed")]
    StaleOwner,
    /// The caller may not do this in the session it addresses.
    #[error("this client is not admitted to the managed session")]
    Unauthorized,
    /// A parent's agent wants to approve what it could not do itself without asking the user.
    #[error(
        "this session would itself have to ask the user before doing this, so the user decides; the request is shown to them"
    )]
    UserAnswers,
    /// The agent needs its user to sign in before it can work.
    #[error("the agent is not signed in")]
    SignedOut,
    /// None of the agent's sign-ins may be used now.
    #[error(
        "every sign-in of this agent is turned off or has cost what you allow; `bcode harness sign-ins` shows them"
    )]
    NoSignIn,
    /// The agent of the session is being started or resumed right now, which ends by itself. Until
    /// then it is open whether the session has an agent.
    #[error("the agent of this session is starting")]
    Starting,
    /// The operation conflicts with current state, such as a mutation ID reused with different
    /// content or a missing native target.
    #[error("conflicting managed harness mutation")]
    Conflict,
    /// A message was to let the session go on after a usage limit, but it went on already, or
    /// somebody cancelled its wait.
    #[error("the session went on meanwhile, or its wait for the usage limit was cancelled")]
    WentOn,
    /// Prior delivery has an unresolved outcome and must not be repeated.
    #[error("managed harness outcome uncertain; reconcile without replay")]
    Uncertain,
    /// An enabled matching plugin was not available or failed to answer, the daemon is shutting
    /// down, or a bounded capacity is exhausted.
    #[error("managed harness plugin unavailable")]
    Unavailable,
    /// A bounded operation exceeded its configured deadline.
    #[error("managed harness operation deadline exceeded")]
    Deadline,
    /// The operation is unsupported by this instance's declared capabilities.
    #[error("managed harness operation unsupported")]
    Unsupported,
}

fn validate_auth_selection(
    admission: &crate::harness_dispatch::ManagedAuthAdmission,
    request: &HarnessRequest,
) -> Result<(), ManagedHarnessError> {
    if request.instance != admission.instance
        || admission.scope.namespace.plugin_id != request.instance.plugin_id
        || admission.scope.namespace.credential_namespace
            != request.instance.auth.credential_namespace
        || admission.scope.custody != request.instance.auth.custody
        || !admission.scope.namespace.is_valid()
    {
        return Err(ManagedHarnessError::StaleOwner);
    }
    Ok(())
}

/// Validate ephemeral auth output without releasing the caller's ownership guard or retaining
/// secret-bearing transport bytes. Namespace/custody and positive admission evidence must agree.
fn validate_auth_result(
    admission: &crate::harness_dispatch::ManagedAuthAdmission,
    request: &HarnessRequest,
    payload: &[u8],
) -> Result<
    (
        HarnessServiceResponse,
        Option<super::HarnessAuthAdmissionEvidence>,
    ),
    ManagedHarnessError,
> {
    use bcode_harness_models::HarnessServiceResponseKind;
    let response: HarnessServiceResponse = bcode_harness_models::decode_response_frame(payload)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    response
        .validate_for(request)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let evidence = match &response.kind {
        HarnessServiceResponseKind::AuthStatus { admission, .. } => admission.clone(),
        _ => None,
    };
    let status = match &response.kind {
        HarnessServiceResponseKind::AuthStatus {
            response: status, ..
        } => Some(status),
        HarnessServiceResponseKind::AuthStep { response: step } => Some(&step.status),
        _ => None,
    };
    if let Some(status) = status
        && (status.namespace != admission.scope.namespace
            || status.custody != admission.scope.custody)
    {
        return Err(ManagedHarnessError::StaleOwner);
    }
    if let Some(value) = &evidence {
        let HarnessServiceResponseKind::AuthStatus {
            response: status, ..
        } = &response.kind
        else {
            return Err(ManagedHarnessError::Invalid);
        };
        value.validate_for(&admission.instance, status)?;
    }
    Ok((response, evidence))
}

/// Decode a read-only status without exporting method/login evidence as mutation authority.
fn decode_readonly_auth(
    request: &HarnessRequest,
    payload: &[u8],
) -> Result<super::InspectedHarnessAuth, ManagedHarnessError> {
    if !matches!(
        &request.kind,
        bcode_harness_models::HarnessRequestKind::AuthStatus { verify: false }
    ) {
        return Err(ManagedHarnessError::Unsupported);
    }
    let response: HarnessServiceResponse = bcode_harness_models::decode_response_frame(payload)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    response
        .validate_for(request)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let bcode_harness_models::HarnessServiceResponseKind::AuthStatus {
        response: status,
        admission,
    } = response.kind
    else {
        return Err(ManagedHarnessError::Invalid);
    };
    if status.namespace.plugin_id != request.instance.plugin_id
        || status.namespace.credential_namespace != request.instance.auth.credential_namespace
        || status.custody != request.instance.auth.custody
        || !status.namespace.is_valid()
    {
        return Err(ManagedHarnessError::StaleOwner);
    }
    if let Some(evidence) = &admission {
        evidence.validate_for(&request.instance, &status)?;
    }
    Ok(super::InspectedHarnessAuth {
        status,
        admission: None,
    })
}

/// Deliberate per-call budget. Native readers must drain independently of these polls.
pub(super) const MAX_CALL_BYTES: usize = 1_048_576;
pub(super) const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Uses the selected plugin, not unique-provider discovery or provider-model dispatch.
#[derive(Clone)]
pub struct HarnessPluginTransport {
    state: Arc<crate::ServerState>,
    view: Option<bcode_plugin::PluginServiceConfigView>,
}

/// Ephemeral auth-only envelope. No serialization/debug implementation is exposed to callers.
/// Construct flow steps only from a daemon-issued auth invocation, never an ordinary harness call.
pub struct SensitiveHarnessAuthRequest {
    request: HarnessRequest,
    terminal_preparation: bool,
}

impl SensitiveHarnessAuthRequest {
    /// Build read-only status for the exact admitted instance. Remote verification is not implied.
    #[must_use]
    pub fn status(admission: &crate::harness_dispatch::ManagedAuthAdmission) -> Self {
        Self {
            terminal_preparation: false,
            request: HarnessRequest {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: format!("auth-status:{}", uuid::Uuid::new_v4()),
                instance: admission.instance.clone(),
                kind: bcode_harness_models::HarnessRequestKind::AuthStatus { verify: false },
            },
        }
    }

    /// Take a single daemon-issued login step without copying its sensitive input.
    /// # Errors
    /// Rejects an already consumed invocation. This does not itself authorize delivery.
    pub fn from_invocation(
        invocation: &mut crate::harness_auth::HarnessAuthInvocation,
    ) -> Result<Self, ManagedHarnessError> {
        invocation
            .take_request()
            .map(|request| Self {
                request,
                terminal_preparation: false,
            })
            .ok_or(ManagedHarnessError::Conflict)
    }

    /// Consume one coordinator-issued terminal-preparation begin, never a native login begin.
    /// Caller must reserve the namespace via `begin_client_terminal` before constructing the
    /// invocation, and retain prior-issued claim fencing through plan delivery/client reap.
    /// # Errors
    /// Rejects non-begin commands, wrong method/custody or unsupported execution evidence.
    pub fn from_client_terminal_invocation(
        command: bcode_provider_auth::managed::ManagedAuthCommand,
        instance: bcode_harness_models::HarnessInstance,
        method: &bcode_harness_models::HarnessLoginMethod,
    ) -> Result<(Self, crate::harness_auth::HarnessAuthInvocation), ManagedHarnessError> {
        if command.preparation
            != bcode_provider_auth_models::managed::AuthPreparationMode::ClientTerminal
        {
            return Err(ManagedHarnessError::Unsupported);
        }
        let mut invocation = crate::harness_auth::HarnessAuthInvocation::prepare(command, instance)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let request = invocation
            .take_request()
            .ok_or(ManagedHarnessError::Conflict)?;
        super::validate_client_terminal(method, &request.instance)?;
        let bcode_harness_models::HarnessRequestKind::AuthBegin { request: flow } = &request.kind
        else {
            return Err(ManagedHarnessError::Unsupported);
        };
        if flow.method_id != method.method_id || flow.input.is_some() {
            return Err(ManagedHarnessError::Conflict);
        }
        Ok((
            Self {
                request,
                terminal_preparation: true,
            },
            invocation,
        ))
    }
}

impl HarnessPluginTransport {
    /// Auth-only ephemeral channel, separate from ordinary runtime dispatch and canonical events.
    /// Admission is borrowed across the entire await, retaining its real ownership hold. Request,
    /// response and plugin errors never enter host request traces or observation/model broadcasts.
    /// Only plugin routing metadata is instrumented by the scoped plugin service API.
    /// # Errors
    /// Rejects foreign instance/namespace, unsupported custody/method, non-auth requests,
    /// malformed responses, disabled plugins, oversized payloads and native transport failures.
    /// A login begin that is neither freshly authorized nor a terminal preparation returns
    /// [`ManagedHarnessError::Uncertain`].
    pub async fn invoke_sensitive_auth(
        &self,
        admission: &crate::harness_dispatch::ManagedAuthAdmission,
        input: SensitiveHarnessAuthRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.invoke_auth_inner(admission, input)
            .await
            .map(|(response, _)| response)
    }

    /// Inspect native readiness and optional plugin-declared method/login activity under ownership.
    /// The inspection is auth-only and never persists or broadcasts the native response.
    /// # Errors
    /// Rejects invalid evidence, stale ownership, namespace contradictions and native failures.
    pub async fn inspect_auth(
        &self,
        admission: &crate::harness_dispatch::ManagedAuthAdmission,
    ) -> Result<super::InspectedHarnessAuth, ManagedHarnessError> {
        let (response, evidence) = self
            .invoke_auth_inner(admission, SensitiveHarnessAuthRequest::status(admission))
            .await?;
        let bcode_harness_models::HarnessServiceResponseKind::AuthStatus {
            response: status, ..
        } = response.kind
        else {
            return Err(ManagedHarnessError::Invalid);
        };
        if let Some(value) = &evidence {
            value.validate_for(&admission.instance, &status)?;
        }
        Ok(super::InspectedHarnessAuth {
            status,
            admission: evidence,
        })
    }

    async fn invoke_auth_inner(
        &self,
        admission: &crate::harness_dispatch::ManagedAuthAdmission,
        input: SensitiveHarnessAuthRequest,
    ) -> Result<
        (
            HarnessServiceResponse,
            Option<super::HarnessAuthAdmissionEvidence>,
        ),
        ManagedHarnessError,
    > {
        use bcode_harness_models::HarnessRequestKind;
        let terminal_preparation = input.terminal_preparation;
        let request = input.request;
        request
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        validate_auth_selection(admission, &request)?;
        match &request.kind {
            HarnessRequestKind::AuthStatus { verify: false } => {}
            HarnessRequestKind::AuthBegin { request: flow }
            | HarnessRequestKind::AuthContinue { request: flow }
            | HarnessRequestKind::AuthCancel { request: flow } => {
                if admission.scope.method.is_empty() || flow.method_id != admission.scope.method {
                    return Err(ManagedHarnessError::Unsupported);
                }
                if matches!(&request.kind, HarnessRequestKind::AuthBegin { .. })
                    && !admission.fresh_begin_authorized
                    && !terminal_preparation
                {
                    return Err(ManagedHarnessError::Uncertain);
                }
            }
            _ => return Err(ManagedHarnessError::Unsupported),
        }
        let (artifact_id, daemon_id): (String, String) =
            serde_json::from_str(&admission.scope.waiter.ownership_fence)
                .map_err(|_| ManagedHarnessError::StaleOwner)?;
        let owner = super::HarnessOwner {
            session_id: admission
                .scope
                .waiter
                .session_id
                .parse()
                .map_err(|_| ManagedHarnessError::StaleOwner)?,
            generation: admission.scope.waiter.generation,
            artifact_id,
            daemon_id,
        };
        let store = super::CanonicalHarnessStore::new(&self.state);
        let _ownership = super::ManagedHarnessStore::acquire(&store, &owner).await?;
        if store.selected(&owner).await?.instance != request.instance {
            return Err(ManagedHarnessError::StaleOwner);
        }
        drop(store);
        let payload = Self::with_view(
            Arc::clone(&self.state),
            super::configuration_views::for_owner(&self.state, &owner).await?,
        )
        .auth_payload(&request)
        .await?;
        validate_auth_result(admission, &request, &payload)
    }

    /// Whether the agent of `instance` would refuse to start because nobody is signed in. An agent
    /// that cannot tell is not asked further: starting it shows what it says.
    pub(crate) async fn is_signed_out(
        &self,
        instance: &bcode_harness_models::HarnessInstance,
    ) -> bool {
        use bcode_provider_auth_models::managed::{AuthCustodyMode, AuthReadiness};
        // Only the agent itself knows of a sign-in that it keeps.
        instance.auth.custody == AuthCustodyMode::NativeManaged
            && self
                .inspect_auth_readonly(instance)
                .await
                .is_ok_and(|auth| auth.status.readiness == AuthReadiness::LoginRequired)
    }

    /// Read readiness only; callers must validate canonical selection before and after this call.
    /// No ownership, flow method, login command or native session transport is constructed.
    pub(super) async fn inspect_auth_readonly(
        &self,
        instance: &bcode_harness_models::HarnessInstance,
    ) -> Result<super::InspectedHarnessAuth, ManagedHarnessError> {
        let request = HarnessRequest {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id: format!("auth-status:{}", uuid::Uuid::new_v4()),
            instance: instance.clone(),
            kind: bcode_harness_models::HarnessRequestKind::AuthStatus { verify: false },
        };
        let payload = self.auth_payload(&request).await?;
        decode_readonly_auth(&request, &payload)
    }

    fn credential_authority(
        &self,
        request: &HarnessRequest,
    ) -> Option<bcode_plugin::PluginInvocationAuthority> {
        // Only an owning auth declaration opts into exact semantic credential delivery.
        // Existing harnesses without such a declaration retain their legacy delivery contract.
        let registered = self
            .state
            .plugins
            .auth_provider(&request.instance.auth.provider_id)?;
        if registered.plugin_id != request.instance.plugin_id {
            return None;
        }
        let admitted = CREDENTIAL_CALLER.try_with(Clone::clone).ok();
        Some(if let Some((caller, owner, call)) = admitted {
            let state = Arc::clone(&self.state);
            let runtime = tokio::runtime::Handle::current();
            let resolver: bcode_plugin::SensitiveCredentialResolver =
                Arc::new(move |selection, cancellation| {
                    let (state, runtime) = (Arc::clone(&state), runtime.clone());
                    let (caller, owner, call) = (caller.clone(), owner.clone(), Arc::clone(&call));
                    Box::pin(async move {
                        if cancellation.is_cancelled() {
                            return Err(());
                        }
                        // A plugin may await this on its own runtime; the vault and the
                        // database belong to the host's.
                        let read = runtime.spawn(async move {
                            let admission = crate::harness::CanonicalManagedAdmission::new(
                                crate::harness::CanonicalHarnessStore::new(&state),
                            );
                            tokio::time::timeout(
                                CALL_TIMEOUT,
                                admission.credential(&caller, &owner, &call, &selection),
                            )
                            .await
                            .map_err(|_| ())?
                            .map_err(|_| ())
                        });
                        let secret = read.await.map_err(|_| ())??;
                        if cancellation.is_cancelled() {
                            return Err(());
                        }
                        Ok(secret)
                    })
                });
            credentials_only(resolver)
        } else {
            // Suppress legacy serialized secret maps even when no admission exists.
            credentials_only(Arc::new(|_, _| Box::pin(std::future::ready(Err(())))))
        })
    }

    async fn auth_payload(&self, request: &HarnessRequest) -> Result<Vec<u8>, ManagedHarnessError> {
        request
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        if !matches!(
            &request.kind,
            bcode_harness_models::HarnessRequestKind::AuthStatus { verify: false }
                | bcode_harness_models::HarnessRequestKind::AuthBegin { .. }
                | bcode_harness_models::HarnessRequestKind::AuthContinue { .. }
                | bcode_harness_models::HarnessRequestKind::AuthCancel { .. }
        ) {
            return Err(ManagedHarnessError::Unsupported);
        }
        let plugin_id = &request.instance.plugin_id;
        let manifest = self
            .state
            .plugins
            .registry()
            .manifests()
            .get(plugin_id)
            .ok_or(ManagedHarnessError::Unavailable)?;
        bcode_plugin::harness::harness_contribution(manifest)
            .map_err(|_| ManagedHarnessError::Unavailable)?;
        let bytes = bcode_harness_models::encode_harness_request(request)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        if bytes.len() > MAX_CALL_BYTES {
            return Err(ManagedHarnessError::Invalid);
        }
        // Direct selected-plugin service plumbing has routing-only instrumentation. Do not
        // route through public plugin-service IPC, tool invocation, or request/event tracing.
        let response = tokio::time::timeout(
            CALL_TIMEOUT,
            self.configuration_view()
                .await?
                .invoke_service_with_authority_scoped(
                    plugin_id,
                    bcode_harness_models::contract::INTERFACE_ID_STR,
                    request.kind.operation().as_str(),
                    bytes,
                    bcode_plugin::PluginInvocationScope::Global,
                    self.credential_authority(request),
                ),
        )
        .await
        .map_err(|_| ManagedHarnessError::Deadline)?
        .map_err(|_| ManagedHarnessError::Unavailable)?;
        if response.payload.len() > MAX_CALL_BYTES || response.error.is_some() {
            return Err(ManagedHarnessError::Invalid);
        }
        Ok(response.payload)
    }

    /// Bind to the owning daemon. Caller admission is performed by the application layer.
    #[must_use]
    pub const fn new(state: Arc<crate::ServerState>) -> Self {
        Self { state, view: None }
    }

    pub(crate) const fn with_view(
        state: Arc<crate::ServerState>,
        view: bcode_plugin::PluginServiceConfigView,
    ) -> Self {
        Self {
            state,
            view: Some(view),
        }
    }

    async fn configuration_view(
        &self,
    ) -> Result<bcode_plugin::PluginServiceConfigView, ManagedHarnessError> {
        if let Ok(owner) = CREDENTIAL_CALLER
            .try_with(|(_, owner, _)| owner.clone())
            .or_else(|_| CONFIGURATION_OWNER.try_with(Clone::clone))
        {
            return super::configuration_views::for_owner(&self.state, &owner).await;
        }
        let view = match &self.view {
            Some(view) => view.clone(),
            None => super::configuration_views::baseline(&self.state)?,
        };
        if view.runtime_generation() != self.state.plugins.runtime_generation() {
            return Err(ManagedHarnessError::StaleOwner);
        }
        Ok(view)
    }

    /// Discover native installation candidates with manifest ownership and no credential authority.
    pub(super) async fn discover_candidates(
        &self,
        plugin_id: &str,
        request: &bcode_harness_models::HarnessCandidatesRequest,
    ) -> Result<bcode_harness_models::HarnessCandidatesResponse, ManagedHarnessError> {
        request
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let manifest = self
            .state
            .plugins
            .registry()
            .manifests()
            .get(plugin_id)
            .ok_or(ManagedHarnessError::Unavailable)?;
        bcode_plugin::harness::harness_contribution(manifest)
            .map_err(|_| ManagedHarnessError::Unavailable)?;
        if manifest
            .services
            .iter()
            .filter(|service| {
                service.interface_id == bcode_harness_models::candidates_contract::INTERFACE_ID_STR
            })
            .count()
            != 1
        {
            return Err(ManagedHarnessError::Unsupported);
        }
        let bytes = bcode_harness_models::encode_discover_candidates_request(request)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let response = tokio::time::timeout(
            CALL_TIMEOUT,
            self.configuration_view()
                .await?
                .invoke_service_with_authority_scoped(
                    plugin_id,
                    bcode_harness_models::candidates_contract::INTERFACE_ID_STR,
                    bcode_harness_models::candidates_contract::OP_DISCOVER_CANDIDATES.as_str(),
                    bytes,
                    bcode_plugin::PluginInvocationScope::Global,
                    None,
                ),
        )
        .await
        .map_err(|_| ManagedHarnessError::Deadline)?
        .map_err(|_| ManagedHarnessError::Unavailable)?;
        if response.error.is_some()
            || response.payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES
        {
            return Err(ManagedHarnessError::Invalid);
        }
        let response: bcode_harness_models::HarnessCandidatesResponse =
            bcode_harness_models::decode_response_frame(&response.payload)
                .map_err(|_| ManagedHarnessError::Invalid)?;
        response
            .validate_for(request, plugin_id)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        Ok(response)
    }

    pub(crate) async fn prepare_candidate(
        &self,
        request: &bcode_harness_models::HarnessPrepareCandidateRequest,
    ) -> Result<bcode_harness_models::HarnessPrepareCandidateResponse, ManagedHarnessError> {
        request
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let plugin_id = &request.candidate.plugin_id;
        let manifest = self
            .state
            .plugins
            .registry()
            .manifests()
            .get(plugin_id)
            .ok_or(ManagedHarnessError::Unavailable)?;
        bcode_plugin::harness::harness_contribution(manifest)
            .map_err(|_| ManagedHarnessError::Unavailable)?;
        if manifest
            .services
            .iter()
            .filter(|service| {
                service.interface_id == bcode_harness_models::candidates_contract::INTERFACE_ID_STR
            })
            .count()
            != 1
        {
            return Err(ManagedHarnessError::Unsupported);
        }
        let bytes = bcode_harness_models::encode_prepare_candidate_request(request)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let response = tokio::time::timeout(
            CALL_TIMEOUT,
            self.configuration_view()
                .await?
                .invoke_service_with_authority_scoped(
                    plugin_id,
                    bcode_harness_models::candidates_contract::INTERFACE_ID_STR,
                    bcode_harness_models::candidates_contract::OP_PREPARE_CANDIDATE.as_str(),
                    bytes,
                    bcode_plugin::PluginInvocationScope::Global,
                    None,
                ),
        )
        .await
        .map_err(|_| ManagedHarnessError::Deadline)?
        .map_err(|_| ManagedHarnessError::Unavailable)?;
        if response.error.is_some()
            || response.payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES
        {
            return Err(ManagedHarnessError::Invalid);
        }
        let response: bcode_harness_models::HarnessPrepareCandidateResponse =
            bcode_harness_models::decode_response_frame(&response.payload)
                .map_err(|_| ManagedHarnessError::Invalid)?;
        response
            .validate_for(request, plugin_id)
            .map_err(|_| ManagedHarnessError::Conflict)?;
        Ok(response)
    }

    /// Discover models without opening a conversation or authorizing a selected mutation.
    /// # Errors
    /// Rejects selected opens, disabled plugins and uncorrelated or excessive responses.
    pub(super) async fn discover_models(
        &self,
        request: &bcode_harness_models::HarnessModelsRequest,
    ) -> Result<bcode_harness_models::HarnessModelsResponse, ManagedHarnessError> {
        if !matches!(
            &request.kind,
            bcode_harness_models::HarnessModelsRequestKind::DiscoverModels { .. }
        ) {
            return Err(ManagedHarnessError::Unsupported);
        }
        self.call_models(request).await
    }

    async fn call_models(
        &self,
        request: &bcode_harness_models::HarnessModelsRequest,
    ) -> Result<bcode_harness_models::HarnessModelsResponse, ManagedHarnessError> {
        request
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let plugin_id = &request.instance.plugin_id;
        let manifest = self
            .state
            .plugins
            .registry()
            .manifests()
            .get(plugin_id)
            .ok_or(ManagedHarnessError::Unavailable)?;
        bcode_plugin::harness::harness_contribution(manifest)
            .map_err(|_| ManagedHarnessError::Unavailable)?;
        let bytes = bcode_harness_models::encode_models_request(request)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let inspect = HarnessRequest {
            schema_version: request.schema_version,
            request_id: request.request_id.clone(),
            instance: request.instance.clone(),
            kind: bcode_harness_models::HarnessRequestKind::Inspect,
        };
        // No canonical credential admission is minted by discovery. Native subscription
        // custody stays native; API-key resolution without an admitted owner fails closed.
        let response = tokio::time::timeout(
            CALL_TIMEOUT,
            self.configuration_view()
                .await?
                .invoke_service_with_authority_scoped(
                    plugin_id,
                    bcode_harness_models::models_contract::INTERFACE_ID_STR,
                    request.kind.operation(),
                    bytes,
                    bcode_plugin::PluginInvocationScope::Global,
                    self.credential_authority(&inspect),
                ),
        )
        .await
        .map_err(|_| ManagedHarnessError::Deadline)?
        .map_err(|_| ManagedHarnessError::Unavailable)?;
        if response.payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES
            || response.error.is_some()
        {
            return Err(ManagedHarnessError::Invalid);
        }
        let response: bcode_harness_models::HarnessModelsResponse =
            bcode_harness_models::decode_response_frame(&response.payload)
                .map_err(|_| ManagedHarnessError::Invalid)?;
        response
            .validate_for(request)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        Ok(response)
    }

    pub(super) async fn call(
        &self,
        plugin_id: &str,
        operation: &str,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        request
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        if request.kind.operation().is_sensitive()
            || matches!(
                request.kind,
                bcode_harness_models::HarnessRequestKind::AuthStatus { .. }
            )
        {
            // Authentication has its own ephemeral, trace-exempt custody boundary.
            return Err(ManagedHarnessError::Unsupported);
        }
        if plugin_id != request.instance.plugin_id || operation != request.kind.operation().as_str()
        {
            return Err(ManagedHarnessError::Invalid);
        }
        let manifest = self
            .state
            .plugins
            .registry()
            .manifests()
            .get(plugin_id)
            .ok_or(ManagedHarnessError::Unavailable)?;
        bcode_plugin::harness::harness_contribution(manifest)
            .map_err(|_| ManagedHarnessError::Unavailable)?;
        if plugin_id.is_empty() || plugin_id.len() > 512 {
            return Err(ManagedHarnessError::Invalid);
        }
        let bytes = bcode_harness_models::encode_harness_request(request)
            .map_err(|_| ManagedHarnessError::Invalid)?;
        if bytes.len() > MAX_CALL_BYTES {
            return Err(ManagedHarnessError::Invalid);
        }
        // Error payloads may contain native diagnostics or secret-bearing protocol material.
        // Never forward them to public errors, logs or canonical events.
        let authority = self.credential_authority(request);
        let response = tokio::time::timeout(
            CALL_TIMEOUT,
            self.configuration_view()
                .await?
                .invoke_service_with_authority_scoped(
                    plugin_id,
                    bcode_harness_models::contract::INTERFACE_ID_STR,
                    operation,
                    bytes,
                    bcode_plugin::PluginInvocationScope::Global,
                    authority,
                ),
        )
        .await
        .map_err(|_| ManagedHarnessError::Deadline)?
        .map_err(|_| ManagedHarnessError::Unavailable)?;
        if response.payload.len() > MAX_CALL_BYTES || response.error.is_some() {
            return Err(ManagedHarnessError::Invalid);
        }
        bcode_harness_models::decode_response_frame(&response.payload)
            .map_err(|_| ManagedHarnessError::Invalid)
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use bcode_harness_models::{HarnessAuthBinding, HarnessInstance};
    use bcode_provider_auth_models::managed::{AuthCustodyMode, AuthNamespace};

    fn admission() -> crate::harness_dispatch::ManagedAuthAdmission {
        let instance = HarnessInstance {
            instance_id: "selected".into(),
            plugin_id: "native".into(),
            executable: "/native".into(),
            config_namespace: "/account-a".into(),
            auth: HarnessAuthBinding {
                provider_id: "native-auth".into(),
                profile: "account-a".into(),
                credential_namespace: "/account-a".into(),
                custody: AuthCustodyMode::NativeManaged,
            },
        };
        crate::harness_dispatch::ManagedAuthAdmission {
            scope: crate::harness_auth::VerifiedHarnessAuthScope {
                waiter: bcode_provider_auth::managed::AuthWaiter {
                    session_id: bcode_session_models::SessionId::new().to_string(),
                    generation: 1,
                    ownership_fence: "not-a-real-lease".into(),
                },
                namespace: AuthNamespace {
                    plugin_id: instance.plugin_id.clone(),
                    credential_namespace: instance.auth.credential_namespace.clone(),
                },
                custody: instance.auth.custody,
                method: String::new(),
            },
            instance,
            ownership_hold: Box::new(()),
            fresh_begin_authorized: false,
        }
    }

    #[test]
    fn status_keeps_selected_namespace_and_never_requests_remote_verification() {
        let admission = admission();
        let input = SensitiveHarnessAuthRequest::status(&admission);
        assert!(matches!(
            input.request.kind,
            bcode_harness_models::HarnessRequestKind::AuthStatus { verify: false }
        ));
        assert_eq!(validate_auth_selection(&admission, &input.request), Ok(()));
        assert!(!admission.fresh_begin_authorized);
    }

    fn encode(response: &HarnessServiceResponse) -> Vec<u8> {
        bcode_harness_models::encode_response_frame(response).unwrap()
    }

    #[test]
    fn auth_result_validation_preserves_correlation_and_namespace_fencing() {
        use bcode_harness_models::{
            HARNESS_SCHEMA_VERSION, HarnessOperation, HarnessServiceResponseKind,
        };
        use bcode_provider_auth_models::managed::{AuthReadiness, ManagedAuthStatus};
        let admission = admission();
        let request = SensitiveHarnessAuthRequest::status(&admission).request;
        let mut response = HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation: HarnessOperation::AuthStatus,
            kind: HarnessServiceResponseKind::AuthStatus {
                response: ManagedAuthStatus {
                    namespace: admission.scope.namespace.clone(),
                    custody: admission.scope.custody,
                    readiness: AuthReadiness::LoginRequired,
                },
                admission: None,
            },
        };
        let payload = encode(&response);
        let (_, evidence) = validate_auth_result(&admission, &request, &payload).unwrap();
        assert!(evidence.is_none());
        let readonly = decode_readonly_auth(&request, &payload).unwrap();
        assert_eq!(readonly.status.namespace, admission.scope.namespace);
        assert!(readonly.admission.is_none());
        let mut with_evidence = response.clone();
        if let HarnessServiceResponseKind::AuthStatus { admission, .. } = &mut with_evidence.kind {
            *admission = Some(bcode_harness_models::HarnessAuthAdmissionEvidence {
                schema_version: 1,
                instance: request.instance.clone(),
                method_id: "native-login".into(),
                native_login: bcode_harness_models::HarnessNativeLoginState::Inactive,
            });
        }
        let readonly = decode_readonly_auth(&request, &encode(&with_evidence)).unwrap();
        assert!(readonly.admission.is_none());
        assert_eq!(readonly.status.namespace, admission.scope.namespace);
        response.request_id = "different-request".into();
        assert!(matches!(
            validate_auth_result(&admission, &request, &encode(&response)),
            Err(ManagedHarnessError::Invalid)
        ));
        response.request_id.clone_from(&request.request_id);
        let HarnessServiceResponseKind::AuthStatus {
            response: status, ..
        } = &mut response.kind
        else {
            panic!("fixture")
        };
        status.namespace.credential_namespace = "/different-account".into();
        assert!(validate_auth_result(&admission, &request, &encode(&response)).is_err());
        // The shared response contract rejects WrongOwner before the transport-local
        // namespace check; this remains a fail-closed invalid response, not readable status.
        assert!(matches!(
            decode_readonly_auth(&request, &encode(&response)),
            Err(ManagedHarnessError::Invalid)
        ));
    }

    #[test]
    fn changed_native_config_or_credential_namespace_is_not_the_same_admission() {
        let admission = admission();
        let mut input = SensitiveHarnessAuthRequest::status(&admission);
        input.request.instance.config_namespace = "/account-b".into();
        assert_eq!(
            validate_auth_selection(&admission, &input.request),
            Err(ManagedHarnessError::StaleOwner)
        );
        let mut input = SensitiveHarnessAuthRequest::status(&admission);
        input.request.instance.auth.credential_namespace = "/account-b".into();
        assert_eq!(
            validate_auth_selection(&admission, &input.request),
            Err(ManagedHarnessError::StaleOwner)
        );
    }
}

#[cfg(test)]
mod daemon_observation_tests {
    use super::*;

    #[tokio::test]
    async fn the_daemons_own_observation_carries_its_owner_and_no_credential_admission() {
        let owner = crate::harness::HarnessOwner {
            session_id: bcode_session_models::SessionId::new(),
            generation: 3,
            artifact_id: "artifact".into(),
            daemon_id: "daemon".into(),
        };
        let (configured, admitted) = with_owner_configuration(owner.clone(), async {
            (
                CONFIGURATION_OWNER.try_with(Clone::clone).ok(),
                CREDENTIAL_CALLER.try_with(|_| ()).is_ok(),
            )
        })
        .await;
        // The owner's pinned configuration applies; no caller exists to resolve credentials
        // for, so the plugin's credential resolver refuses every request.
        assert_eq!(configured, Some(owner));
        assert!(!admitted);
    }
}

/// What the host offers a native harness call: the credential `resolver` admits and no service.
fn credentials_only(
    resolver: bcode_plugin::SensitiveCredentialResolver,
) -> bcode_plugin::PluginInvocationAuthority {
    bcode_plugin::PluginInvocationAuthority::default().with_credentials(resolver)
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
