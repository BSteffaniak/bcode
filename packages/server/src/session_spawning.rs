//! Caller-bound composed canonical session creation and ordinary initial turn admission.

use std::sync::Arc;

use bcode_session_models::{
    ClientId, SessionSpawnFailure, SessionSpawnRequest, SessionSpawnResult, SessionSpawnStage,
    TurnAdmission, TurnOrigin, TurnPriority,
};

use crate::{ServerState, session_operations};

/// Producer of a child's first turn when the spawn names no origin.
pub const TURN_PRODUCER: &str = "bcode.session.spawn";

fn failed(stage: SessionSpawnStage, code: &str, message: &str) -> SessionSpawnResult {
    SessionSpawnResult {
        session: None,
        admission: None,
        failure: Some(SessionSpawnFailure {
            stage,
            code: code.into(),
            message: message.into(),
        }),
    }
}

/// The composed spawn request retained in `session_id`'s canonical creation, when it was
/// spawned. Reads one creation event; never replays history.
///
/// # Errors
///
/// * The session's canonical history cannot be read.
pub async fn retained_spawn(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<Option<SessionSpawnRequest>, bcode_session::SessionError> {
    let events = state
        .sessions
        .session_events_range(session_id, 1, 1, 1)
        .await?;
    Ok(events.into_iter().find_map(|event| match event.kind {
        bcode_session_models::SessionEventKind::ChildSessionCreated {
            spawning: Some(spawning),
            ..
        } if spawning.creation.child_id == session_id => Some(*spawning),
        _ => None,
    }))
}

/// Whether `spawn` declared, at canonical creation, that the child surfaces its interactions in
/// `destination`, its canonical parent's view.
///
/// The declaration is the initial admission's interaction route as retained in the immutable
/// creation request; delegated children are declared by their delegation intent. A session that
/// was not spawned this way, or a destination other than its creation parent, is never declared.
#[must_use]
pub fn retained_parent_route(
    spawn: &SessionSpawnRequest,
    destination: bcode_session_models::SessionId,
) -> bool {
    spawn.creation.parent_id == destination
        && (spawn.delegation.is_some()
            || spawn
                .admission
                .execution
                .interaction_route
                .as_ref()
                .is_some_and(|route| {
                    route.version == 1 && route.destination_session_id == destination
                }))
}

fn resolve_registered_profile_metadata(
    registry: &bcode_plugin::AuthProviderRegistry,
    config: &bcode_config::BcodeConfig,
    provider_plugin_id: &str,
    profile: &str,
) -> Result<bcode_provider_auth::ResolvedAuthProfile, &'static str> {
    let metadata =
        bcode_provider_auth::resolve_owned_profile_metadata(config, provider_plugin_id, profile)?;
    if registry
        .get(&metadata.provider_id)
        .is_none_or(|registered| registered.plugin_id != metadata.owner_plugin_id)
    {
        return Err("provider authentication ownership cannot be verified");
    }
    Ok(metadata)
}

fn resolve_provider_context(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    selection: &mut bcode_config::ResolvedModelSelection,
    runtime: &crate::ClientRuntimeContext,
    profile: Option<&str>,
) -> Result<bcode_model::ProviderRequestContext, &'static str> {
    let provider = selection
        .provider_plugin_id
        .as_deref()
        .ok_or("provider is unavailable")?;
    let Some(profile) = profile else {
        if runtime.selected_provider_plugin_id.as_deref() == Some(provider) {
            return Ok(runtime.provider_context.clone());
        }
        return bcode_provider_auth::try_resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution {
                config,
                selection: selection.clone(),
            },
        )
        .map_err(|_| "requested provider configuration cannot be resolved");
    };
    if profile.trim().is_empty() || profile.len() > 256 {
        return Err("invalid auth profile reference");
    }
    let metadata = resolve_registered_profile_metadata(
        state.plugins.auth_provider_registry(),
        config,
        provider,
        profile,
    )?;
    // Exact profile metadata and registry ownership are verified before materialization.
    let owned = bcode_provider_auth::resolve_owned_profile_context(
        config,
        &metadata.provider_id,
        provider,
        &metadata.profile_name,
    )
    .map_err(|_| "requested auth profile ownership or credentials cannot be verified")?;
    selection.auth_profile = Some(metadata.profile_name);
    selection.auth_pool = None;
    Ok(bcode_model::ProviderRequestContext {
        model_profile: selection.model_profile.clone(),
        settings: selection.settings.clone(),
        request: selection.request.clone(),
        ..owned
    })
}

/// Prepare caller-bound spawning selection before creating a child or admitting work.
///
/// Malformed client configuration never falls back to daemon configuration. Clients without
/// runtime context use the same startup configuration policy as direct ordinary turn admission.
/// Model catalog negotiation remains owned by ordinary turn admission.
#[cfg(test)]
async fn session_spawn_runtime_context(
    state: &ServerState,
    client_id: ClientId,
    request: &SessionSpawnRequest,
) -> Result<Option<crate::ClientRuntimeContext>, bcode_session_models::SessionApplicationFailure> {
    let runtime = state.client_runtime_context(client_id).await;
    prepare_runtime_context(state, runtime, request)
        .await
        .map_err(|message| bcode_session_models::SessionApplicationFailure {
            code: "session_spawn_selection_unavailable".into(),
            message: message.into(),
        })
}

