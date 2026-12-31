//! Transport-neutral application operations for session lifecycle behavior.

#[cfg(test)]
mod child_activity_tests;

#[cfg(all(test, unix))]
mod storage_access_tests;

use super::{ServerState, session_catalog::SessionCatalogSnapshot};

/// Access the canonical working document with confined storage and retained runtime ownership.
///
/// # Errors
/// Returns a normalized failure for ownership conflicts, invalid contracts or unsafe storage.
pub async fn working_document(
    state: &ServerState,
    request: bcode_session_models::SessionWorkingDocumentRequest,
) -> Result<
    Option<bcode_session_models::SessionWorkingDocument>,
    bcode_session_models::application::SessionApplicationFailure,
> {
    require_selected_location(state, request.session_id).await?;
    let ownership = state
        .sessions
        .acquire_session_ownership(
            request.session_id,
            bcode_session::SessionOwnershipKind::RuntimeWork,
        )
        .await
        .map_err(
            |_| bcode_session_models::application::SessionApplicationFailure {
                code: "working_document_unavailable".to_owned(),
                message: "working document ownership is unavailable".to_owned(),
            },
        )?;
    let root = state.sessions.session_store_root().ok_or_else(|| {
        bcode_session_models::application::SessionApplicationFailure {
            code: "working_document_unavailable".to_owned(),
            message: "working document storage is unavailable".to_owned(),
        }
    })?;
    let result = tokio::task::spawn_blocking(move || {
        let _ownership = ownership;
        bcode_session::working_document::access(&root, &request)
    })
    .await;
    match result {
        Ok(Ok(document)) => Ok(document),
        _ => Err(bcode_session_models::application::SessionApplicationFailure { code: "working_document_unavailable".to_owned(), message: "working document unavailable: check ownership, contract version, size and confined storage".to_owned() }),
    }
}

use bcode_session_models::SessionCatalogStatus;
use bcode_session_models::{SessionActivityState, SessionSummary};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// Recover abandoned work and reserve the caller's namespace before domain attachment.
///
/// The caller must reject ambiguous session locations first. The returned timestamp marks
/// namespace activation after recovery, preserving adapter timing measurements.
/// A successful reservation must subsequently be completed or cancelled by the attach lifecycle.
pub async fn prepare_attachment(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    client_id: bcode_session_models::ClientId,
) -> (std::time::Instant, Result<(), String>) {
    super::recover_abandoned_session_runtime_work_best_effort(state, session_id).await;
    let started_at = std::time::Instant::now();
    let namespace = state.client_session_namespace(client_id).await;
    let result = state
        .try_activate_session_namespace(session_id, namespace)
        .await;
    (started_at, result)
}

/// Attach bounded recent history after the caller has reserved the session namespace.
///
/// # Errors
/// Returns the domain attachment error; the caller retains failure cleanup and response ordering.
pub async fn attach_recent(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    client_id: bcode_session_models::ClientId,
    limit: usize,
) -> Result<bcode_session::SessionAttachment, bcode_session::SessionError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await?;
    let attachment = state
        .sessions
        .attach_session_recent(session_id, client_id, limit)
        .await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let attachment = super::storage_read_admission::RegisteredStorageRead::finish_failed(
        &mut admission,
        attachment,
    )
    .await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let attachment = attachment?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    state.complete_session_namespace_attach(session_id).await;
    Ok(attachment)
}

/// Attach a bounded projection window after the caller has reserved the session namespace.
///
/// # Errors
/// Returns the domain attachment error; the caller retains failure cleanup and response ordering.
pub async fn attach_projection_window(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    client_id: bcode_session_models::ClientId,
    request: bcode_session_models::ProjectionWindowRequest,
) -> Result<bcode_session::SessionProjectionWindowAttachment, bcode_session::SessionError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await?;
    let attachment = state
        .sessions
        .attach_session_projection_window(session_id, client_id, request)
        .await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let attachment = super::storage_read_admission::RegisteredStorageRead::finish_failed(
        &mut admission,
        attachment,
    )
    .await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let attachment = attachment?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    state.complete_session_namespace_attach(session_id).await;
    Ok(attachment)
}

/// Failure to prepare a full session attachment.
pub enum AttachError {
    /// Another active namespace owns the session.
    Namespace(String),
    /// Domain attachment failed; the caller must cancel the pending namespace attach.
    Session(bcode_session::SessionError),
}

/// Prepare a full attachment without registering a transport or writing a response.
///
/// The caller must reject ambiguous session locations before invoking this operation.
/// On session failure, retain existing response-before-namespace-cleanup ordering.
///
/// # Errors
/// Returns a namespace conflict or a domain attachment failure.
pub async fn attach(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    client_id: bcode_session_models::ClientId,
) -> Result<bcode_session::SessionAttachment, AttachError> {
    prepare_attachment(state, session_id, client_id)
        .await
        .1
        .map_err(AttachError::Namespace)?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await
            .map_err(AttachError::Session)?;
    let attachment = state.sessions.attach_session(session_id, client_id).await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let attachment = super::storage_read_admission::RegisteredStorageRead::finish_failed(
        &mut admission,
        attachment,
    )
    .await
    .map_err(AttachError::Session)?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let attachment = attachment.map_err(AttachError::Session)?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    state.complete_session_namespace_attach(session_id).await;
    Ok(attachment)
}

/// Failure to prepare a session for opening.
pub enum PrepareOpenError {
    /// Historical writer cannot be upgraded by the migration coordinator.
    Incompatible(String),
    /// Current-format session preparation failed.
    Session(bcode_session::SessionError),
}

/// Prepare a session, delegating historical upgrade policy to the migration coordinator.
///
/// # Errors
/// Returns an incompatible-writer error when no supported migration plan exists,
/// or the current session preparation error. Running upgrades report through their snapshot.
pub async fn prepare_open(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
) -> Result<bcode_session_models::SessionOpenOperationSnapshot, PrepareOpenError> {
    let source_writer_epoch = match state.sessions.session_health(session_id).await {
        bcode_session::SessionHealth::Migratable { source, .. }
        | bcode_session::SessionHealth::BlockedOwner { source, .. }
        | bcode_session::SessionHealth::WriterIncompatible {
            actual: Some(source),
            ..
        } => u32::try_from(source).ok(),
        _ => None,
    };
    let source_writer_epoch = super::current_writer_with_released_historical_events(
        state,
        session_id,
        source_writer_epoch,
    )
    .await;
    if let Some(source_writer_epoch) = source_writer_epoch {
        state
            .session_migrations
            .plan(source_writer_epoch)
            .map_err(|error| PrepareOpenError::Incompatible(error.to_string()))?;
        let initial = super::migrating_session_open_snapshot(session_id, source_writer_epoch);
        let sessions = state.sessions.clone();
        let operation = state
            .session_migrations
            .operations()
            .start_or_join(initial, move |operation| async move {
                let reporter =
                    bcode_session_migration::SessionMigrationProgressReporter::new(operation);
                let result = async {
                    let root = sessions
                        .session_store_root()
                        .ok_or(bcode_session::SessionError::NotFound(session_id))?;
                    let lease_owner = sessions
                        .session_lease_owner()
                        .ok_or(bcode_session::SessionError::NotFound(session_id))?;
                    let lease = super::session_migration_execution::migrate_owned_session_storage(
                        session_id,
                        &root,
                        u64::from(source_writer_epoch),
                        &reporter,
                        &bcode_metrics::MetricsRegistry::disabled(),
                        &lease_owner,
                    )
                    .await?;
                    sessions.adopt_session_lease(session_id, lease).await?;
                    sessions.load_current_session(session_id).await
                }
                .await;
                match result {
                    Ok(()) => bcode_session_models::SessionOpenTerminalOutcome::Ready,
                    Err(error) => super::session_migration_failure_outcome(&error),
                }
            })
            .await;
        return Ok(operation.snapshot());
    }
    state
        .sessions
        .prepare_session_open(session_id)
        .await
        .map_err(PrepareOpenError::Session)
}

/// Reprice an explicit session cost range using a validated catalog snapshot.
///
/// Callers must resolve session-location ambiguity before invoking this mutation.
///
/// # Errors
/// Returns a public diagnostic for invalid ranges/catalogs, unsupported or oversized
/// snapshots, serialization failures, or unavailable ownership/projections.
pub async fn reprice(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    range: bcode_session_models::SessionCostRange,
    catalog: bcode_model_catalog_models::CatalogDocument,
) -> Result<bcode_session_models::SessionRepriceReport, String> {
    use sha2::Digest as _;
    range.validate()?;
    bcode_model_catalog::validate_catalog(&catalog)
        .map_err(|error| error.public_message().to_owned())?;
    if catalog.schema_version != bcode_model_catalog_models::SCHEMA_VERSION {
        return Err("unsupported catalog snapshot schema".to_owned());
    }
    let bytes = serde_json::to_vec(&catalog).map_err(|_| "invalid catalog snapshot")?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err("catalog snapshot exceeds 16 MiB".to_owned());
    }
    let revision = catalog.catalog_revision.clone();
    let digest = hex::encode(sha2::Sha256::digest(&bytes));
    let catalog = Arc::new(bcode_model_catalog::ModelCatalog::new(catalog));
    let plugins = state.plugins.clone();
    let (count, summary) = state
        .sessions
        .renormalize_usage(
            session_id,
            range,
            Arc::new(move |source| {
                let plugins = plugins.clone();
                let catalog = Arc::clone(&catalog);
                Box::pin(async move {
                    let mut facts = source.usage;
                    if let Some(original) = source.original {
                        let provider = facts
                            .request
                            .as_ref()
                            .ok_or("missing provider attribution")?
                            .provider_plugin_id
                            .clone();
                        if provider != original.provider_id {
                            return Err("original usage provider mismatch".into());
                        }
                        let rejected = || {
                            "provider usage normalizer unavailable or rejected evidence".to_owned()
                        };
                        let request = bcode_plugin::endpoint_service_request::<
                            bcode_model::contract::client::NormalizeUsageEndpoint,
                        >(&bcode_model::contract::client::NormalizeUsageRequest {
                            original,
                        })
                        .map_err(|_| rejected())?;
                        let response = plugins
                            .invoke_service_scoped_with_timeout(
                                &provider,
                                request.interface_id,
                                request.operation,
                                request.payload,
                                // Offline decoding must not acquire/reenter the session actor
                                // that is coordinating this explicit maintenance operation.
                                super::PluginInvocationScope::Global,
                                std::time::Duration::from_secs(5),
                            )
                            .await
                            .map_err(|_| rejected())?;
                        let normalized = bcode_plugin::decode_endpoint_service_response::<
                            bcode_model::contract::client::NormalizeUsageEndpoint,
                        >(&response)
                        .map_err(|_| rejected())?;
                        super::replace_normalized_usage(&mut facts, &normalized);
                    }
                    let cost = bcode_model_catalog::price_session_usage(&catalog, &facts);
                    Ok(bcode_session_models::SessionUsageValuation { usage: facts, cost })
                })
            }),
        )
        .await
        .map_err(|_| {
            "session repricing failed; check session ownership, projection readiness, original capture completeness, and provider normalize_usage availability"
                .to_owned()
        })?;
    Ok(bcode_session_models::SessionRepriceReport {
        session_id,
        range,
        repriced_requests: count,
        catalog_revision: revision,
        catalog_digest: digest,
        summary,
    })
}

/// Failure during explicit turn admission or queue dispatch.
pub enum SubmitTurnError {
    /// Ownership acquisition or durable admission failed.
    Admission(bcode_session::SessionError),
    /// An accepted turn could not be dispatched.
    Dispatch(super::ServerError),
}

/// Admit and enqueue an interactive turn under the canonical session admission lock.
///
/// The operation acquires its own admission lock. The caller retains the ownership slot until
/// operation settlement (legacy adapters may retain it through response delivery). Accepted
/// work takes ownership from the slot when queued. Namespace fencing and interactive-priority
/// selection must precede this operation.
///
/// # Errors
/// Returns admission errors for ownership or durable admission failures, and dispatch errors
/// for a queue failure. Dispatch failure does not roll back admission.
pub async fn submit_turn(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    client_id: bcode_session_models::ClientId,
    text: String,
    admission: bcode_session_models::TurnAdmissionMetadata,
    ownership: &mut Option<bcode_session::SessionOwnershipGuard>,
) -> Result<bcode_session_models::TurnAdmission, SubmitTurnError> {
    let mut admission = admission;
    // A recipe stands in for the runtime context of the client the caller acts for. It is
    // resolved again for every turn, so it survives daemon restarts, and is never persisted.
    let runtime_context = if let Some(recipe) = admission.execution_recipe.take() {
        let working_directory = state
            .sessions
            .session_working_directory(session_id)
            .await
            .map_err(SubmitTurnError::Admission)?;
        Some(
            super::execution_recipe_runtime_context(
                &recipe,
                &working_directory,
                &state.startup_config.config_recovery,
            )
            .map_err(SubmitTurnError::Admission)?,
        )
    } else {
        state.client_runtime_context(client_id).await
    };
    Box::pin(submit_turn_with_runtime_context(
        state,
        session_id,
        client_id,
        text,
        admission,
        ownership,
        runtime_context,
    ))
    .await
}

/// Admit a turn with an already verified, request-scoped runtime context.
///
/// This host-only context never replaces the caller's shared context. Admission ownership,
/// exact retries and durable receipts use the same canonical path as ordinary submission.
/// # Errors
/// Returns canonical admission or dispatch failures; dispatch failure does not undo admission.
#[allow(clippy::too_many_arguments)]
pub async fn submit_turn_with_runtime_context(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    client_id: bcode_session_models::ClientId,
    text: String,
    admission: bcode_session_models::TurnAdmissionMetadata,
    ownership: &mut Option<bcode_session::SessionOwnershipGuard>,
    runtime_context: Option<super::ClientRuntimeContext>,
) -> Result<bcode_session_models::TurnAdmission, SubmitTurnError> {
    let mut admission = admission;
    // Public callers cannot supply host-associated activity display metadata.
    admission.activity = None;
    // The runtime context is already chosen; a recipe never reaches durable admission.
    admission.execution_recipe = None;
    *ownership = Some(
        state
            .sessions
            .acquire_session_ownership(
                session_id,
                bcode_session::SessionOwnershipKind::QueuedCommand,
            )
            .await
            .map_err(SubmitTurnError::Admission)?,
    );
    // A turn an earlier daemon left unfinished holds the queue, and nobody may ever attach to
    // this session to have it settled; its new input would wait forever. Does nothing while a
    // turn is live.
    super::recover_abandoned_session_runtime_work_best_effort(state, session_id).await;
    let admission_lock = super::turn_admission_lock(state, session_id).await;
    let admission_guard = admission_lock.lock().await;
    let (admission, user_event) = Box::pin(super::admit_turn_inner(
        state,
        session_id,
        client_id,
        text,
        admission,
        runtime_context.clone(),
    ))
    .await
    .map_err(SubmitTurnError::Admission)?;
    let user_event = match &admission {
        bcode_session_models::TurnAdmission::Existing(receipt)
        | bcode_session_models::TurnAdmission::Deferred(receipt) => {
            super::pending_turn_acceptance_event(state, session_id, receipt)
                .await
                .map_err(SubmitTurnError::Admission)?
        }
        _ => user_event,
    };
    drop(admission_guard);
    if let Some(user_event) = user_event {
        super::enqueue_followup_command(
            state,
            session_id,
            super::FollowupCommand::ExecuteTurn {
                client_id,
                runtime_context,
                user_event: Box::new(user_event),
                queued_steering: None,
                cancel_state: None,
                completion: None,
                recovering: false,
                ownership: ownership.take().expect("acquired turn ownership"),
            },
        )
        .await
        .map_err(SubmitTurnError::Dispatch)?;
    }
    Ok(admission)
}

/// Failure to prepare or enqueue a skill invocation.
pub enum InvokeSkillError {
    /// Skill support is disabled for this session.
    Disabled,
    /// The requested skill is absent from the session registry.
    Unknown,
    /// Execution metadata is invalid.
    Invalid(bcode_session::SessionError),
    /// Queue admission failed.
    Admission(super::ServerError),
}

/// Durably accept a skill invocation into the session's queue without writing a transport
/// response.
///
/// # Errors
/// Returns an error for disabled or unknown skills, invalid execution metadata, or queue
/// admission failure.
#[allow(clippy::too_many_arguments)]
pub async fn invoke_skill(
    state: &Arc<ServerState>,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
    skill_id: bcode_skill_models::SkillId,
    arguments: String,
    display_text: String,
    execution: bcode_session_models::TurnExecutionOptions,
) -> Result<super::MessageQueueStatus, InvokeSkillError> {
    let runtime_context = state.client_runtime_context(client_id).await;
    super::checked_admission_config(state, session_id, runtime_context.as_ref())
        .await
        .map_err(InvokeSkillError::Invalid)?;
    state
        .set_session_config_from_runtime_context(session_id, runtime_context.as_ref())
        .await;
    let registry = state
        .session_skills(session_id)
        .await
        .ok_or(InvokeSkillError::Disabled)?;
    let summary = registry
        .summary(&skill_id)
        .cloned()
        .ok_or(InvokeSkillError::Unknown)?;
    (bcode_session_models::TurnAdmissionMetadata {
        execution: execution.clone(),
        ..bcode_session_models::TurnAdmissionMetadata::default()
    })
    .validate()
    .map_err(|error| InvokeSkillError::Invalid(error.into()))?;
    super::work_submissions::enqueue(
        state,
        session_id,
        client_id,
        runtime_context,
        display_text,
        bcode_session_models::SubmissionWork::Skill {
            skill_id,
            arguments,
            source: Some(summary.source),
        },
        execution,
        None,
    )
    .await
    .map_err(InvokeSkillError::Admission)
}

/// Return the coherent bounded session catalog for one working directory.
///
/// Available results are returned while other sources load; catalog subscribers receive
/// completion updates. Empty initial snapshots wait for a catalog revision, allowing
/// useful pages to return before full discovery. Discovery remains best-effort and non-mutating.
pub async fn list(
    state: &Arc<ServerState>,
    working_directory: &Path,
) -> Result<SessionCatalogSnapshot, bcode_session::SessionStoreError> {
    let mut revisions = state.session_catalog.subscribe();
    loop {
        revisions.borrow_and_update();
        let snapshot = state
            .session_catalog
            .snapshot(state, working_directory)
            .await;
        if !snapshot.sessions.is_empty()
            || !matches!(snapshot.status, SessionCatalogStatus::Loading)
        {
            return Ok(snapshot);
        }
        revisions.changed().await.map_err(|_| {
            bcode_session::SessionStoreError::CatalogLoad("catalog subscription closed".to_owned())
        })?;
    }
}

/// Refresh selected session catalog sources without transport framing.
///
/// Refresh remains an explicit application operation; it does not run during ordinary bounded
/// catalog reads.
pub async fn refresh(
    state: &Arc<ServerState>,
    working_directory: &Path,
    sources: Option<&[String]>,
) -> SessionCatalogSnapshot {
    state
        .session_catalog
        .refresh(state, working_directory, sources)
        .await
}

/// The skills that a session offers, or without one, those for the client's configuration and
/// working directory. `None` when that configuration turns skills off.
///
/// A session that has no configuration yet, as after a restart of the daemon, takes that of the
/// client.
async fn offered_skills(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: Option<bcode_session_models::SessionId>,
) -> Result<Option<std::sync::Arc<bcode_skill::SkillRegistry>>, bcode_session::SessionError> {
    let context = state.client_runtime_context(client_id).await;
    if let Some(session_id) = session_id {
        state.sessions.session_working_directory(session_id).await?;
        let configured = state.session_configs.lock().await.contains_key(&session_id);
        // A client without a configuration must not keep a later one from giving its own.
        if !configured
            && context
                .as_ref()
                .is_some_and(|context| context.effective_config_toml.is_some())
        {
            state
                .set_session_config_from_runtime_context(session_id, context.as_ref())
                .await;
        }
        return Ok(state.session_skills(session_id).await);
    }
    let Some((context, working_directory)) = context.and_then(|mut context| {
        let working_directory = context.working_directory.take()?;
        Some((context, working_directory))
    }) else {
        return Ok(state.skills.clone().map(std::sync::Arc::new));
    };
    let config = context
        .effective_config_toml
        .and_then(|contents| bcode_config::decode_effective_config(&contents).ok())
        .unwrap_or_else(|| state.startup_config.clone());
    Ok(super::session_skills::discover(config, working_directory)
        .await
        .map(std::sync::Arc::new))
}

/// Return the skill inventory of a session, or without one, of the client, without transport
/// framing. Fails when the session cannot be read.
pub async fn list_skills(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: Option<bcode_session_models::SessionId>,
) -> Result<bcode_skill_models::SkillList, bcode_session::SessionError> {
    let registry = offered_skills(state, client_id, session_id).await?;
    Ok(registry.map_or_else(
        || bcode_skill_models::SkillList {
            skills: Vec::new(),
            diagnostics: Vec::new(),
        },
        |registry| registry.list(),
    ))
}