async fn child_config(
    state: &ServerState,
    runtime: Option<&crate::ClientRuntimeContext>,
    request: &SessionSpawnRequest,
) -> Result<bcode_config::BcodeConfig, &'static str> {
    let config = match runtime {
        Some(context) => {
            let contents = context
                .effective_config_toml
                .as_deref()
                .ok_or("caller effective configuration is unavailable")?;
            bcode_config::decode_effective_config(contents)
                .map_err(|_| "caller effective configuration is unsupported")?
        }
        None => state.startup_config.clone(),
    };
    if request.admission.execution.provider_plugin_id.is_none()
        && matches!(
            config
                .execution
                .default_selection
                .as_ref()
                .map(|selection| &selection.route),
            Some(bcode_model::execution::ExecutionRoute::ManagedHarness { .. })
        )
    {
        // V1 composed spawn has no selected-harness intent or native admission receipt.
        // Never inherit an unrelated provider merely because the canonical request cannot
        // represent this configured backend. A versioned managed spawn contract is required.
        return Err("managed child selection requires a versioned managed spawn contract");
    }
    if let Some(agent) = request.admission.execution.agent_profile.as_deref()
        && crate::resolve_agent_id(state, agent).await.is_none()
    {
        return Err("requested agent profile is unavailable");
    }
    Ok(config)
}

fn child_selection(
    config: &bcode_config::BcodeConfig,
    runtime: Option<&crate::ClientRuntimeContext>,
    request: &SessionSpawnRequest,
) -> bcode_config::ResolvedModelSelection {
    let mut selected_config = config.clone();
    let environment = bcode_config::ConfigEnvironmentSnapshot::new(
        std::collections::BTreeMap::new(),
        request.creation.working_directory.clone(),
    );
    let baseline = config.resolved_model_selection_with_environment(&environment);
    // Flatten the selected profile before explicit overrides: profile values must not override
    // a caller's requested model/provider when the canonical resolver applies profile precedence.
    selected_config.model.profile = None;
    selected_config.model.provider_plugin_id = runtime
        .and_then(|context| context.selected_provider_plugin_id.clone())
        .or(baseline.provider_plugin_id);
    selected_config.model.model_id = runtime
        .and_then(|context| context.selected_model_id.clone())
        .or(baseline.model_id);
    selected_config.model.auth_profile = baseline.auth_profile;
    selected_config.model.auth_pool = baseline.auth_pool;
    selected_config.model.settings = baseline.settings;
    selected_config.model.reasoning = baseline.reasoning;
    if let Some(provider) = &request.admission.execution.provider_plugin_id {
        if selected_config.model.provider_plugin_id.as_ref() != Some(provider) {
            selected_config.model.auth_profile = None;
            selected_config.model.auth_pool = None;
            selected_config.model.external_auth_binding = None;
            selected_config.model.settings.clear();
        }
        selected_config.model.provider_plugin_id = Some(provider.clone());
    }
    if let Some(model) = &request.admission.execution.model_id {
        selected_config.model.model_id = Some(model.clone());
    }
    selected_config.resolved_model_selection_with_environment(&environment)
}

async fn prepare_runtime_context(
    state: &ServerState,
    runtime: Option<crate::ClientRuntimeContext>,
    request: &SessionSpawnRequest,
) -> Result<Option<crate::ClientRuntimeContext>, &'static str> {
    let config = child_config(state, runtime.as_ref(), request).await?;
    // A pinned session route is not a profile hint. Recheck membership with the
    // caller configuration, even when the child inherits the model unchanged.
    if let Some(context) = runtime.as_ref()
        && let Some(account) = context.provider_context.account_reference.as_deref()
        && request.auth_profile.is_none()
        && request
            .admission
            .execution
            .provider_plugin_id
            .as_ref()
            .is_none_or(|provider| Some(provider) == context.selected_provider_plugin_id.as_ref())
    {
        let provider = context
            .selected_provider_plugin_id
            .as_deref()
            .ok_or("missing child account provider")?;
        let model = request
            .admission
            .execution
            .model_id
            .as_deref()
            .or(context.selected_model_id.as_deref())
            .ok_or("missing child account model")?;
        if context.provider_context.external_auth_binding.is_some()
            || context.provider_context.auth_pool.is_some()
            || !context.provider_context.auth_candidates.is_empty()
        {
            return Err("ambiguous child account selection");
        }
        let mut checked =
            crate::provider_accounts::validate(state, &config, provider, model, account)
                .await
                .map_err(|_| "child account model unavailable")?;
        crate::provider_accounts::preserve_request_context(&mut checked, &context.provider_context);
        let mut child = context.clone();
        if request.admission.execution.model_id.is_some() {
            child.requested_model_id = Some(model.to_owned());
            child.selected_model_id = Some(model.to_owned());
        }
        child.provider_context = checked;
        return Ok(Some(child));
    }
    if request.auth_profile.is_none()
        && request.admission.execution.provider_plugin_id.is_none()
        && request.admission.execution.model_id.is_none()
    {
        return Ok(runtime);
    }
    let mut selection = child_selection(&config, runtime.as_ref(), request);
    selection
        .validate_selection()
        .map_err(|_| "requested provider/model selection is incomplete")?;
    let mut context = runtime.clone().unwrap_or_default();
    let mut provider_context = resolve_provider_context(
        state,
        &config,
        &mut selection,
        &context,
        request.auth_profile.as_deref(),
    )?;
    crate::overlay_transient_process_env(&mut provider_context, context.process_env.clone());
    context.selected_provider_plugin_id = selection.provider_plugin_id;
    context.requested_model_id = request
        .admission
        .execution
        .model_id
        .clone()
        .or(selection.selected_model_id);
    context.selected_model_id = selection.model_id;
    context.provider_context = provider_context;
    Ok(Some(context))
}