/// Application-level failure while describing a skill.
#[derive(Debug, thiserror::Error)]
pub enum DescribeSkillError {
    /// Skills are disabled for the session or client.
    #[error("skills are disabled")]
    Disabled,
    /// The skill registry could not describe the requested skill.
    #[error(transparent)]
    Registry(#[from] bcode_skill::SkillRegistryError),
    /// The session cannot be read.
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

/// Return the manifest of one of the skills that [`list_skills`] returns.
pub async fn describe_skill(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: Option<bcode_session_models::SessionId>,
    skill_id: &bcode_skill_models::SkillId,
) -> Result<bcode_skill_models::SkillManifest, DescribeSkillError> {
    let registry = offered_skills(state, client_id, session_id)
        .await?
        .ok_or(DescribeSkillError::Disabled)?;
    Ok(registry.describe(skill_id)?)
}

/// Return the available agent profiles for one client's effective configuration.
pub async fn list_agents(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
) -> Vec<bcode_agent_profile::AgentInfo> {
    let config = state
        .client_runtime_context(client_id)
        .await
        .and_then(|context| context.effective_config_toml)
        .and_then(|contents| bcode_config::decode_effective_config(&contents).ok());
    super::list_profiles(state, config.as_ref()).await
}

/// Return effective agent policy status without transport framing.
pub async fn agent_policy_status(state: &ServerState) -> bcode_agent_profile::PolicyStatusResponse {
    super::load_agent_policy_status(state)
        .await
        .unwrap_or_else(|| bcode_agent_profile::PolicyStatusResponse {
            source: "prompt profile provider not loaded".to_string(),
            using_default: true,
            build_enabled_tools: Vec::new(),
            plan_enabled_tools: Vec::new(),
            never_asking_agents: Vec::new(),
            diagnostics: vec!["prompt profile provider not loaded".to_string()],
        })
}

/// Return one session's normalized model status for a client's runtime context.
pub async fn model_status(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
) -> bcode_model::SessionModelStatus {
    let runtime_context = state.client_runtime_context(client_id).await;
    // Status describes the policy this client will use for its next turn, not the
    // cached policy of the last client that submitted a turn to this session.
    // Keep this read-only so inspecting a session cannot change another client's policy.
    let config = if let Some(config) = runtime_context
        .as_ref()
        .and_then(|context| context.effective_config_toml.as_deref())
        .and_then(|contents| bcode_config::decode_effective_config(contents).ok())
    {
        config
    } else {
        state.session_config(session_id).await
    };
    let selection = Box::pin(super::session_model_selection_with_runtime_context(
        state,
        session_id,
        runtime_context,
    ))
    .await;
    // Provider status resolution builds a large future; box it so this public
    // operation (and every caller awaiting it) stays small on the stack.
    let mut status = Box::pin(super::model_status_for_selection(
        state,
        selection,
        Some(session_id),
        &config,
    ))
    .await;
    status.model_skill_id = super::skill_models::governing_skill(state, session_id)
        .await
        .map(|skill_id| skill_id.to_string());
    status
}

/// Resolve the session's user-visible model inventory under the verified caller context.
///
/// # Errors
/// Returns a normalized failure when canonical provider resolution or inventory is unavailable.
pub async fn list_models_for_session(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
    provider_plugin_id: Option<String>,
) -> Result<
    bcode_model_catalog::application::ApplicationModelList,
    bcode_model_catalog::application::ModelApplicationFailure,
> {
    let runtime_context = state.client_runtime_context(client_id).await;
    let selection = super::session_model_selection_with_runtime_context(
        state,
        session_id,
        runtime_context.clone(),
    )
    .await;
    let provider = provider_plugin_id.or(selection.provider_plugin_id);
    let in_use =
        super::models_in_use(state, provider.as_deref(), runtime_context.as_ref(), None).await;
    let mut models = super::resolved_provider_models_view(
        state,
        provider.clone(),
        bcode_model::ModelListRequest {
            provider_context: selection.provider_context,
            selected_model_id: selection.model_id,
        },
        &in_use,
        bcode_model_catalog::ModelListView::UserVisible,
    )
    .await
    .map_err(
        |_| bcode_model_catalog::application::ModelApplicationFailure {
            code: "model_list_failed".to_owned(),
            message: "provider model list unavailable".to_owned(),
        },
    )?;
    if let Ok(rules) = bcode_config::effective_model_ignore_rules(
        provider.as_deref().unwrap_or("bcode.openai-compatible"),
    ) {
        super::model_ignores::apply_model_ignores(&mut models.models, &rules);
    }
    Ok(bcode_model_catalog::application::ApplicationModelList {
        provider_plugin_id: provider,
        models,
    })
}

/// Return normalized default model status for a client's runtime context.
pub async fn default_model_status(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
) -> bcode_model::SessionModelStatus {
    let runtime_context = state.client_runtime_context(client_id).await;
    let config = runtime_context
        .as_ref()
        .and_then(|context| context.effective_config_toml.as_deref())
        .and_then(|contents| bcode_config::decode_effective_config(contents).ok())
        .unwrap_or_else(|| state.startup_config.clone());
    let selection = super::default_model_selection_with_runtime_context(state, runtime_context);
    // Box the large provider status future so callers do not inline it.
    Box::pin(super::model_status_for_selection(
        state, selection, None, &config,
    ))
    .await
}

/// Public failure while listing models for a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListModelsError {
    /// The selected provider could not return a trustworthy model list.
    ProviderUnavailable,
}

impl ListModelsError {
    /// Stable public operation error code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::ProviderUnavailable => "model_list_failed",
        }
    }

    /// Secret-safe public operation error message.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::ProviderUnavailable => "model list is unavailable",
        }
    }
}

/// Return the user-visible model list for a client's selected provider.
pub async fn list_models(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    provider_plugin_id: Option<String>,
) -> Result<(Option<String>, bcode_model::ModelList), ListModelsError> {
    let runtime_context = state
        .client_runtime_contexts
        .try_lock()
        .ok()
        .and_then(|contexts| contexts.get(&client_id).cloned());
    let selected_provider_plugin_id = provider_plugin_id.or_else(|| {
        runtime_context
            .as_ref()
            .and_then(|context| context.selected_provider_plugin_id.clone())
    });
    let in_use = super::models_in_use(
        state,
        selected_provider_plugin_id.as_deref(),
        runtime_context.as_ref(),
        None,
    )
    .await;
    let mut models = super::resolved_provider_models_view(
        state,
        selected_provider_plugin_id.clone(),
        bcode_model::ModelListRequest {
            provider_context: runtime_context
                .map_or_else(bcode_model::ProviderRequestContext::default, |context| {
                    context.provider_context
                }),
            selected_model_id: None,
        },
        &in_use,
        bcode_model_catalog::ModelListView::UserVisible,
    )
    .await
    .map_err(|_| ListModelsError::ProviderUnavailable)?;
    let provider_for_ignores = selected_provider_plugin_id
        .as_deref()
        .unwrap_or("bcode.openai-compatible");
    if let Ok(rules) = bcode_config::effective_model_ignore_rules(provider_for_ignores) {
        super::model_ignores::apply_model_ignores(&mut models.models, &rules);
    }
    Ok((selected_provider_plugin_id, models))
}

/// Explicitly release all process ownership retained for one canonical session.
pub async fn release_ownership(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<bcode_ipc::SessionOwnershipReleaseOutcome, super::ServerError> {
    super::explicit_session_ownership_release_outcome(state, session_id).await
}

use bcode_session_models::ComposerDraftScope;

/// Persist a composer draft without transport framing.
pub async fn set_composer_draft(
    state: &ServerState,
    scope: ComposerDraftScope,
    text: String,
) -> Result<(), bcode_session::SessionError> {
    match scope {
        ComposerDraftScope::Session { session_id } => {
            state
                .sessions
                .set_session_composer_draft(session_id, text)
                .await?;
        }
        ComposerDraftScope::DraftSession {
            launch_working_directory,
        } => {
            state
                .sessions
                .set_draft_session_composer_draft(launch_working_directory, text)
                .await?;
        }
    }
    Ok(())
}

/// Return a persisted composer draft without transport framing.
pub async fn composer_draft(
    state: &ServerState,
    scope: ComposerDraftScope,
) -> Result<Option<String>, bcode_session::SessionError> {
    match scope {
        ComposerDraftScope::Session { session_id } => {
            state.sessions.session_composer_draft(session_id).await
        }
        ComposerDraftScope::DraftSession {
            launch_working_directory,
        } => {
            state
                .sessions
                .draft_session_composer_draft(launch_working_directory)
                .await
        }
    }
}

/// Return one session's bounded derivation snapshot.
pub async fn derivation_snapshot(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<bcode_session_models::SessionDerivationSourceSnapshot, bcode_session::SessionError> {
    state.sessions.session_derivation_snapshot(session_id).await
}

/// Return bounded derivation prompt candidates for one session.
pub async fn derivation_prompts(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    query: bcode_session_models::SessionDerivationPromptQuery,
) -> Result<bcode_session_models::SessionDerivationPromptPage, bcode_session::SessionError> {
    state
        .sessions
        .session_derivation_prompt_candidates(session_id, query)
        .await
}

/// Execute one retry-safe canonical session derivation.
pub async fn derive(
    state: &ServerState,
    request: bcode_session_models::SessionDerivationRequest,
) -> Result<bcode_session_models::SessionDerivationTerminalOutcome, bcode_session::SessionError> {
    state.sessions.derive_session(request).await
}

/// Return status for one canonical derivation operation.
pub async fn derivation_status(
    state: &ServerState,
    operation_id: bcode_session_models::SessionDerivationOperationId,
) -> Result<bcode_session_models::SessionDerivationOperationSnapshot, bcode_session::SessionError> {
    state.sessions.session_derivation_status(operation_id).await
}

/// Request cancellation of one canonical session-derivation operation.
pub async fn cancel_derivation(
    state: &ServerState,
    operation_id: bcode_session_models::SessionDerivationOperationId,
) -> bool {
    state.sessions.cancel_session_derivation(operation_id).await
}

/// Application-level failure while reading session history for one client.
#[derive(Debug, thiserror::Error)]
pub enum ReadHistoryError {
    /// The active session belongs to another artifact namespace.
    #[error("active session uses incompatible artifact namespace {0}")]
    IncompatibleActiveNamespace(String),
    /// Canonical bounded history read failed.
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

impl ReadHistoryError {
    /// Stable public operation error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::IncompatibleActiveNamespace(_) => "session_incompatible_active_client",
            Self::Session(_) => "session_unavailable",
        }
    }

    /// Secret-safe public operation error message.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        match self {
            Self::IncompatibleActiveNamespace(_) => {
                "session is active for an incompatible client; reconnect with a matching client or wait until the session is inactive"
            }
            Self::Session(_) => "session is unavailable",
        }
    }
}

/// Return complete canonical history for an explicit export/debug request.
///
/// This operation is intentionally separate from normal bounded history and inspection reads.
pub async fn complete_history(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
) -> Result<Vec<bcode_session_models::SessionEvent>, ReadHistoryError> {
    if let Some(namespace) = state
        .active_session_namespace_mismatch(session_id, client_id)
        .await
    {
        return Err(ReadHistoryError::IncompatibleActiveNamespace(namespace));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await?;
    let history = state.sessions.session_history(session_id).await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let history = super::storage_read_admission::RegisteredStorageRead::finish_failed(
        &mut admission,
        history,
    )
    .await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let history = history?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    Ok(history)
}

/// Return one bounded semantic session-inspection page without transport framing.
pub async fn inspect(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
    query: bcode_session_models::SessionInspectionQuery,
) -> Result<bcode_session_models::SessionInspectionPage, ReadHistoryError> {
    if let Some(namespace) = state
        .active_session_namespace_mismatch(session_id, client_id)
        .await
    {
        return Err(ReadHistoryError::IncompatibleActiveNamespace(namespace));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await?;
    let page = state
        .sessions
        .session_inspection_page(session_id, query)
        .await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let page =
        super::storage_read_admission::RegisteredStorageRead::finish_failed(&mut admission, page)
            .await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let page = page?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    Ok(page)
}

/// Read bounded, secret-safe compaction evidence without transport framing.
///
/// # Errors
/// Rejects incompatible active namespaces or unavailable canonical storage.
pub async fn inspect_compaction(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
    query: bcode_session_models::SessionCompactionInspectionQuery,
) -> Result<bcode_session_models::SessionCompactionInspectionPage, ReadHistoryError> {
    if let Some(namespace) = state
        .active_session_namespace_mismatch(session_id, client_id)
        .await
    {
        return Err(ReadHistoryError::IncompatibleActiveNamespace(namespace));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await?;
    let page = state
        .sessions
        .session_compaction_inspection_page(session_id, query)
        .await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let page =
        super::storage_read_admission::RegisteredStorageRead::finish_failed(&mut admission, page)
            .await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let page = page?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    Ok(page)
}

/// Read bounded source accounting without changing the reporting index.
/// # Errors
/// Rejects ambiguous locations, unavailable projections, and changed generations.
pub async fn session_usage(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    query: bcode_session_models::SessionUsageQuery,
) -> Result<bcode_session_models::SessionUsagePage, &'static str> {
    query.validate().map_err(|_| "invalid usage query")?;
    if !state
        .session_catalog
        .ambiguous_location_ids(session_id)
        .await
        .is_empty()
    {
        return Err("session storage location is ambiguous");
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await
            .map_err(|_| "usage storage read admission unavailable")?;
    let page = state.sessions.session_usage_page(session_id, query).await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let page =
        super::storage_read_admission::RegisteredStorageRead::finish_failed(&mut admission, page)
            .await;
    let page = page.map_err(|_| "usage projection unavailable or changed; restart query")?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    }
    Ok(page)
}

/// Explicitly collect one bounded usage projection page for reporting.
/// # Errors
/// Rejects ambiguous locations, partial collection ranges, unsafe reads, and changed generations.
pub async fn collect_usage(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    query: bcode_session_models::SessionUsageQuery,
) -> Result<bcode_session_models::SessionUsagePage, &'static str> {
    query
        .validate()
        .map_err(|_| "invalid usage collection query")?;
    if query.range.from_timestamp_ms != 0 || query.range.to_timestamp_ms != i64::MAX.cast_unsigned()
    {
        return Err("usage collection requires the complete request timestamp range");
    }
    if !state
        .session_catalog
        .ambiguous_location_ids(session_id)
        .await
        .is_empty()
    {
        state
            .usage_index
            .lock()
            .await
            .invalidate(session_id)
            .await
            .map_err(|_| "usage index revision exhausted")?;
        return Err("session storage location is ambiguous");
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await
            .map_err(|_| "usage storage read admission unavailable")?;
    let page = state
        .sessions
        .session_usage_page(session_id, query.clone())
        .await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let page =
        super::storage_read_admission::RegisteredStorageRead::finish_failed(&mut admission, page)
            .await;
    let mut page =
        page.map_err(|_| "usage projection unavailable or changed; restart collection")?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    }
    if query.after.is_none() {
        state
            .usage_index
            .lock()
            .await
            .prepare_collection()
            .await
            .map_err(|_| "usage index upgrade unavailable; maintenance required")?;
        let progress = state
            .usage_index
            .lock()
            .await
            .collection_progress(session_id, page.generation)
            .await
            .map_err(|_| "usage checkpoint unavailable")?;
        match progress {
            bcode_usage::index::CollectionProgress::Current => {
                // Collection acknowledgement: no contributions needed for an unchanged source.
                page.entries.clear();
                page.scanned = 0;
                page.next_after = None;
                return Ok(page);
            }
            bcode_usage::index::CollectionProgress::Continue(after) => {
                // Resume durable staging, rather than restarting or duplicating its first page.
                page.entries.clear();
                page.scanned = 0;
                page.next_after = Some(after);
                return Ok(page);
            }
            bcode_usage::index::CollectionProgress::Missing
            | bcode_usage::index::CollectionProgress::Changed => {}
        }
    }
    state
        .usage_index
        .lock()
        .await
        .collect(session_id, query.after.as_deref(), page.clone())
        .await
        .map_err(|_| "usage collection conflict; restart collection")?;
    Ok(page)
}

/// Measure one session's physical files without reading canonical history.
///
/// # Errors
///
/// Returns a secret-safe error when storage is unavailable, ambiguous, unsafe, or the budget is
/// invalid. Partial nested traversal is reported explicitly in the returned observation.
pub async fn storage_usage(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    entry_budget: u32,
) -> Result<bcode_session_models::SessionStorageUsage, &'static str> {
    if !state
        .session_catalog
        .ambiguous_location_ids(session_id)
        .await
        .is_empty()
    {
        return Err("session storage location is ambiguous");
    }
    if !(1..=bcode_session::storage_usage::MAX_STORAGE_MEASUREMENT_ENTRIES).contains(&entry_budget)
    {
        return Err("invalid storage measurement budget");
    }
    let root = state
        .sessions
        .session_store_root()
        .ok_or("persistent storage unavailable")?;
    // Validate and measure a bounded canonical prefix before external discovery can consume the
    // budget. A missing/unsafe canonical session must never look like a successful zero total.
    let prefix = tokio::task::spawn_blocking({
        let root = root.clone();
        move || bcode_session::storage_usage::measure_session_storage(&root, session_id, 1)
    })
    .await
    .map_err(|_| "storage validation task unavailable")?
    .map_err(|_| "canonical session storage unavailable")?;
    let discovery_budget = entry_budget.saturating_sub(prefix.visited_entries);
    let prefix_entries = prefix.visited_entries;
    let inventory = tokio::task::spawn_blocking({
        let root = root.clone();
        move || {
            bcode_session_migration::retained_migration_backups(
                &root,
                session_id,
                discovery_budget as usize,
            )
        }
    })
    .await
    .map_err(|_| "backup discovery task unavailable")?
    .map_err(|_| "retained backup discovery unavailable")?;
    let discovered = u32::try_from(inventory.inspected_entries)
        .map_err(|_| "backup discovery budget invalid")?;
    let remaining = discovery_budget.saturating_sub(discovered);
    let mut usage = if remaining == 0 {
        prefix
    } else {
        let paths = inventory
            .backups
            .into_iter()
            .map(|backup| backup.path)
            .collect::<Vec<_>>();
        tokio::task::spawn_blocking(move || {
            bcode_session::storage_usage::measure_session_storage_with_backups(
                &root, session_id, remaining, &paths,
            )
        })
        .await
        .map_err(|_| "storage measurement task unavailable")?
        .map_err(|_| "session storage measurement is unavailable or the entry budget is invalid")?
    };
    usage.visited_entries = usage
        .visited_entries
        .saturating_add(discovered)
        .saturating_add(if remaining == 0 { 0 } else { prefix_entries });
    usage.budget_exhausted |= remaining == 0;
    usage.backup_discovery_complete = Some(inventory.complete);
    usage.maintenance = Some(state.storage_worker.status(session_id));
    Ok(usage)
}