/// Create an ordinary child and admit its initial input through the canonical scheduler.
///
/// The caller is verified by the application handle. All request preparation precedes effects.
/// Canonical creation retains the immutable composed request. Later failures retain known
/// receipts and never delete the child or its existing worktree.
pub async fn spawn(
    state: &Arc<ServerState>,
    client_id: ClientId,
    request: SessionSpawnRequest,
) -> SessionSpawnResult {
    if request.delegation.is_some() {
        // Delegation intent is host-derived from an authenticated tool invocation; a client
        // cannot assert one.
        return failed(
            SessionSpawnStage::Preparation,
            "session_spawn_delegation_unauthorized",
            "delegated children are created only by the host's delegation operation",
        );
    }
    let mut request = request;
    // A recipe stands in for the runtime context of the client the caller acts for; it is
    // resolved for the child's working directory and never retained with the request.
    let runtime = if let Some(recipe) = request.admission.execution_recipe.take() {
        match crate::execution_recipe_runtime_context(
            &recipe,
            &request.creation.working_directory,
            &state.startup_config.config_recovery,
        ) {
            Ok(runtime) => Some(runtime),
            Err(bcode_session::SessionError::TurnAdmission(error)) => {
                return failed(
                    SessionSpawnStage::Preparation,
                    match error {
                        bcode_session_models::TurnAdmissionMetadataError::ExecutionRecipeIncompatible => {
                            "execution_recipe_incompatible"
                        }
                        _ => "execution_recipe_unavailable",
                    },
                    &error.to_string(),
                );
            }
            Err(error) => {
                return failed(
                    SessionSpawnStage::Preparation,
                    "execution_recipe_unavailable",
                    &error.to_string(),
                );
            }
        }
    } else {
        state.client_runtime_context(client_id).await
    };
    Box::pin(spawn_with_runtime(state, client_id, runtime, request)).await
}

/// Create a delegated child under the delegating parent's runtime context.
///
/// The caller authenticated the delegating tool invocation and derived `request.delegation`
/// from it. Work is admitted under a fresh host client identity, as for other host-initiated
/// turns, and the child's interactions are routed to its parent.
pub async fn spawn_delegated(
    state: &Arc<ServerState>,
    runtime: Option<crate::ClientRuntimeContext>,
    request: SessionSpawnRequest,
) -> SessionSpawnResult {
    if request.delegation.is_none() {
        return failed(
            SessionSpawnStage::Preparation,
            "session_spawn_delegation_missing",
            "delegated spawning requires a delegation intent",
        );
    }
    Box::pin(spawn_with_runtime(state, ClientId::new(), runtime, request)).await
}

async fn spawn_with_runtime(
    state: &Arc<ServerState>,
    client_id: ClientId,
    runtime: Option<crate::ClientRuntimeContext>,
    request: SessionSpawnRequest,
) -> SessionSpawnResult {
    let mut request = request;
    // The runtime context is already chosen; a recipe is never retained with the request.
    request.admission.execution_recipe = None;
    if request.version != 1 {
        return failed(
            SessionSpawnStage::Preparation,
            "session_spawn_version_unsupported",
            "unsupported composed spawning request version",
        );
    }
    if request.creation.parent_id == request.creation.child_id {
        return failed(
            SessionSpawnStage::Preparation,
            "session_spawn_parent_invalid",
            "a child cannot be its own parent",
        );
    }
    // A route to the parent is retained in the child's canonical creation and is the only way a
    // non-delegated child may later surface its interactions in its parent's view
    // (`retained_parent_route`). Any other destination, or an unknown route version, is refused.
    if request
        .admission
        .execution
        .interaction_route
        .as_ref()
        .is_some_and(|route| {
            route.version != 1
                || (route.destination_session_id != request.creation.child_id
                    && route.destination_session_id != request.creation.parent_id)
        })
    {
        return failed(
            SessionSpawnStage::Preparation,
            "session_spawn_interaction_route_invalid",
            "child interactions must target the child or its parent",
        );
    }
    if request.admission.execution.request_context_id.is_some()
        || !request.admission.execution.historical_context.is_empty()
    {
        return failed(
            SessionSpawnStage::Preparation,
            "session_spawn_context_invalid",
            "fresh ordinary children cannot inherit request-only or historical context capabilities",
        );
    }
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return failed(
            SessionSpawnStage::Preparation,
            "session_application_stopped",
            "session application is shutting down",
        );
    }
    if crate::ambiguous_session_location_response(state, request.creation.parent_id)
        .await
        .is_some()
        || crate::ambiguous_session_location_response(state, request.creation.child_id)
            .await
            .is_some()
    {
        return failed(
            SessionSpawnStage::Preparation,
            "session_location_ambiguous",
            "verify the canonical session state location before spawning",
        );
    }
    if state
        .active_session_namespace_mismatch(request.creation.child_id, client_id)
        .await
        .is_some()
    {
        return failed(
            SessionSpawnStage::Preparation,
            "session_incompatible_active_client",
            "child is active for an incompatible client",
        );
    }
    Box::pin(spawn_in_directory(state, client_id, runtime, request)).await
}

async fn spawn_in_directory(
    state: &Arc<ServerState>,
    client_id: ClientId,
    runtime: Option<crate::ClientRuntimeContext>,
    mut request: SessionSpawnRequest,
) -> SessionSpawnResult {
    if !request.creation.working_directory.is_absolute() {
        return failed(
            SessionSpawnStage::Preparation,
            "working_directory_must_be_absolute",
            "spawning requires an absolute working directory",
        );
    }
    let Ok(directory) = request.creation.working_directory.canonicalize() else {
        return failed(
            SessionSpawnStage::Preparation,
            "working_directory_unavailable",
            "working directory is unavailable",
        );
    };
    if !directory.is_dir() {
        return failed(
            SessionSpawnStage::Preparation,
            "working_directory_not_directory",
            "working directory is not a directory",
        );
    }
    request.creation.working_directory = directory.clone();
    if let Some(path) = request.worktree_directory.as_ref() {
        if !path.is_absolute() {
            return failed(
                SessionSpawnStage::Preparation,
                "worktree_invalid",
                "worktree directory must be absolute",
            );
        }
        let Ok(parent) = state
            .sessions
            .session_summary_non_owning(request.creation.parent_id)
            .await
        else {
            return failed(
                SessionSpawnStage::Preparation,
                "spawn_parent_unavailable",
                "parent canonical session cannot be verified",
            );
        };
        let cwd = parent.working_directory;
        let path = path.clone();
        // A delegated child may work in another local repository. The delegating tool declares
        // that directory to the permission policy, which decides about directories outside the
        // parent's workspace before the delegation reaches the host.
        let delegated = request.delegation.is_some();
        let registered = tokio::task::spawn_blocking(move || {
            let registered = bcode_worktree::validate_registered_worktree(&cwd, &path);
            if delegated && registered.is_err() {
                return bcode_worktree::validate_registered_worktree(&path, &path);
            }
            registered
        })
        .await;
        match registered {
            Ok(Ok(worktree)) if worktree.path() == directory => {
                request.worktree_directory = Some(directory);
            }
            _ if delegated => {
                return failed(
                    SessionSpawnStage::Preparation,
                    "worktree_invalid",
                    "cwd is not the top directory of a Git checkout; pass the checkout's top directory, or omit worktree to run in a plain directory",
                );
            }
            _ => {
                return failed(
                    SessionSpawnStage::Preparation,
                    "worktree_invalid",
                    "working directory must match an existing registered worktree of the parent repository",
                );
            }
        }
    }
    Box::pin(spawn_with_admission(state, client_id, runtime, request)).await
}

async fn spawn_with_admission(
    state: &Arc<ServerState>,
    client_id: ClientId,
    runtime: Option<crate::ClientRuntimeContext>,
    mut request: SessionSpawnRequest,
) -> SessionSpawnResult {
    request.admission.activity = None;
    if request.admission.origin.is_none() {
        request.admission.origin = Some(TurnOrigin {
            producer: if request.delegation.is_some() {
                crate::native_delegation::TURN_PRODUCER.into()
            } else {
                TURN_PRODUCER.into()
            },
            correlation_id: None,
            display_label: None,
        });
    }
    if request.admission.idempotency_key.is_none() {
        request.admission.idempotency_key = Some(request.creation.child_id.to_string());
    }
    if request.admission.validate().is_err() {
        return failed(
            SessionSpawnStage::Preparation,
            "session_spawn_options_invalid",
            "invalid composed spawning admission options",
        );
    }
    // Resolves configured auth references through the existing provider-owned context path.
    // Credentials are request-scoped and never enter the retained canonical envelope.
    let runtime_context = match prepare_runtime_context(state, runtime, &request).await {
        Ok(context) => context,
        Err(message) => {
            return failed(
                SessionSpawnStage::Preparation,
                "session_spawn_selection_unavailable",
                message,
            );
        }
    };
    let session = match Box::pin(state.sessions.create_spawning_session(request.clone())).await {
        Ok(session) => session,
        Err(error) => {
            // Callers receive a fixed code; the daemon log keeps the cause for diagnosis.
            tracing::warn!(
                child_id = %request.creation.child_id,
                parent_id = %request.creation.parent_id,
                error = %error,
                "composed child creation could not be verified"
            );
            return creation_failed(state, &request).await;
        }
    };
    state
        .session_catalog
        .upsert_native_session(session.clone())
        .await;
    Box::pin(admit_spawned_session(
        state,
        client_id,
        request,
        session,
        runtime_context,
    ))
    .await
}