/// Return one bounded session history page without transport framing.
pub async fn history_page(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
    query: bcode_session_models::SessionHistoryQuery,
) -> Result<bcode_session_models::SessionHistoryPage, ReadHistoryError> {
    if let Some(namespace) = state
        .active_session_namespace_mismatch(session_id, client_id)
        .await
    {
        return Err(ReadHistoryError::IncompatibleActiveNamespace(namespace));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await?;
    let page = state.sessions.session_history_page(session_id, query).await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let page =
        super::storage_read_admission::RegisteredStorageRead::finish_failed(&mut admission, page)
            .await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let page = page?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    Ok(page)
}

/// Return one non-mutating bounded projection-selected history page through the session owner.
pub async fn projection_history_page(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
    request: bcode_session_models::ProjectionWindowRequest,
) -> Result<bcode_session_models::ProjectionHistoryPage, ReadHistoryError> {
    if let Some(namespace) = state
        .active_session_namespace_mismatch(session_id, client_id)
        .await
    {
        return Err(ReadHistoryError::IncompatibleActiveNamespace(namespace));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await?;
    let page = state
        .sessions
        .session_projection_history_page(session_id, request)
        .await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let page =
        super::storage_read_admission::RegisteredStorageRead::finish_failed(&mut admission, page)
            .await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let page = page?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    Ok(page)
}

/// Return one bounded history window around a sequence without transport framing.
pub async fn history_around(
    state: &ServerState,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
    query: bcode_session_models::SessionHistoryAroundQuery,
) -> Result<bcode_session_models::SessionHistoryWindow, ReadHistoryError> {
    if let Some(namespace) = state
        .active_session_namespace_mismatch(session_id, client_id)
        .await
    {
        return Err(ReadHistoryError::IncompatibleActiveNamespace(namespace));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut admission =
        super::storage_read_admission::RegisteredStorageRead::for_session(state, session_id)
            .await?;
    let window = state
        .sessions
        .session_history_around(session_id, query)
        .await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let window =
        super::storage_read_admission::RegisteredStorageRead::finish_failed(&mut admission, window)
            .await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let window = window?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(admission) = admission {
        admission.finish_history(state, session_id).await;
    } else {
        record_history_access(state, session_id).await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    record_history_access(state, session_id).await;
    Ok(window)
}

/// Track successful history consumption without making optional metadata a read prerequisite.
pub async fn record_history_access(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) {
    record_consumption(
        state,
        session_id,
        bcode_session::storage_access::StorageAccessKind::History,
    )
    .await;
}

/// Track application consumption even when scheduling is opted out, so re-enabling cannot use
/// timestamps that omit reads performed while disabled. Decoding and tracking are independent of
/// the scheduling toggle. A failure to record stops this daemon's automatic tiering.
pub async fn record_consumption(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    kind: bcode_session::storage_access::StorageAccessKind,
) {
    if state
        .sessions
        .record_storage_access(session_id, kind)
        .await
        .is_err()
    {
        state.fail_storage_tracking();
        // Optional tracking must not make otherwise healthy canonical reads unavailable. Automatic
        // tiering remains disabled until durable degraded-state/maintenance coordination exists.
        tracing::warn!(
            "session storage access tracking unavailable; automatic tiering remains disabled"
        );
    }
}

/// Whether the runtime is starting `turn_id`: its submission is the activated oldest one and
/// the runtime has active work, though the turn is not yet published as current.
///
/// Such a turn is live, not interrupted; its actor receives a cancellation once it runs.
async fn starting_turn(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    turn_id: &str,
) -> bool {
    let runtime = state
        .session_runtimes
        .lock()
        .await
        .get(&session_id)
        .cloned();
    let Some(runtime) = runtime else {
        return false;
    };
    if !runtime.phase.lock().await.has_active_work() {
        return false;
    }
    state
        .sessions
        .submission_queue_status(session_id)
        .await
        .ok()
        .and_then(|status| status.oldest)
        .is_some_and(|record| {
            matches!(
                record.status,
                bcode_session_models::SubmissionStatus::Activated { .. }
            ) && record.submission.target.turn_id().0 == turn_id
        })
}

/// Whether the session's runtime runs something or has it queued.
pub async fn has_scheduled_work(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> bool {
    let runtime = state
        .session_runtimes
        .lock()
        .await
        .get(&session_id)
        .cloned();
    let Some(runtime) = runtime else {
        return false;
    };
    runtime
        .queued_followups
        .load(std::sync::atomic::Ordering::Acquire)
        > 0
        || runtime.phase.lock().await.has_active_work()
        || runtime.current_turn.lock().await.is_some()
}

/// Whether `turn_id` runs in this daemon by now. A turn that was just handed to the runtime is given
/// a moment to begin.
async fn becomes_live(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    turn_id: &str,
) -> bool {
    for _ in 0..50 {
        let current = state.session_current_turn(session_id).await;
        if current.is_some_and(|turn| turn.turn_id == turn_id)
            || starting_turn(state, session_id, turn_id).await
        {
            return true;
        }
        if !super::turn_rounds::goes_on(state, session_id, turn_id)
            && !has_scheduled_work(state, session_id).await
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// Whether the session's runtime runs a turn or is about to.
async fn runs_a_turn(state: &ServerState, session_id: bcode_session_models::SessionId) -> bool {
    let runtime = state
        .session_runtimes
        .lock()
        .await
        .get(&session_id)
        .cloned();
    let Some(runtime) = runtime else {
        return false;
    };
    runtime.phase.lock().await.has_active_work() || runtime.current_turn.lock().await.is_some()
}

/// The turn of an earlier daemon that waits for the user or to go on, for a cancellation that names
/// none. `None` when the session runs a turn or no such turn waits.
///
/// # Errors
/// When several recovered questions wait, so that the turn has to be named.
pub async fn waiting_turn(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<Option<String>, super::ServerError> {
    let owners = state.recovered_interaction_owners.lock().await;
    let (first, ambiguous) = {
        let mut matching = owners
            .range((session_id, String::new())..)
            .take_while(|((session, _), _)| *session == session_id);
        let first = matching.next().map(|(_, owner)| owner.turn_id().to_owned());
        (first, matching.next().is_some())
    };
    drop(owners);
    if ambiguous {
        return Err(super::ServerError::OperationUnauthorized(
            "multiple recovered interactions require targeted cancellation".into(),
        ));
    }
    if first.is_some() {
        return Ok(first);
    }
    // A request restored for another turn must not draw the cancellation away from the turn that
    // runs.
    if runs_a_turn(state, session_id).await {
        return Ok(None);
    }
    if let Some(turn_id) = super::turn_rounds::kept_turn(state, session_id).await {
        return Ok(Some(turn_id));
    }
    Ok(super::restart_answers::turn_waiting_for_permission(state, session_id).await)
}

/// Cancel the turn that a daemon restart left behind and that nothing continues: it waits for an
/// answer, or nobody opened its session since. Returns whether there was one.
///
/// # Errors
/// Several turns wait for answers, or the turn could not be ended.
pub async fn cancel_turn_left_by_restart(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
) -> Result<bool, super::ServerError> {
    let left = match waiting_turn(state, session_id).await? {
        Some(turn_id) => Some(turn_id),
        None if runs_a_turn(state, session_id).await => None,
        None => super::submission_recovery::interrupted_turn(state, session_id).await?,
    };
    if left.is_none() {
        return Ok(false);
    }
    Box::pin(cancel_turn_for(state, session_id, false, None, left)).await
}

/// Request canonical turn cancellation through the queued command path.
///
/// A target that has not started yet is taken out of the queue; other queued input stays.
pub async fn cancel_turn(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    clear_queue: bool,
    client_id: bcode_session_models::ClientId,
    expected_turn_id: Option<String>,
) -> Result<bool, super::ServerError> {
    cancel_turn_for(
        state,
        session_id,
        clear_queue,
        Some(client_id),
        expected_turn_id,
    )
    .await
}

/// [`cancel_turn`], also when no client asks for it.
pub async fn cancel_turn_for(
    state: &Arc<ServerState>,
    session_id: bcode_session_models::SessionId,
    clear_queue: bool,
    requested_by: Option<bcode_session_models::ClientId>,
    expected_turn_id: Option<String>,
) -> Result<bool, super::ServerError> {
    let expected_turn_id = match expected_turn_id {
        Some(turn_id) => Some(turn_id),
        None => waiting_turn(state, session_id).await?,
    };
    // A verified live target is actor-owned. Do not run interrupted-work recovery
    // queries before routing its cancellation; those queries cannot settle live work.
    let live_target = if let Some(turn_id) = expected_turn_id.as_deref() {
        let runtime = state
            .session_runtimes
            .lock()
            .await
            .get(&session_id)
            .cloned();
        if let Some(runtime) = runtime {
            let current = runtime
                .current_turn
                .lock()
                .await
                .as_ref()
                .is_some_and(|turn| turn.turn_id == turn_id);
            current
                || state.running_work.targets(session_id, turn_id)
                || starting_turn(state, session_id, turn_id).await
        } else {
            false
        }
    } else {
        false
    };
    let question_cancelled = if !live_target && let Some(turn_id) = expected_turn_id.as_deref() {
        super::finish_recovered_interaction_cancellation(state, session_id, turn_id).await?
    } else {
        false
    };
    if !live_target && let Some(turn_id) = expected_turn_id.as_deref() {
        match Box::pin(super::submission_recovery::end_interrupted_turn(
            state, session_id, turn_id,
        ))
        .await
        {
            Ok(true) => return Ok(true),
            Ok(false) => {
                if Box::pin(super::submission_recovery::cancel_queued_turn(
                    state, session_id, turn_id,
                ))
                .await?
                    || Box::pin(super::restart_answers::cancel_waiting_turn(
                        state,
                        session_id,
                        turn_id,
                        question_cancelled,
                    ))
                    .await?
                {
                    return Ok(true);
                }
                // A recovery may just have handed the turn to the runtime.
                if super::turn_rounds::goes_on(state, session_id, turn_id)
                    && !becomes_live(state, session_id, turn_id).await
                    && super::turn_rounds::cancel_resumed(state, session_id, turn_id, requested_by)
                        .await
                {
                    return Ok(true);
                }
            }
            // Recovery refuses a turn that holds execution ownership. One that began
            // starting after the check above is live: its actor takes the cancellation.
            Err(_) if becomes_live(state, session_id, turn_id).await => {}
            Err(error) => return Err(error),
        }
    }
    super::enqueue_targeted_cancel_turn_command(
        state,
        session_id,
        clear_queue,
        requested_by,
        expected_turn_id,
    )
    .await
}

/// Application failure while appending a bounded presentation-only note.
#[derive(Debug, thiserror::Error)]
pub enum AppendPresentationNoteError {
    #[error("presentation note fields are empty or exceed their bounded limits")]
    Invalid,
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

/// Append one bounded plugin-owned presentation note to canonical history.
pub async fn append_presentation_note(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    source_id: String,
    note_id: String,
    text: String,
    format: bcode_command::CommandTextFormat,
) -> Result<(), AppendPresentationNoteError> {
    let invalid = source_id.trim().is_empty()
        || source_id.len() > super::MAX_PRESENTATION_NOTE_SOURCE_ID_BYTES
        || note_id.trim().is_empty()
        || note_id.len() > super::MAX_PRESENTATION_NOTE_ID_BYTES
        || text.trim().is_empty()
        || text.len() > super::MAX_PRESENTATION_NOTE_TEXT_BYTES;
    if invalid {
        return Err(AppendPresentationNoteError::Invalid);
    }
    let metadata = std::collections::BTreeMap::from([
        (
            "format".to_owned(),
            serde_json::Value::String(
                match format {
                    bcode_command::CommandTextFormat::PlainText => "plain_text",
                    bcode_command::CommandTextFormat::Markdown => "markdown",
                    bcode_command::CommandTextFormat::Json => "json",
                }
                .to_owned(),
            ),
        ),
        (
            "presentation_only".to_owned(),
            serde_json::Value::Bool(true),
        ),
    ]);
    let event = state
        .sessions
        .append_event(
            session_id,
            bcode_session_models::SessionEventKind::PluginStatusNote {
                plugin_id: source_id,
                note_id,
                text,
                metadata,
            },
        )
        .await?;
    super::publish_session_event(state, &event).await;
    Ok(())
}

/// Application result of one explicit context-compaction request.
pub enum CompactResult {
    Compacted(String),
    Noop(String),
}

/// Application failure while explicitly compacting session context.
#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    #[error("active session uses incompatible artifact namespace {0}")]
    IncompatibleActiveNamespace(String),
    #[error(transparent)]
    Compaction(#[from] super::CompactionError),
    #[error(transparent)]
    Server(#[from] super::ServerError),
}

/// Durably accept an explicit compaction into the session's queue without waiting for provider execution.
pub async fn compact(
    state: &Arc<ServerState>,
    client_id: bcode_session_models::ClientId,
    session_id: bcode_session_models::SessionId,
) -> Result<tokio::sync::oneshot::Receiver<Result<String, super::CompactionError>>, CompactError> {
    if let Some(namespace) = state
        .active_session_namespace_mismatch(session_id, client_id)
        .await
    {
        return Err(CompactError::IncompatibleActiveNamespace(namespace));
    }
    let (response, completion) = tokio::sync::oneshot::channel();
    super::work_submissions::enqueue(
        state,
        session_id,
        client_id,
        state.client_runtime_context(client_id).await,
        "/compact".to_owned(),
        bcode_session_models::SubmissionWork::Compaction,
        bcode_session_models::TurnExecutionOptions::default(),
        Some(response),
    )
    .await?;
    Ok(completion)
}

/// Enqueue an explicitly authorized replacement operation without resetting old allowances.
pub async fn restart_compaction(
    state: &Arc<ServerState>,
    client_id: bcode_session_models::ClientId,
    request: bcode_session_models::SessionCompactionRestartRequest,
) -> Result<tokio::sync::oneshot::Receiver<Result<String, super::CompactionError>>, CompactError> {
    request
        .validate()
        .map_err(super::CompactionError::Provider)?;
    let session_id = request.session_id;
    if let Some(namespace) = state
        .active_session_namespace_mismatch(session_id, client_id)
        .await
    {
        return Err(CompactError::IncompatibleActiveNamespace(namespace));
    }
    let selection = super::session_model_selection_with_runtime_context(
        state,
        session_id,
        state.client_runtime_context(client_id).await,
    )
    .await;
    Ok(super::enqueue_restart_session_compaction_command(
        state, session_id, client_id, selection, request,
    )
    .await?)
}

/// Await the terminal result of an accepted compaction.
pub async fn complete_compaction(
    completion: tokio::sync::oneshot::Receiver<Result<String, super::CompactionError>>,
) -> Result<CompactResult, CompactError> {
    compact_result(completion.await.map_err(super::ServerError::from)?)
}

/// What a finished compaction means to whoever asked for it.
///
/// # Errors
/// Returns the failure of a compaction that neither happened nor was unnecessary.
pub fn compact_result(
    result: Result<String, super::CompactionError>,
) -> Result<CompactResult, CompactError> {
    match result {
        Ok(message) => Ok(CompactResult::Compacted(message)),
        Err(super::CompactionError::PlanUnavailable(reason)) => {
            Ok(CompactResult::Noop(reason.to_string()))
        }
        Err(super::CompactionError::InsufficientProgress { message, .. }) => {
            Ok(CompactResult::Noop(message))
        }
        Err(error) => Err(CompactError::Compaction(error)),
    }
}

/// Application-level failure while creating a session.
#[derive(Debug, thiserror::Error)]
pub enum CreateSessionError {
    /// Canonical session working directories must be absolute.
    #[error("session working directory must be absolute")]
    WorkingDirectoryMustBeAbsolute,
    /// Canonical session creation failed.
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

impl CreateSessionError {
    /// Stable public operation error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::WorkingDirectoryMustBeAbsolute => "session_working_directory_must_be_absolute",
            Self::Session(error) if error.observation_category() == "database_locked" => {
                "session_database_locked"
            }
            Self::Session(bcode_session::SessionError::NotFound(_)) => "session_parent_not_found",
            Self::Session(bcode_session::SessionError::StorageMigrationRequired { .. }) => {
                "session_storage_migration_required"
            }
            Self::Session(bcode_session::SessionError::InvalidOrigin(_)) => {
                "session_origin_invalid"
            }
            Self::Session(_) => "session_create_failed",
        }
    }

    /// Secret-safe public operation error message.
    #[must_use]
    pub fn message(&self) -> &'static str {
        match self {
            Self::WorkingDirectoryMustBeAbsolute => "session working directory must be absolute",
            Self::Session(error) if error.observation_category() == "database_locked" => {
                "session database is locked; inspect the verified session owner and resident connection lifecycle; do not delete the WAL or substitute storage"
            }
            Self::Session(bcode_session::SessionError::NotFound(_)) => {
                "canonical parent session was not found in the selected state location"
            }
            Self::Session(bcode_session::SessionError::StorageMigrationRequired { .. }) => {
                "session storage requires explicit migration before child creation"
            }
            Self::Session(bcode_session::SessionError::InvalidOrigin(_)) => {
                "session origin is out of bounds: the app id must be 1-64 bytes of [a-z0-9._-], the display name at most 64 bytes, and the context at most 16 entries of 64-byte keys and 256-byte values"
            }
            Self::Session(_) => "session creation failed",
        }
    }
}

/// Application-level failure while activating a session skill.
#[derive(Debug, thiserror::Error)]
pub enum ActivateSkillError {
    /// Skills are disabled for this session.
    #[error("skills are disabled")]
    Disabled,
    /// The requested skill is unavailable.
    #[error("unknown skill: {0}")]
    Unknown(bcode_skill_models::SkillId),
    /// Skill model policy prevented activation.
    #[error("{message}")]
    ModelPolicy {
        /// Stable public error code.
        code: String,
        /// Secret-safe public message.
        message: String,
    },
    /// Canonical session mutation failed.
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

impl ActivateSkillError {
    /// Stable public operation error code.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Disabled => "skills_disabled",
            Self::Unknown(_) => "unknown_skill",
            Self::ModelPolicy { code, .. } => code,
            Self::Session(_) => "skill_activation_failed",
        }
    }

    /// Secret-safe public operation error message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Disabled => "skills are disabled",
            Self::Unknown(_) => "skill is unavailable",
            Self::ModelPolicy { message, .. } => message,
            Self::Session(_) => "skill activation failed",
        }
    }
}

/// Activate one session skill through canonical policy and event paths.
pub async fn activate_skill(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    skill_id: bcode_skill_models::SkillId,
) -> Result<(), ActivateSkillError> {
    let Some(registry) = state.session_skills(session_id).await else {
        return Err(ActivateSkillError::Disabled);
    };
    let Some(summary) = registry.summary(&skill_id).cloned() else {
        return Err(ActivateSkillError::Unknown(skill_id));
    };
    // In force from here on, so its model is not taken for one that a lost skill left behind.
    let under_way = state.skills_under_way.begin(session_id, &skill_id);
    Box::pin(super::apply_skill_model_policy(
        state, session_id, &skill_id,
    ))
    .await
    .map_err(|error| ActivateSkillError::ModelPolicy {
        code: error.code,
        message: error.message,
    })?;
    let event = state
        .sessions
        .append_event(
            session_id,
            bcode_session_models::SessionEventKind::SkillActivated {
                skill_id: skill_id.clone(),
                source: Some(summary.source),
                mode: bcode_skill_models::SkillActivationMode::Explicit,
                activated_at_ms: super::current_time_ms(),
            },
        )
        .await;
    let event = match event {
        Ok(event) => event,
        Err(error) => {
            super::skill_models::end_turn(state, session_id, &skill_id, under_way).await;
            return Err(error.into());
        }
    };
    drop(under_way);
    super::publish_session_event(state, &event).await;
    Ok(())
}

/// Return active skill contexts for one session without transport framing.
pub async fn active_skills(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<Vec<bcode_skill_models::SkillContextResponse>, bcode_session::SessionError> {
    super::active_skill_contexts(state, session_id).await
}

/// Deactivate one session skill and give the session back the model that applies without it.
pub async fn deactivate_skill(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    skill_id: bcode_skill_models::SkillId,
) -> Result<(), super::ServerError> {
    super::skill_models::deactivate(state, session_id, &skill_id).await
}

/// Persist provider-neutral session reasoning selections when they change.
pub async fn set_reasoning(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    effort: Option<String>,
    summary: Option<String>,
) -> Result<bool, bcode_session::SessionError> {
    let event = super::set_session_reasoning_if_changed(state, session_id, effort, summary).await?;
    let changed = event.is_some();
    if let Some(event) = event {
        super::publish_session_event(state, &event).await;
    }
    Ok(changed)
}

/// Application-level failure while selecting a session model.
#[derive(Debug, thiserror::Error)]
pub enum SetModelError {
    /// The selected account is unavailable or incompatible.
    #[error("{0}")]
    Account(String),
    /// The selected account cannot be used right now, but may be shortly without any change.
    #[error("{0}")]
    AccountBusy(String),
    /// An active skill requires retaining its model selection.
    #[error(
        "skill {skill} declares a required model; deactivate it before changing the session model"
    )]
    SkillRequiredModelActive {
        /// The active skill.
        skill: String,
        /// Whether the configuration disables it, which does not end it in this session.
        disabled: bool,
    },
    /// An active skill cannot be loaded, so whether it requires a model is unknown.
    #[error(
        "active skill {0} could not be loaded; restore it or deactivate it before changing the session model"
    )]
    ActiveSkillUnavailable(String),
    /// The selection names no provider and none can be resolved for it.
    #[error("no model provider could be resolved for this model; select a provider explicitly")]
    ProviderUnresolved,
    /// The selected external credential connection cannot be used with this model.
    #[error("{0}")]
    ExternalConnection(bcode_provider_auth_models::external::ExternalAuthError),
    /// Canonical session mutation failed.
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

/// Persist one explicit session model selection, optionally with an approved external
/// credential connection. The connection applies from the next turn, like the model.
#[cfg(test)]
pub async fn set_model(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    provider_plugin_id: Option<String>,
    model_id: String,
    external_auth_binding: Option<String>,
) -> Result<(), SetModelError> {
    let expected_revision = state.sessions.session_model_revision(session_id).await?;
    let config = state.session_config(session_id).await;
    set_model_checked(
        state,
        session_id,
        &config,
        ModelChange {
            provider_plugin_id,
            model_id,
            external_auth_binding,
            account_reference: None,
            expected_revision,
        },
    )
    .await
    .map(|_| ())
}

pub struct ModelChange {
    pub provider_plugin_id: Option<String>,
    pub model_id: String,
    pub external_auth_binding: Option<String>,
    pub account_reference: Option<String>,
    pub expected_revision: u64,
}

async fn check_model_override(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    config: &bcode_config::BcodeConfig,
) -> Result<(), SetModelError> {
    for skill in super::session_skills::active_skills(state, session_id).await? {
        if super::required_model_override_behavior(&config.skills.model_policy, &skill.id)
            != bcode_config::SkillRequiredModelOverride::Deny
        {
            continue;
        }
        match skill.definition {
            Err(error) => {
                tracing::warn!(%session_id, skill = %skill.id, %error, "active skill is unavailable");
                return Err(SetModelError::ActiveSkillUnavailable(skill.id.to_string()));
            }
            Ok(definition) if definition.manifest.model_policy.required.is_some() => {
                return Err(SetModelError::SkillRequiredModelActive {
                    skill: skill.id.to_string(),
                    disabled: skill.disabled,
                });
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

/// The concrete provider a model selection records.
///
/// An explicitly requested provider is kept. A selection that names none (a model-only change)
/// keeps the session's explicitly selected provider; otherwise the caller configuration's
/// default provider applies, then the daemon's only model provider. `None` when none of these
/// resolves.
async fn selection_provider(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    config: &bcode_config::BcodeConfig,
    requested: Option<String>,
) -> Option<String> {
    if let Some(provider) = requested.as_deref().and_then(super::provider_to_selection) {
        return Some(provider);
    }
    if let Ok(current) = state.sessions.current_runtime_selection(session_id).await
        && current.model_selection_source.is_sticky()
        && let Some(provider) = current
            .provider_plugin_id
            .as_deref()
            .and_then(super::provider_to_selection)
    {
        return Some(provider);
    }
    config
        .resolved_model_selection()
        .provider_plugin_id
        .or_else(|| super::model_provider_route(state, None).ok())
}

/// The reasoning remembered for an incoming provider/model pair in the session's persisted
/// state, or the daemon-wide selection when none is remembered.
async fn incoming_reasoning(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    provider: Option<&str>,
    model: Option<&str>,
) -> (Option<String>, Option<String>) {
    super::remembered_reasoning(state, session_id, provider, model)
        .await
        .map_or_else(
            || {
                (
                    state.selected_reasoning.effort.clone(),
                    state.selected_reasoning.summary.clone(),
                )
            },
            |remembered| (remembered.effort, remembered.summary),
        )
}

pub async fn set_model_checked(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    config: &bcode_config::BcodeConfig,
    change: ModelChange,
) -> Result<u64, SetModelError> {
    let ModelChange {
        provider_plugin_id,
        model_id,
        external_auth_binding,
        account_reference,
        expected_revision,
    } = change;
    check_model_override(state, session_id, config).await?;
    // The binding always names the concrete provider its turns run on, so turn verification,
    // restoration and binding refresh never have to re-resolve an automatic provider.
    let provider = selection_provider(state, session_id, config, provider_plugin_id)
        .await
        .ok_or(SetModelError::ProviderUnresolved)?;
    let selected_provider = Some(provider.clone());
    let selected_model = super::model_to_selection(&model_id);
    // Validate the connection before recording anything, so a rejected selection changes nothing.
    let connection_context = match (&external_auth_binding, &selected_provider, &selected_model) {
        (Some(binding), Some(provider), Some(model)) => Some(
            crate::external_auth::session_context(state, provider, model, binding)
                .await
                .map_err(SetModelError::ExternalConnection)?,
        ),
        (Some(_), _, _) => {
            return Err(SetModelError::ExternalConnection(
                bcode_provider_auth_models::external::ExternalAuthError::InvalidRequest,
            ));
        }
        (None, _, _) => None,
    };
    // Provider auth is provider-scoped: resolve the context for the provider the user picked
    // rather than inheriting whatever the daemon's default model profile authenticated against.
    let provider_context = match connection_context {
        Some(context) => context,
        None if account_reference.is_some() => crate::provider_accounts::preflight(
            state,
            config,
            selected_provider.as_deref(),
            &model_id,
            account_reference.as_deref().unwrap_or_default(),
        )
        .await
        .map_err(|error| {
            if error.transient {
                SetModelError::AccountBusy(error.message)
            } else {
                SetModelError::Account(error.message)
            }
        })?,
        // The same resolution a restored selection uses: the daemon's default provider keeps its
        // default context, and another provider resolves its configured profile.
        None => super::provider_context_for_selection(
            state,
            config,
            selected_provider.as_deref(),
            selected_model.as_deref(),
        ),
    };
    // The model change restores the reasoning remembered for the incoming provider/model pair in
    // the session's persisted state; the live selection must agree with it, or a later request for
    // that same reasoning is treated as unchanged while turns run at the daemon-wide effort.
    let (reasoning_effort, reasoning_summary) = incoming_reasoning(
        state,
        session_id,
        selected_provider.as_deref(),
        selected_model.as_deref(),
    )
    .await;
    let selection = super::SessionModelSelection {
        provider_plugin_id: selected_provider,
        requested_model_id: None,
        model_id: selected_model,
        thinking_level: None,
        reasoning_effort,
        reasoning_summary,
        reasoning_capabilities: state.selected_reasoning_capabilities.clone(),
        provider_context,
        native_default: false,
    };
    // Serialize publication and cache fills per session. The actor, not this gate, owns CAS.
    let gate = super::model_selection_gate(state, session_id).await;
    let _guard = gate.lock().await;
    let fingerprint = bcode_config::recovery::execution_fingerprint(config)
        .map_err(|_| SetModelError::Account("cannot verify execution configuration".into()))?;
    let event = state
        .sessions
        .append_model_changed_checked(
            session_id,
            provider,
            model_id,
            external_auth_binding,
            account_reference,
            Some(fingerprint),
            expected_revision,
        )
        .await?;
    state
        .session_model_selections
        .lock()
        .await
        .insert(session_id, selection);
    state
        .session_model_selection_origins
        .lock()
        .await
        .insert(session_id, super::SessionModelSelectionOrigin::User);
    super::publish_session_event(state, &event).await;
    Ok(event.sequence)
}

/// Application-level failure while selecting a session agent.
#[derive(Debug, thiserror::Error)]
pub enum SetAgentError {
    /// The requested prompt profile is not registered.
    #[error("unknown prompt profile: {0}")]
    UnknownAgent(String),
    /// Canonical session mutation failed.
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

/// Resolve and persist one session's active agent selection.
pub async fn set_agent(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    agent_id: String,
) -> Result<(), SetAgentError> {
    let Some(resolved_agent_id) = super::resolve_agent_id(state, &agent_id).await else {
        return Err(SetAgentError::UnknownAgent(agent_id));
    };
    state
        .sessions
        .set_current_agent(session_id, resolved_agent_id)
        .await?;
    // The selection is not a session event, but it bounds what the session's tools may do.
    state
        .tool_authority_changes
        .for_session(session_id)
        .notify();
    Ok(())
}

/// Application-level failure while changing a session working directory.
#[derive(Debug, thiserror::Error)]
pub enum ChangeWorkingDirectoryError {
    /// Canonical session working directories must be absolute.
    #[error("session working directory must be absolute")]
    MustBeAbsolute,
    /// The path cannot be inspected or canonicalized.
    #[error("session working directory is unavailable")]
    Unavailable {
        /// Stable public error code.
        code: &'static str,
    },
    /// Active model work prevents changing session identity context.
    #[error("session has an active model turn: {0}")]
    Busy(bcode_session_models::SessionId),
    /// Canonical session mutation failed.
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

impl ChangeWorkingDirectoryError {
    /// Return the stable public error code for this failure.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MustBeAbsolute => "session_working_directory_must_be_absolute",
            Self::Unavailable { code } => code,
            Self::Busy(_) => "session_busy",
            Self::Session(_) => "session_cwd_change_failed",
        }
    }
    /// Return the secret-safe public message for this failure.
    #[must_use]
    pub fn message(&self) -> &'static str {
        match self {
            Self::MustBeAbsolute => "session working directory must be absolute",
            Self::Unavailable {
                code: "session_working_directory_not_directory",
            } => "session working directory path is not a directory",
            Self::Unavailable { .. } => "session working directory is unavailable",
            Self::Busy(_) => "session has active work and cannot change working directory",
            Self::Session(_) => "session working directory change failed",
        }
    }
}

/// Change one idle session's canonical working directory.
pub async fn change_working_directory(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    working_directory: PathBuf,
) -> Result<(SessionSummary, bool), ChangeWorkingDirectoryError> {
    if !working_directory.is_absolute() {
        return Err(ChangeWorkingDirectoryError::MustBeAbsolute);
    }
    let metadata = tokio::fs::metadata(&working_directory).await.map_err(|_| {
        ChangeWorkingDirectoryError::Unavailable {
            code: "session_working_directory_unavailable",
        }
    })?;
    if !metadata.is_dir() {
        return Err(ChangeWorkingDirectoryError::Unavailable {
            code: "session_working_directory_not_directory",
        });
    }
    let working_directory = tokio::fs::canonicalize(working_directory)
        .await
        .map_err(|_| ChangeWorkingDirectoryError::Unavailable {
            code: "session_working_directory_unavailable",
        })?;
    if state.session_has_active_turn(session_id).await {
        return Err(ChangeWorkingDirectoryError::Busy(session_id));
    }
    let event = state
        .sessions
        .change_session_working_directory(session_id, working_directory)
        .await?;
    let changed = event.is_some();
    if let Some(event) = event {
        super::publish_session_event(state, &event).await;
    }
    let session = state.sessions.session_summary(session_id).await?;
    if changed {
        state
            .session_catalog
            .upsert_native_session(session.clone())
            .await;
    }
    Ok((session, changed))
}

/// Application-level failure while deleting a session.
#[derive(Debug, thiserror::Error)]
pub enum DeleteSessionError {
    /// Active model work prevents canonical deletion.
    #[error("session has an active model turn: {0}")]
    Busy(bcode_session_models::SessionId),
    /// Canonical session deletion failed.
    #[error(transparent)]
    Session(#[from] bcode_session::SessionError),
}

impl DeleteSessionError {
    /// Stable public operation error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Busy(_) => "session_busy",
            Self::Session(_) => "session_delete_failed",
        }
    }

    /// Secret-safe public operation error message.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        match self {
            Self::Busy(_) => "session has active work and cannot be deleted",
            Self::Session(_) => "session deletion failed",
        }
    }
}

/// Delete one idle canonical session and dispose its derived state.
pub async fn delete(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<SessionSummary, DeleteSessionError> {
    if state.session_has_active_turn(session_id).await {
        return Err(DeleteSessionError::Busy(session_id));
    }
    let session = state.sessions.delete_session(session_id).await?;
    state.restored_choices.forget(session_id);
    // Provider state may hold readable reasoning of the session outside its transcript.
    state.invalidate_session_continuations(session_id).await;
    let generation = super::session_search::generation_fingerprint(&session);
    super::session_search::remove_session_from_providers(state, session_id, Some(generation)).await;
    state
        .session_model_selections
        .lock()
        .await
        .remove(&session_id);
    state
        .session_catalog
        .remove_native_session(session_id)
        .await;
    // Ending a session terminates the background jobs it started, before their logs go.
    super::background_jobs::end_session(state, session_id).await;
    super::background_interactions::end_session(state, session_id).await;
    state.usage_limits.forget(session_id);
    if let Err(error) = super::session_artifact_dir(state, session_id).and_then(|root| {
        super::remove_session_artifact_dir(&root).map_err(|error| error.to_string())
    }) {
        tracing::warn!(
            session_id = %session_id,
            error = %error,
            "session deleted but its retained artifacts could not be removed"
        );
    }
    Ok(session)
}

/// Rename one canonical session and refresh its derived catalog entry.
pub async fn rename(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    name: Option<String>,
) -> Result<SessionSummary, bcode_session::SessionError> {
    let event = state.sessions.rename_session(session_id, name).await?;
    super::publish_session_event(state, &event).await;
    let session = state.sessions.session_summary(session_id).await?;
    state
        .session_catalog
        .upsert_native_session(session.clone())
        .await;
    Ok(session)
}

/// Create an ordinary child without deriving context or controlling its parent.
///
/// # Errors
/// Returns invalid-directory or canonical creation errors, including conflicting retries.
pub async fn create_child(
    state: &ServerState,
    request: bcode_session_models::SessionChildCreateRequest,
) -> Result<SessionSummary, CreateSessionError> {
    if !request.working_directory.is_absolute() {
        return Err(CreateSessionError::WorkingDirectoryMustBeAbsolute);
    }
    let session = state.sessions.create_child_session(request).await?;
    state
        .session_catalog
        .upsert_native_session(session.clone())
        .await;
    Ok(session)
}

/// Observe bounded direct-child activity without acquiring execution authority.
///
/// # Errors
/// Returns canonical lookup/query errors or an invalid work budget.
pub async fn activity(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    query: bcode_session_models::SessionActivityQuery,
) -> Result<bcode_session_models::SessionActivityPage, bcode_session::SessionError> {
    use bcode_session_models::{SessionActivityCoverage as Coverage, SessionActivityScope};
    if !(1..=128).contains(&query.limit) {
        return Err(bcode_session::SessionError::EventSerialization(
            "activity limit must be between 1 and 128".into(),
        ));
    }
    let summary = state
        .sessions
        .session_summary_non_owning(session_id)
        .await?;
    let mut issues = Vec::new();
    let mut children = Vec::new();
    let mut next_after = None;
    let mut coverage = Coverage::Complete;
    if query.scope == SessionActivityScope::DirectChildren {
        let page = state
            .sessions
            .query_child_sessions(bcode_session_models::SessionChildQuery {
                parent_id: session_id,
                after: query.after,
                limit: query.limit,
            })
            .await?;
        next_after = page.next_after;
        issues.extend(page.issues);
        coverage = if !page.complete {
            Coverage::Degraded
        } else if next_after.is_some() {
            Coverage::Partial
        } else {
            Coverage::Complete
        };
        if !page.complete {
            issues.push("child discovery is incomplete or degraded".into());
        }
        children = page.children;
    }
    // One bounded lookup for exactly this page. Sample live work afterwards so
    // admissions during the lookup take precedence over an older outcome.
    let ids = std::iter::once(session_id)
        .chain(children.iter().map(|child| child.id))
        .collect::<Vec<_>>();
    let recorded = state.sessions.recorded_activity(&ids).await;
    // A durable omission can mean pending work. Only an in-memory manager
    // has no durable source at all and relies on local observations alone.
    let missing = state
        .sessions
        .session_store_root()
        .map(|_| SessionActivityState::Unknown);
    let status = |id| recorded.get(&id).copied().or(missing);
    let own = resolved_activity(state, &summary, status(session_id), &mut issues).await;
    let mut descendants = Vec::with_capacity(children.len());
    for child in &children {
        descendants.push(resolved_activity(state, child, status(child.id), &mut issues).await);
    }
    if !issues.is_empty() {
        coverage = Coverage::Degraded;
    }
    Ok(bcode_session_models::SessionActivityPage {
        own,
        descendants,
        next_after,
        coverage,
        observed_at_ms: super::current_time_ms(),
        issues,
    })
}

fn resolve_states(states: &mut Vec<SessionActivityState>, recorded: Option<SessionActivityState>) {
    if states.iter().copied().any(is_live_activity) {
        states.retain(|state| is_live_activity(*state));
    } else if let Some(status) = recorded {
        states.clear();
        states.push(status);
    } else if states.is_empty() {
        states.push(SessionActivityState::Unknown);
    }
}

/// Work that still counts toward active child limits and overrides recorded outcomes.
#[must_use]
pub const fn is_live_activity(state: SessionActivityState) -> bool {
    use SessionActivityState as Status;
    matches!(
        state,
        Status::Running | Status::Queued | Status::PermissionWait | Status::InputWait
    )
}

#[test]
fn recorded_outcomes_are_independent_of_count_coverage_but_yield_to_live_work() {
    use SessionActivityState as Status;
    for recorded in [
        Status::Settled,
        Status::Failed,
        Status::Interrupted,
        Status::Idle,
    ] {
        let mut states = vec![Status::Unknown];
        resolve_states(&mut states, Some(recorded));
        assert_eq!(states, [recorded]);
        for live in [
            Status::Running,
            Status::Queued,
            Status::PermissionWait,
            Status::InputWait,
        ] {
            let mut states = vec![live, Status::Unknown];
            resolve_states(&mut states, Some(recorded));
            assert_eq!(states, [live]);
        }
    }
    for local in [Status::Idle, Status::Failed, Status::Interrupted] {
        let mut states = vec![local];
        resolve_states(&mut states, None);
        assert_eq!(states, [local]);
        resolve_states(&mut states, Some(Status::Unknown));
        assert_eq!(states, [Status::Unknown]);
    }
}

/// Live work wins over history. `None` permits local observations alone;
/// `Some(Unknown)` means history could not rule out newer work.
pub async fn resolved_activity(
    state: &ServerState,
    summary: &SessionSummary,
    recorded: Option<SessionActivityState>,
    issues: &mut Vec<String>,
) -> bcode_session_models::SessionActivity {
    resolved_activity_by_id(state, summary.id, summary.parent_id, recorded, issues).await
}

/// Own activity for sessions known by id, with one bounded recorded-outcome lookup.
///
/// Without `recorded`, only local observations are used: a nonresident session then reports
/// `Unknown` rather than a guessed outcome.
pub async fn activities_by_id(
    state: &ServerState,
    sessions: &[(
        bcode_session_models::SessionId,
        Option<bcode_session_models::SessionId>,
    )],
    use_recorded: bool,
    issues: &mut Vec<String>,
) -> Vec<bcode_session_models::SessionActivity> {
    let ids = sessions.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let recorded = if use_recorded {
        state.sessions.recorded_activity(&ids).await
    } else {
        std::collections::BTreeMap::new()
    };
    let missing = use_recorded
        .then(|| state.sessions.session_store_root())
        .flatten()
        .map(|_| SessionActivityState::Unknown);
    let mut activities = Vec::with_capacity(sessions.len());
    for &(id, parent_id) in sessions {
        let status = recorded.get(&id).copied().or(missing);
        activities.push(resolved_activity_by_id(state, id, parent_id, status, issues).await);
    }
    activities
}

/// Add what waits for the user's answer, and name the answers that went missing. The registries
/// know it even where the observed stream has a gap.
async fn add_waiting(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    states: &mut Vec<SessionActivityState>,
    evidence: &mut bcode_session_models::SessionActivityEvidence,
    issues: &mut Vec<String>,
) {
    issues.extend(super::native_requests::lost_answers(state, session_id));
    let (permissions, questions) =
        super::interaction_operations::waiting_counts(state, session_id).await;
    evidence.permission_waits = evidence.permission_waits.max(permissions);
    evidence.input_waits = evidence.input_waits.max(questions);
    for (waiting, status) in [
        (permissions, SessionActivityState::PermissionWait),
        (questions, SessionActivityState::InputWait),
    ] {
        if waiting > 0 && !states.contains(&status) {
            states.push(status);
        }
    }
}

/// Add the recorded outcome, or that the session waits for a usage limit.
fn settle_states(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    states: &mut Vec<SessionActivityState>,
    recorded: Option<SessionActivityState>,
) {
    resolve_states(states, recorded);
    if state.usage_limits.waiting(session_id).is_some() {
        // The recorded outcome is the failure that the limit caused.
        states.retain(|status| is_live_activity(*status));
        states.push(SessionActivityState::LimitWait);
    }
}

fn activity_gap(
    complete: bool,
    recorded: Option<SessionActivityState>,
    states: &[SessionActivityState],
) -> String {
    let reason = if complete {
        "no resident scheduler or local ownership"
    } else {
        "missing or incomplete lifecycle observation"
    };
    if recorded == Some(SessionActivityState::Unknown)
        && !states.iter().copied().any(is_live_activity)
    {
        format!(
            "{reason}. Reopen the session on its owning daemon for recovery. Check session queue-status and inspect possible tool effects before retrying"
        )
    } else {
        reason.to_owned()
    }
}

async fn resolved_activity_by_id(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    parent_id: Option<bcode_session_models::SessionId>,
    recorded: Option<SessionActivityState>,
    issues: &mut Vec<String>,
) -> bcode_session_models::SessionActivity {
    use bcode_session_models::SessionActivityState as Status;
    let runtime = state
        .session_runtimes
        .lock()
        .await
        .get(&session_id)
        .cloned();
    let mut states = Vec::new();
    if let Some(runtime) = &runtime
        && (runtime.phase.lock().await.has_active_work()
            || runtime.current_turn.lock().await.is_some())
    {
        states.push(Status::Running);
    }
    // A managed session's own agent does its work outside of Bcode's turns.
    if let Some(backend) = state.managed_sessions.get() {
        for status in backend.native_session_states(session_id) {
            if !states.contains(&status) {
                states.push(status);
            }
        }
    }
    let (running_work, work_complete) = state
        .runtime_work
        .activity_count_for_session(session_id, 128)
        .await;
    let (observed, complete, mut evidence) = {
        let mut observations = state.activity_observations.lock().await;
        observations.drain_with(1024, |event| super::observe_substantive_stage(state, event));
        let (observed, complete) = observations.states(session_id);
        (observed, complete, observations.evidence(session_id))
    };
    let owned = state.sessions.session_is_owned(session_id).await;
    // A lifecycle start alone is not live evidence after ownership has gone away.
    if !owned {
        evidence.running = 0;
    }
    evidence.running = evidence
        .running
        .max(running_work)
        .max(u32::from(states.contains(&Status::Running)));
    if evidence.running > 0 && !states.contains(&Status::Running) {
        states.push(Status::Running);
    }
    if let Some(runtime) = &runtime {
        let queued = runtime
            .queued_followups
            .load(std::sync::atomic::Ordering::Acquire)
            .saturating_add(
                runtime
                    .queued_steering
                    .load(std::sync::atomic::Ordering::Acquire),
            );
        if queued > 0 {
            states.push(Status::Queued);
        }
        evidence.queued = evidence
            .queued
            .max(u32::try_from(queued).unwrap_or(u32::MAX));
    }
    // Scheduler hints and work rows overlap; counts remain lower-bound observations,
    // never a claim of complete canonical runtime inventory.
    // A resident scheduler still grounds its own idle/queue observations, but
    // cannot vouch for historical lifecycle starts after a lease handoff.
    evidence.counts_complete = complete && work_complete && (owned || runtime.is_some());
    for status in observed {
        if !states.contains(&status)
            && (!matches!(status, Status::Failed | Status::Interrupted) || states.is_empty())
        {
            states.push(status);
        }
    }
    add_waiting(state, session_id, &mut states, &mut evidence, issues).await;
    issues.extend(state.observation_failures.issue(session_id));
    if !evidence.counts_complete {
        // A released session can have a verified outcome but no local stream.
        // Do not excuse gaps in a stream we actually observed or work overflows.
        let released = !owned && runtime.is_none() && !states.iter().copied().any(is_live_activity);
        let known = matches!(
            recorded,
            Some(Status::Idle | Status::Settled | Status::Failed | Status::Interrupted)
        );
        let intact_or_absent = complete || evidence.observed_event_sequence.is_none();
        if !work_complete {
            issues.push(format!(
                "{session_id}: runtime work observation budget exceeded"
            ));
        } else if !(released && known && intact_or_absent) {
            let reason = activity_gap(complete, recorded, &states);
            issues.push(format!("{session_id}: {reason}"));
        }
        states.push(Status::Unknown);
    } else if states.is_empty() {
        states.push(Status::Idle);
    }
    settle_states(state, session_id, &mut states, recorded);
    bcode_session_models::SessionActivity {
        session_id,
        parent_id,
        states,
        evidence: Some(evidence),
    }
}

/// Refuse ambiguous or foreign canonical location claims without opening session storage.
///
/// This is the transport-neutral counterpart of the legacy adapter's location guard. The
/// coordinator should route that adapter guard through this operation as part of wiring.
///
/// # Errors
/// Returns a normalized failure for unverifiable, non-primary, or ambiguous location claims.
pub async fn require_selected_location(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<(), bcode_session_models::application::SessionApplicationFailure> {
    use bcode_session_models::application::SessionApplicationFailure;
    let failure = |code: &str, message: &str| SessionApplicationFailure {
        code: code.to_owned(),
        message: message.to_owned(),
    };
    let claims =
        super::session_catalog::exact_location_claims(state, session_id).map_err(|()| {
            failure(
                "session_location_unverifiable",
                "session storage location claims cannot be verified",
            )
        })?;
    if claims.len() == 1
        && state
            .daemon_status
            .state_location_id
            .as_ref()
            .is_some_and(|primary| primary != &claims[0])
    {
        return Err(failure(
            "session_location_not_primary",
            "session belongs to a readable state location; connect to its owning state location to attach",
        ));
    }
    let locations = if claims.len() > 1 {
        claims
    } else {
        state
            .session_catalog
            .ambiguous_location_ids(session_id)
            .await
    };
    if !locations.is_empty() {
        return Err(failure(
            "session_location_ambiguous",
            "session is claimed by multiple state locations; explicit maintenance must resolve the conflict before opening canonical storage",
        ));
    }
    Ok(())
}

/// Create and publish one canonical session without an origin.
#[cfg(test)]
pub async fn create(
    state: &ServerState,
    name: Option<String>,
    working_directory: PathBuf,
) -> Result<SessionSummary, CreateSessionError> {
    create_with_origin(state, name, working_directory, None).await
}

/// Create and publish one canonical session, recording the creating application when given.
pub async fn create_with_origin(
    state: &ServerState,
    name: Option<String>,
    working_directory: PathBuf,
    origin: Option<bcode_session_models::SessionOrigin>,
) -> Result<SessionSummary, CreateSessionError> {
    if !working_directory.is_absolute() {
        return Err(CreateSessionError::WorkingDirectoryMustBeAbsolute);
    }
    let session = state
        .sessions
        .create_session_with_origin(name, working_directory, origin)
        .await?;
    state
        .session_catalog
        .upsert_native_session(session.clone())
        .await;
    if let Ok(mut events) = state
        .sessions
        .session_events_range(session.id, 0, 0, 1)
        .await
        && let Some(event) = events.pop()
    {
        super::publish_session_event(state, &event).await;
    }
    Ok(session)
}