async fn creation_failed(state: &ServerState, request: &SessionSpawnRequest) -> SessionSpawnResult {
    let mut result = failed(
        SessionSpawnStage::Creation,
        "session_spawn_creation_failed",
        "canonical child creation could not be verified; inspect the retained child identity before retrying the identical request",
    );
    result.session = state
        .sessions
        .session_summary_non_owning(request.creation.child_id)
        .await
        .ok();
    result
}

async fn admit_spawned_session(
    state: &Arc<ServerState>,
    client_id: ClientId,
    request: SessionSpawnRequest,
    session: bcode_session_models::SessionSummary,
    runtime_context: Option<crate::ClientRuntimeContext>,
) -> SessionSpawnResult {
    let mut result = SessionSpawnResult {
        session: Some(session.clone()),
        admission: None,
        failure: None,
    };
    if request.admission.priority != TurnPriority::Interactive {
        result.admission = Some(TurnAdmission::Rejected(
            bcode_session_models::TurnRejectionReason::ExecutionPolicy,
        ));
        return result;
    }
    let mut execution_admission = request.admission.clone();
    if let Some(context) = &runtime_context {
        if execution_admission.execution.model_id.is_some() {
            execution_admission
                .execution
                .model_id
                .clone_from(&context.selected_model_id);
        }
        if execution_admission.execution.provider_plugin_id.is_some() {
            execution_admission
                .execution
                .provider_plugin_id
                .clone_from(&context.selected_provider_plugin_id);
        }
    }
    if let Some(failure) = bind_inherited_account(state, session.id, runtime_context.as_ref()).await
    {
        result.failure = Some(failure);
        return result;
    }
    let mut ownership = None;
    let admission = Box::pin(session_operations::submit_turn_with_runtime_context(
        state,
        session.id,
        client_id,
        request.input,
        execution_admission,
        &mut ownership,
        runtime_context,
    ))
    .await;
    drop(ownership);
    match admission {
        Ok(admission) => result.admission = Some(admission),
        Err(error) => {
            if let Some((producer, key)) = request.admission.idempotency_identity() {
                result.admission = state
                    .sessions
                    .turn_receipt(session.id, producer, key)
                    .await
                    .ok()
                    .flatten()
                    .map(TurnAdmission::Existing);
            }
            let (code, message, cause) = match error {
                session_operations::SubmitTurnError::Admission(error) => (
                    "session_spawn_admission_failed",
                    "initial turn admission failed; inspect the canonical child and admission identity",
                    error.to_string(),
                ),
                session_operations::SubmitTurnError::Dispatch(error) => (
                    "session_spawn_dispatch_failed",
                    "initial turn dispatch failed; durable admission may exist; inspect the exact receipt before retrying",
                    error.to_string(),
                ),
            };
            // Callers receive a fixed code; the daemon log keeps the cause for diagnosis.
            tracing::warn!(child_id = %session.id, code, error = %cause, "composed child initial turn was not admitted");
            result.failure = Some(SessionSpawnFailure {
                stage: SessionSpawnStage::Admission,
                code: code.into(),
                message: message.into(),
            });
        }
    }
    result
}

/// Failure code of an inherited account that cannot be used right now but may be shortly, for
/// example while its credentials are being refreshed.
pub const ACCOUNT_BUSY: &str = "session_spawn_account_busy";

/// Record a child's inherited account as its durable model selection.
///
/// An account reaches a session only through a checked model selection, which turns verify
/// against the caller configuration. A child inheriting its parent's account runs under the
/// configuration it was spawned with, so the same selection is recorded with that configuration
/// before the initial turn; otherwise the child's turns reject the account as changed.
///
/// A failure names the secret-safe reason. [`ACCOUNT_BUSY`] marks one that an identical retry may
/// clear.
pub async fn bind_inherited_account(
    state: &ServerState,
    child: bcode_session_models::SessionId,
    runtime: Option<&crate::ClientRuntimeContext>,
) -> Option<SessionSpawnFailure> {
    let context = runtime?;
    let account = context.provider_context.account_reference.clone()?;
    let failed = |code: &str, reason: &str| {
        tracing::warn!(child_id = %child, code, reason, "inherited child account was not bound");
        Some(SessionSpawnFailure {
            stage: SessionSpawnStage::Admission,
            code: code.into(),
            message: format!("the inherited account could not be selected for the child: {reason}"),
        })
    };
    let failure = |reason: &str| failed("session_spawn_selection_unavailable", reason);
    // Storage errors may name paths; the daemon log keeps them.
    let session_failure = |error: &bcode_session::SessionError| {
        tracing::warn!(child_id = %child, %error, "child model selection could not be stored");
        failure("the child's model selection could not be stored")
    };
    let Ok(config) = crate::provider_accounts::explicit_config(Some(context)) else {
        return failure("caller configuration is unavailable");
    };
    let Some(model_id) = context.selected_model_id.clone() else {
        return failure("missing child account model");
    };
    let expected_revision = match state.sessions.session_model_revision(child).await {
        Ok(revision) => revision,
        Err(error) => return session_failure(&error),
    };
    match session_operations::set_model_checked(
        state,
        child,
        &config,
        session_operations::ModelChange {
            provider_plugin_id: context.selected_provider_plugin_id.clone(),
            model_id,
            external_auth_binding: None,
            account_reference: Some(account),
            expected_revision,
        },
    )
    .await
    {
        Ok(_) => None,
        Err(session_operations::SetModelError::AccountBusy(reason)) => {
            failed(ACCOUNT_BUSY, &reason)
        }
        Err(session_operations::SetModelError::Session(error)) => session_failure(&error),
        Err(error) => failure(&error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::{SessionChildCreateRequest, SessionId, TurnAdmissionMetadata};

    fn spawn_auth_config() -> bcode_config::BcodeConfig {
        let mut config = bcode_config::BcodeConfig::default();
        config.auth.profiles.insert(
            "selected".into(),
            bcode_config::AuthProfileConfig {
                backend: "aws".into(),
                provider_id: Some("openai".into()),
                owner_plugin_id: Some("bcode.openai-compatible".into()),
                scheme: Some("api_key".into()),
                map: std::collections::BTreeMap::from([(
                    "api_key".into(),
                    bcode_config::AuthCredentialMapping {
                        env: Some("BCODE_SPAWN_TEST_KEY".into()),
                        key: None,
                    },
                )]),
                settings: std::collections::BTreeMap::from([(
                    "env.BCODE_SPAWN_TEST_KEY".into(),
                    "test-only".into(),
                )]),
            },
        );
        config
    }

    fn spawn_auth_registry(owner: &str) -> bcode_plugin::AuthProviderRegistry {
        let mut registry = bcode_plugin::AuthProviderRegistry::new();
        for provider in ["openai", "openrouter", "xai"] {
            registry
                .register(
                    owner,
                    bcode_plugin::AuthProviderContribution {
                        purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
                        external_sources: Vec::new(),
                        schema_version:
                            bcode_provider_auth_models::AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
                        provider_id: provider.into(),
                        display_name: provider.into(),
                        methods: vec![bcode_plugin::AuthMethodContribution::Interactive {
                            method_id: "login".into(),
                            display_name: "Login".into(),
                            credentials: Vec::new(),
                            supports_revocation: false,
                        }],
                    },
                )
                .unwrap();
        }
        registry
    }

    #[test]
    fn explicit_profile_selects_exact_provider_from_multi_provider_plugin() {
        let config = spawn_auth_config();
        let registry = spawn_auth_registry("bcode.openai-compatible");
        let metadata = resolve_registered_profile_metadata(
            &registry,
            &config,
            "bcode.openai-compatible",
            "selected",
        )
        .unwrap();
        assert_eq!(metadata.provider_id, "openai");
        let context = bcode_provider_auth::resolve_owned_profile_context(
            &config,
            &metadata.provider_id,
            &metadata.owner_plugin_id,
            &metadata.profile_name,
        )
        .unwrap();
        assert_eq!(context.auth_profile.as_deref(), Some("selected"));
        assert_eq!(
            context.auth.unwrap().credentials["api_key"].value,
            "test-only"
        );
        assert_eq!(context.auth_candidates, Vec::new());
        assert!(context.auth_pool.is_none());
    }

    #[test]
    fn explicit_profile_rejects_foreign_missing_and_unverifiable_registry_ownership() {
        let config = spawn_auth_config();
        for registry in [
            spawn_auth_registry("bcode.foreign"),
            bcode_plugin::AuthProviderRegistry::new(),
        ] {
            assert!(
                resolve_registered_profile_metadata(
                    &registry,
                    &config,
                    "bcode.openai-compatible",
                    "selected",
                )
                .is_err()
            );
        }
        let registry = spawn_auth_registry("bcode.openai-compatible");
        for owner in [None, Some("bcode.foreign"), Some("")] {
            let mut config = config.clone();
            config
                .auth
                .profiles
                .get_mut("selected")
                .unwrap()
                .owner_plugin_id = owner.map(str::to_owned);
            assert!(
                resolve_registered_profile_metadata(
                    &registry,
                    &config,
                    "bcode.openai-compatible",
                    "selected",
                )
                .is_err()
            );
        }
    }

    async fn fixture() -> (tempfile::TempDir, Arc<ServerState>, SessionSpawnRequest) {
        let root = tempfile::tempdir().unwrap();
        let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
        let parent = sessions
            .create_session(None, std::env::current_dir().unwrap())
            .await
            .unwrap();
        let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
        let request = SessionSpawnRequest {
            delegation: None,
            version: 1,
            creation: SessionChildCreateRequest {
                child_id: SessionId::new(),
                parent_id: parent.id,
                name: Some("spawned".into()),
                working_directory: std::env::current_dir().unwrap(),
            },
            worktree_directory: None,
            input: "initial input".into(),
            admission: TurnAdmissionMetadata {
                priority: TurnPriority::Background,
                ..Default::default()
            },
            auth_profile: None,
            managed: None,
        };
        (root, state, request)
    }

    #[tokio::test]
    async fn composed_rejection_preserves_child_and_conflicting_retry_does_not_submit() {
        let (_root, state, original) = fixture().await;
        let first = Box::pin(spawn(&state, ClientId::new(), original.clone())).await;
        first.validate().unwrap();
        assert_eq!(
            first.session.as_ref().unwrap().id,
            original.creation.child_id
        );
        assert_eq!(
            first.admission,
            Some(TurnAdmission::Rejected(
                bcode_session_models::TurnRejectionReason::ExecutionPolicy
            ))
        );
        let retry = Box::pin(spawn(&state, ClientId::new(), original.clone())).await;
        retry.validate().unwrap();
        assert_eq!(
            retry.session.as_ref().unwrap().id,
            first.session.as_ref().unwrap().id
        );
        assert_eq!(retry.admission, first.admission);
        let before = state
            .sessions
            .session_history(original.creation.child_id)
            .await
            .unwrap();
        let mut changed = original;
        changed.input = "different input".into();
        let conflict = Box::pin(spawn(&state, ClientId::new(), changed)).await;
        conflict.validate().unwrap();
        assert_eq!(conflict.failure.unwrap().stage, SessionSpawnStage::Creation);
        assert!(conflict.admission.is_none());
        assert_eq!(
            state
                .sessions
                .session_history(first.session.unwrap().id)
                .await
                .unwrap(),
            before
        );
    }

    fn route_to(destination: SessionId) -> bcode_session_models::ExecutionInteractionRoute {
        bcode_session_models::ExecutionInteractionRoute {
            version: 1,
            destination_session_id: destination,
        }
    }

    fn routed(destination: SessionId) -> bcode_session_models::TurnExecutionOptions {
        bcode_session_models::TurnExecutionOptions {
            interaction_route: Some(route_to(destination)),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_child_spawned_with_a_parent_route_may_route_later_turns_to_that_parent_only() {
        let (_root, state, mut request) = fixture().await;
        let parent = request.creation.parent_id;
        let child = request.creation.child_id;
        request.admission.priority = TurnPriority::Interactive;
        request.admission.execution.interaction_route = Some(route_to(parent));
        let spawned = Box::pin(spawn(&state, ClientId::new(), request.clone())).await;
        spawned.validate().unwrap();
        assert!(spawned.failure.is_none(), "{:?}", spawned.failure);
        assert!(matches!(
            spawned.admission,
            Some(TurnAdmission::Accepted(_) | TurnAdmission::Deferred(_))
        ));
        let retained = retained_spawn(&state, child).await.unwrap().unwrap();
        assert!(retained_parent_route(&retained, parent));

        // Later turns of that child (workflow resumes) may route to the creation parent...
        crate::validate_interaction_route(&state, child, &routed(parent))
            .await
            .unwrap();
        // ...and nowhere else, even another existing session.
        let stranger = state
            .sessions
            .create_session(None, std::env::current_dir().unwrap())
            .await
            .unwrap()
            .id;
        assert!(
            crate::validate_interaction_route(&state, child, &routed(stranger))
                .await
                .is_err()
        );
        // The parent cannot route its own interactions back into the child's view.
        assert!(
            crate::validate_interaction_route(&state, parent, &routed(child))
                .await
                .is_err()
        );

        // A canonical child spawned without the route has no association: being a child is not
        // enough, and a later caller claim cannot add one.
        let mut plain = request.clone();
        plain.creation.child_id = SessionId::new();
        plain.admission.execution.interaction_route = None;
        let plain_spawn = Box::pin(spawn(&state, ClientId::new(), plain.clone())).await;
        assert!(plain_spawn.failure.is_none(), "{:?}", plain_spawn.failure);
        assert!(
            crate::validate_interaction_route(&state, plain.creation.child_id, &routed(parent))
                .await
                .is_err()
        );
        // A session created as a child without a composed spawn has no retained request.
        let created = state
            .sessions
            .create_child_session(SessionChildCreateRequest {
                child_id: SessionId::new(),
                parent_id: parent,
                name: None,
                working_directory: std::env::current_dir().unwrap(),
            })
            .await
            .unwrap()
            .id;
        assert!(
            crate::validate_interaction_route(&state, created, &routed(parent))
                .await
                .is_err()
        );
        // Unrelated top-level sessions cannot claim the parent either.
        assert!(
            crate::validate_interaction_route(&state, stranger, &routed(parent))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_spawn_route_to_another_session_or_an_unknown_version_creates_nothing() {
        let (_root, state, mut request) = fixture().await;
        let stranger = state
            .sessions
            .create_session(None, std::env::current_dir().unwrap())
            .await
            .unwrap()
            .id;
        request.admission.execution.interaction_route = Some(route_to(stranger));
        let result = Box::pin(spawn(&state, ClientId::new(), request.clone())).await;
        let failure = result.failure.unwrap();
        assert_eq!(failure.stage, SessionSpawnStage::Preparation);
        assert_eq!(failure.code, "session_spawn_interaction_route_invalid");
        let mut future = route_to(request.creation.parent_id);
        future.version = 2;
        request.admission.execution.interaction_route = Some(future);
        let result = Box::pin(spawn(&state, ClientId::new(), request.clone())).await;
        assert_eq!(
            result.failure.unwrap().code,
            "session_spawn_interaction_route_invalid"
        );
        assert!(
            state
                .sessions
                .session_summary_non_owning(request.creation.child_id)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn unsupported_request_and_unregistered_worktree_have_no_creation_effect() {
        let (_root, state, mut request) = fixture().await;
        request.version = 999;
        let result = Box::pin(spawn(&state, ClientId::new(), request.clone())).await;
        result.validate().unwrap();
        assert_eq!(
            result.failure.unwrap().stage,
            SessionSpawnStage::Preparation
        );
        assert!(
            state
                .sessions
                .session_summary_non_owning(request.creation.child_id)
                .await
                .is_err()
        );
        request.version = 1;
        request.worktree_directory = Some(request.creation.working_directory.join("unregistered"));
        let result = Box::pin(spawn(&state, ClientId::new(), request.clone())).await;
        result.validate().unwrap();
        assert_eq!(
            result.failure.unwrap().stage,
            SessionSpawnStage::Preparation
        );
        assert!(
            state
                .sessions
                .session_summary_non_owning(request.creation.child_id)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn initial_admission_is_canonical_and_identical_retry_preserves_receipt() {
        let (_root, state, mut request) = fixture().await;
        request.admission.priority = TurnPriority::Interactive;
        let first = Box::pin(spawn(&state, ClientId::new(), request.clone())).await;
        first.validate().unwrap();
        let receipt = match first.admission.as_ref().unwrap() {
            TurnAdmission::Accepted(receipt)
            | TurnAdmission::Existing(receipt)
            | TurnAdmission::Deferred(receipt) => receipt.clone(),
            admission => panic!("expected canonical admission receipt, got {admission:?}"),
        };
        let retry = Box::pin(spawn(&state, ClientId::new(), request.clone())).await;
        retry.validate().unwrap();
        assert!(
            matches!(retry.admission, Some(TurnAdmission::Existing(ref existing) | TurnAdmission::Deferred(ref existing)) if existing == &receipt)
        );
        let retained = state
            .sessions
            .turn_receipt(
                request.creation.child_id,
                "bcode.session.spawn",
                &request.creation.child_id.to_string(),
            )
            .await
            .unwrap();
        assert_eq!(retained, Some(receipt));
    }

    #[tokio::test]
    async fn malformed_client_config_fails_closed_before_creation() {
        let (_root, state, request) = fixture().await;
        let client_id = ClientId::new();
        state
            .set_client_runtime_context(
                client_id,
                Some(crate::ClientRuntimeContext {
                    effective_config_toml: Some(Box::new(String::from("[invalid"))),
                    ..Default::default()
                }),
            )
            .await;
        let failure = session_spawn_runtime_context(&state, client_id, &request)
            .await
            .unwrap_err();
        assert_eq!(failure.code, "session_spawn_selection_unavailable");
        let result = Box::pin(spawn(&state, client_id, request.clone())).await;
        assert_eq!(
            result.failure.unwrap().stage,
            SessionSpawnStage::Preparation
        );
        assert!(
            state
                .sessions
                .session_summary_non_owning(request.creation.child_id)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn managed_default_child_never_materializes_an_unrelated_provider() {
        let (_root, state, request) = fixture().await;
        let client_id = ClientId::new();
        let mut config = state.startup_config.clone();
        config.execution.default_selection = Some(bcode_config::ExecutionPreference {
            model_id: "native-advertised-key".into(),
            route: bcode_model::execution::ExecutionRoute::ManagedHarness {
                instance_id: "configured".into(),
                plugin_id: "native".into(),
            },
            account_reference: Some("native-account".into()),
        });
        state
            .set_client_runtime_context(
                client_id,
                Some(crate::ClientRuntimeContext {
                    effective_config_toml: Some(Box::new(
                        bcode_config::encode_effective_config(&config).unwrap(),
                    )),
                    ..Default::default()
                }),
            )
            .await;
        let result = Box::pin(spawn(&state, client_id, request.clone())).await;
        assert_eq!(
            result.failure.unwrap().stage,
            SessionSpawnStage::Preparation
        );
        assert!(
            state
                .sessions
                .session_summary_non_owning(request.creation.child_id)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn inherited_account_is_checked_before_creating_a_child() {
        let (_root, state, request) = fixture().await;
        let client = ClientId::new();
        let mut runtime = crate::ClientRuntimeContext {
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&state.startup_config).unwrap(),
            )),
            selected_provider_plugin_id: Some("bcode.fake-provider".into()),
            selected_model_id: Some("fake-echo".into()),
            ..Default::default()
        };
        runtime.provider_context.account_reference = Some("not-owned".into());
        state
            .set_client_runtime_context(client, Some(runtime))
            .await;
        let result = Box::pin(spawn(&state, client, request.clone())).await;
        assert_eq!(
            result.failure.unwrap().stage,
            SessionSpawnStage::Preparation
        );
        assert!(
            state
                .sessions
                .session_summary_non_owning(request.creation.child_id)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn unavailable_explicit_auth_fails_before_creation() {
        let (_root, state, mut request) = fixture().await;
        request.auth_profile = Some("missing-profile".into());
        let result = Box::pin(spawn(&state, ClientId::new(), request.clone())).await;
        result.validate().unwrap();
        assert_eq!(
            result.failure.unwrap().stage,
            SessionSpawnStage::Preparation
        );
        assert!(
            state
                .sessions
                .session_summary_non_owning(request.creation.child_id)
                .await
                .is_err()
        );
    }
}
