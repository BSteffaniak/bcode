//! Caller-bound execution discovery. Native model advertisement is not entitlement.
use std::sync::Arc;

use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessModelsRequest, HarnessModelsRequestKind,
    HarnessModelsResponseKind,
};
use bcode_model::execution::{
    ExecutionBillingRoute, ExecutionModelProvenance, ExecutionModelReadiness,
};
use bcode_model_catalog::execution::{
    ManagedHarnessExecutionCatalog, ManagedHarnessModelObservation, ProviderExecutionCatalog,
};
use bcode_plugin_sdk::managed_session::{
    ManagedExecutionCatalog, ManagedExecutionCatalogIssue, ManagedExecutionCatalogRequest,
    ManagedSelectedStartRequest, ManagedSelectedStartResponse,
};

use super::{HarnessPluginTransport, ManagedHarnessError};
use crate::harness_dispatch::{ManagedCaller, ManagedSessionAdmission};

pub async fn discover_candidates(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    query: bcode_plugin_sdk::managed_session::ManagedCandidatesRequest,
) -> Result<bcode_plugin_sdk::managed_session::ManagedCandidatesResponse, ManagedHarnessError> {
    query.validate().map_err(|_| ManagedHarnessError::Invalid)?;
    let ManagedCaller::Client(client_id) = caller else {
        return Err(ManagedHarnessError::Unsupported);
    };
    if state.client_runtime_context(*client_id).await.is_none() {
        return Err(ManagedHarnessError::StaleOwner);
    }
    let mut complete = true;
    let transport = HarnessPluginTransport::with_view(
        Arc::clone(state),
        super::configuration_views::for_client(state, *client_id).await?,
    );
    let native = bcode_harness_models::HarnessCandidatesRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: query.request_id.clone(),
    };
    let producers: Vec<_> = state
        .plugins
        .registry()
        .manifests()
        .iter()
        .filter(|(_, manifest)| {
            manifest.services.iter().any(|service| {
                service.interface_id == bcode_harness_models::candidates_contract::INTERFACE_ID_STR
            })
        })
        .map(|(plugin_id, _)| plugin_id.clone())
        .take(17)
        .collect();
    if producers.len() > 16 {
        complete = false;
    }
    let transport_ref = &transport;
    let native_ref = &native;
    let request_id = &query.request_id;
    let plugins =
        futures::future::join_all(producers.into_iter().take(16).map(|plugin_id| async move {
            transport_ref
                .discover_candidates(&plugin_id, native_ref)
                .await
                .unwrap_or_else(|_| bcode_harness_models::HarnessCandidatesResponse {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    request_id: request_id.clone(),
                    plugin_id,
                    kind: bcode_harness_models::HarnessCandidatesResponseKind::Failure {
                        response: bcode_harness_models::HarnessFailure::Unavailable,
                    },
                })
        }))
        .await;
    drop(transport);
    Ok(
        bcode_plugin_sdk::managed_session::ManagedCandidatesResponse {
            request_id: query.request_id,
            plugins,
            complete,
        },
    )
}

async fn discover_provider_catalog(
    state: &Arc<crate::ServerState>,
    target: Option<(crate::ClientId, String)>,
) -> (
    Vec<ProviderExecutionCatalog>,
    Vec<ManagedExecutionCatalogIssue>,
) {
    let Some((client_id, provider)) = target else {
        return (Vec::new(), Vec::new());
    };
    match crate::session_operations::list_models(state, client_id, Some(provider.clone())).await {
        // The list is resolved and filtered. Its policy would add the hidden models again.
        Ok((_, list)) => (
            vec![ProviderExecutionCatalog {
                provider_plugin_id: provider,
                list: bcode_model::ModelList {
                    catalog: bcode_model::ModelCatalogHints {
                        policy: bcode_model::ModelCatalogPolicy::Unmapped,
                        ..list.catalog
                    },
                    models: list.models,
                },
                selected_model_id: None,
                configured_model_id: None,
                account_reference: None,
                billing_route: ExecutionBillingRoute::ProviderApi,
                readiness: std::collections::BTreeMap::new(),
            }],
            Vec::new(),
        ),
        Err(_) => (
            Vec::new(),
            vec![ManagedExecutionCatalogIssue {
                instance_id: None,
                code: "provider_catalog_unavailable".into(),
            }],
        ),
    }
}

pub async fn discover(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    request: ManagedExecutionCatalogRequest,
) -> Result<ManagedExecutionCatalog, ManagedHarnessError> {
    request
        .validate()
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let client_id = match caller {
        ManagedCaller::Client(client_id) => {
            if state.client_runtime_context(*client_id).await.is_none() {
                return Err(ManagedHarnessError::StaleOwner);
            }
            Some(*client_id)
        }
        ManagedCaller::Invocation { .. }
        | ManagedCaller::ParentDelegation { .. }
        | ManagedCaller::Decision { .. }
        | ManagedCaller::HostDecision { .. } => {
            return Err(ManagedHarnessError::Unsupported);
        }
    };
    let provider_target = match request.provider_plugin_id.clone() {
        Some(provider) => Some((client_id.ok_or(ManagedHarnessError::Unsupported)?, provider)),
        None => None,
    };
    // An empty native inventory must not make provider discovery depend on optional
    // registration storage health.
    let harness_view = if request.instances.is_empty() {
        None
    } else {
        Some(super::configuration_views::for_caller(state, caller).await?)
    };
    let mut harness_issues = Vec::new();
    let harness_fut = async {
        match harness_view {
            Some(view) => {
                discover_harnesses(
                    state,
                    &request.request_id,
                    request.instances,
                    request.model_id.as_deref(),
                    &mut harness_issues,
                    view,
                )
                .await
            }
            None => Vec::new(),
        }
    };
    let ((providers, mut issues), harnesses) = tokio::join!(
        discover_provider_catalog(state, provider_target),
        harness_fut
    );
    issues.extend(harness_issues);
    let models = state
        .model_catalog
        .resolve_execution_catalog(providers, harnesses)
        .await;
    Ok(ManagedExecutionCatalog {
        request_id: request.request_id,
        models: models.into_iter().map(Into::into).collect(),
        issues,
    })
}

/// Reconstruct a descriptive selection from exact canonical acknowledgment, not current
/// readiness or authority. No discovery or native control is repeated for a completed retry.
async fn resolve_recorded_selection(
    state: &Arc<crate::ServerState>,
    request: &ManagedSelectedStartRequest,
    response: &bcode_harness_models::HarnessModelsResponse,
) -> Result<bcode_model::execution::ResolvedExecutionModel, ManagedHarnessError> {
    let HarnessModelsResponseKind::Selected { evidence, .. } = &response.kind else {
        return Err(ManagedHarnessError::Unavailable);
    };
    let model = bcode_model::ModelInfo {
        model_id: evidence.requested_model_id.clone(),
        display_name: evidence.requested_model_id.clone(),
        is_default: false,
        context_window: None,
        max_output_tokens: None,
        max_image_input_base64_bytes: None,
        capabilities: Vec::new(),
        feature_support: bcode_model::ModelFeatureSupport::default(),
        reasoning: None,
        cache: bcode_model::ModelCacheInfo::default(),
        metadata_source: None,
        pricing: None,
        api_surface: None,
        visibility: bcode_model::ModelVisibility::default(),
    };
    let entries = state
        .model_catalog
        .resolve_execution_catalog(
            Vec::new(),
            vec![ManagedHarnessExecutionCatalog {
                instance_id: request.instance.instance_id.clone(),
                plugin_id: request.instance.plugin_id.clone(),
                account_reference: Some(request.instance.auth.profile.clone()),
                billing_route: ExecutionBillingRoute::Unknown,
                models: vec![ManagedHarnessModelObservation {
                    model,
                    native_model_id: evidence.requested_model_id.clone(),
                    confirmed_model_id: evidence.effective_model_id.clone(),
                    provenance: ExecutionModelProvenance::HarnessDiscovery,
                    // The retained selected acknowledgment proves historical route readiness only.
                    // This reconstruction is returned as evidence; it never authorizes another call.
                    readiness: ExecutionModelReadiness::RouteReady {
                        model_access: bcode_model::execution::ExecutionModelAccess::Unknown,
                    },
                }],
            }],
        )
        .await;
    bcode_model_catalog::ModelCatalogResolver::resolve_execution_selection(
        &entries,
        request.selection.clone().into(),
    )
    .map_err(|_| ManagedHarnessError::Conflict)
}

async fn discover_harnesses(
    state: &Arc<crate::ServerState>,
    request_id: &str,
    instances: Vec<bcode_harness_models::HarnessInstance>,
    named: Option<&str>,
    issues: &mut Vec<ManagedExecutionCatalogIssue>,
    view: bcode_plugin::PluginServiceConfigView,
) -> Vec<ManagedHarnessExecutionCatalog> {
    let results = futures::future::join_all(instances.into_iter().map(|instance| {
        let state = Arc::clone(state);
        let view = view.clone();
        let request_id = request_id.to_owned();
        let also = named.map(ToOwned::to_owned);
        async move {
            let transport = HarnessPluginTransport::with_view(Arc::clone(&state), view);
            let native = HarnessModelsRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id,
                instance: instance.clone(),
                kind: HarnessModelsRequestKind::DiscoverModels { also },
            };
            let (models_res, auth_res) = tokio::join!(
                transport.discover_models(&native),
                transport.inspect_auth_readonly(&instance),
            );
            drop(transport);
            let auth = auth_res.as_ref().ok();
            remember_models(models_directory(&state), &instance, named, &models_res, auth).await;
            match models_res {
                Ok(response) => match response.kind {
                    HarnessModelsResponseKind::Models { models, .. } => {
                        let readiness = match auth_res {
                            Ok(inspected)
                                if matches!(
                                    inspected.status.readiness,
                                    bcode_provider_auth_models::managed::AuthReadiness::Ready
                                        | bcode_provider_auth_models::managed::AuthReadiness::Verified
                                ) =>
                            {
                                bcode_model::execution::ExecutionModelReadiness::RouteReady {
                                    model_access:
                                        bcode_model::execution::ExecutionModelAccess::Unknown,
                                }
                            }
                            _ => ExecutionModelReadiness::Unknown,
                        };
                        let models = models
                            .into_iter()
                            .map(|model| {
                                // Missing capabilities, prices and context limits stay unknown.
                                let info = bcode_model::ModelInfo {
                                    model_id: model.model_id.clone(),
                                    display_name: model.display_name,
                                    is_default: false,
                                    context_window: None,
                                    max_output_tokens: None,
                                    max_image_input_base64_bytes: None,
                                    capabilities: Vec::new(),
                                    feature_support: bcode_model::ModelFeatureSupport::default(),
                                    reasoning: None,
                                    cache: bcode_model::ModelCacheInfo::default(),
                                    metadata_source: None,
                                    pricing: None,
                                    api_surface: None,
                                    visibility: bcode_model::ModelVisibility::default(),
                                };
                                ManagedHarnessModelObservation {
                                    model: info,
                                    native_model_id: model.model_id,
                                    confirmed_model_id: None,
                                    provenance: ExecutionModelProvenance::HarnessDiscovery,
                                    readiness,
                                }
                            })
                            .collect();
                        Ok(ManagedHarnessExecutionCatalog {
                            instance_id: instance.instance_id,
                            plugin_id: instance.plugin_id,
                            account_reference: Some(instance.auth.profile),
                            // Credential custody does not independently establish billing mode.
                            billing_route: ExecutionBillingRoute::Unknown,
                            models,
                        })
                    }
                    HarnessModelsResponseKind::Failure { .. }
                    | HarnessModelsResponseKind::Selected { .. } => {
                        Err(ManagedExecutionCatalogIssue {
                            instance_id: Some(instance.instance_id),
                            code: "native_catalog_unavailable".into(),
                        })
                    }
                },
                Err(_) => Err(ManagedExecutionCatalogIssue {
                    instance_id: Some(instance.instance_id),
                    code: "native_catalog_unavailable".into(),
                }),
            }
        }
    }))
    .await;
    let mut harnesses = Vec::new();
    for result in results {
        match result {
            Ok(catalog) => harnesses.push(catalog),
            Err(issue) => issues.push(issue),
        }
    }
    harnesses
}

/// Where clients of this daemon look for the models that agents listed.
fn models_directory(state: &crate::ServerState) -> std::path::PathBuf {
    state
        .locations
        .as_ref()
        .map_or_else(bcode_config::default_state_dir, |locations| {
            locations.primary().root().to_path_buf()
        })
}

/// Keep what the agent just listed for the next picker, or forget it when its account cannot be
/// used. An agent that did not answer changes nothing.
async fn remember_models(
    directory: std::path::PathBuf,
    instance: &bcode_harness_models::HarnessInstance,
    named: Option<&str>,
    answer: &Result<bcode_harness_models::HarnessModelsResponse, ManagedHarnessError>,
    auth: Option<&super::InspectedHarnessAuth>,
) {
    use bcode_model_catalog::agent_models;
    use bcode_provider_auth_models::managed::AuthReadiness;
    let signed_out = matches!(
        auth.map(|auth| &auth.status.readiness),
        Some(AuthReadiness::LoginRequired | AuthReadiness::Blocked { .. })
    );
    let listed = match answer {
        // Asked for a name, an agent may add it to its list although it does not offer it.
        Ok(response) if named.is_none() => match &response.kind {
            HarnessModelsResponseKind::Models {
                native_version,
                models,
            } => Some((native_version.clone(), models.clone())),
            _ => None,
        },
        _ => None,
    };
    if listed.is_none() && !signed_out {
        return;
    }
    let instance = instance.clone();
    let written = tokio::task::spawn_blocking(move || {
        let identity = agent_models::AgentIdentity::of(&instance);
        match listed {
            Some((version, models)) if !signed_out => agent_models::record(
                &directory,
                &identity,
                &version,
                models.into_iter().map(|model| agent_models::AgentModel {
                    model_id: model.model_id,
                    display_name: model.display_name,
                }),
            ),
            _ => agent_models::forget(&directory, &identity),
        }
    })
    .await;
    if !matches!(written, Ok(Ok(()))) {
        tracing::debug!(target: "bcode_server::harness", "could not keep the models that an agent listed");
    }
}

async fn recorded_selected_start(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    request: &ManagedSelectedStartRequest,
    admission: &super::CanonicalManagedAdmission,
    session_id: bcode_session_models::SessionId,
    native: &HarnessModelsRequest,
) -> Result<Option<ManagedSelectedStartResponse>, ManagedHarnessError> {
    if state.sessions.session_summary(session_id).await.is_ok() {
        admission
            .authorize_selected_history(caller, request)
            .await?;
        let retained = state
            .sessions
            .read_external_harness_retained_selected_request(session_id, native)
            .await
            .map_err(|_| ManagedHarnessError::Conflict)?;
        if let Some(retained) = retained {
            use bcode_session_models::external_harness::{
                ExternalHarnessClaim, ExternalHarnessRequest,
            };
            match retained {
                ExternalHarnessClaim::Recorded(response) => {
                    let durable = ExternalHarnessRequest::from_models_request(native)
                        .map_err(|_| ManagedHarnessError::Invalid)?;
                    let response = response
                        .models_response(&durable)
                        .map_err(|_| ManagedHarnessError::Conflict)?;
                    if let bcode_harness_models::HarnessModelsResponseKind::Failure {
                        response: failure,
                    } = &response.kind
                    {
                        return Err(match failure {
                            bcode_harness_models::HarnessFailure::Uncertain => {
                                ManagedHarnessError::Uncertain
                            }
                            _ => ManagedHarnessError::Unavailable,
                        });
                    }
                    let selection = resolve_recorded_selection(state, request, &response).await?;
                    return Ok(Some(ManagedSelectedStartResponse {
                        selection: selection.into(),
                        response,
                    }));
                }
                ExternalHarnessClaim::Uncertain => return Err(ManagedHarnessError::Uncertain),
                ExternalHarnessClaim::New => return Err(ManagedHarnessError::Conflict),
            }
        }
    }
    Ok(None)
}

const fn require_selected_storage_contract() -> Result<(), ManagedHarnessError> {
    if bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION
        < bcode_session_models::external_harness::SELECTED_OPEN_EVENT_SCHEMA_VERSION
        || bcode_session_models::CURRENT_SESSION_STORAGE_WRITER_EPOCH
            < bcode_session_models::external_harness::SELECTED_OPEN_STORAGE_WRITER_EPOCH
    {
        return Err(ManagedHarnessError::Unsupported);
    }
    Ok(())
}

pub async fn start_selected(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    request: ManagedSelectedStartRequest,
) -> Result<ManagedSelectedStartResponse, ManagedHarnessError> {
    request
        .validate()
        .map_err(|_| ManagedHarnessError::Invalid)?;
    require_selected_storage_contract()?;
    let backend = state
        .managed_sessions
        .get()
        .ok_or(ManagedHarnessError::Unavailable)?;
    // Compare immutable selected Open in canonical admission before discovery/auth/native I/O.
    // The same prepare is repeated atomically by execute_selected before claiming delivery.
    let admission = super::CanonicalManagedAdmission::new(super::CanonicalHarnessStore::new(state));
    let native = HarnessModelsRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.open.open_id.clone(),
        instance: request.instance.clone(),
        kind: HarnessModelsRequestKind::OpenSelected {
            open: Box::new(request.open.clone()),
            selection: bcode_harness_models::HarnessModelSelection {
                model_id: request.selection.model_id.clone(),
            },
        },
    };
    let session_id = request
        .open
        .session_id
        .parse()
        .map_err(|_| ManagedHarnessError::Invalid)?;
    if let Some(recorded) =
        recorded_selected_start(state, caller, &request, &admission, session_id, &native).await?
    {
        return Ok(recorded);
    }
    let owner = admission.create_selected(caller, &request).await?;
    drop(admission);
    // Discovery for an already prepared open uses its pinned view, not a later client reload.
    // It asks for the model by name although opening may check it once more: not every harness does.
    // Codex starts a thread with any name, so an unknown one would only fail with a message.
    let mut issues = Vec::new();
    let harnesses = discover_harnesses(
        state,
        &request.open.open_id,
        vec![request.instance.clone()],
        Some(&request.selection.model_id),
        &mut issues,
        super::configuration_views::for_owner(state, &owner).await?,
    )
    .await;
    let models = state
        .model_catalog
        .resolve_execution_catalog(Vec::new(), harnesses)
        .await;
    let selection = bcode_model_catalog::ModelCatalogResolver::resolve_execution_selection(
        &models,
        request.selection.clone().into(),
    )
    .map_err(|_| ManagedHarnessError::Unavailable)?;
    backend.execute_selected(caller, request, selection).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_publication_follows_canonical_recovery_storage() {
        assert_eq!(
            super::super::recovery_published(),
            bcode_session_models::external_harness::recovery_storage_available()
        );
    }

    #[tokio::test]
    async fn a_list_is_kept_when_the_agent_tells_it_and_goes_with_the_sign_in() {
        use bcode_harness_models::{HarnessModelsResponse, HarnessModelsResponseKind as Kind};
        use bcode_model_catalog::agent_models::load;
        use bcode_provider_auth_models::managed::AuthReadiness;
        let directory = tempfile::tempdir().unwrap();
        let instance: bcode_harness_models::HarnessInstance =
            serde_json::from_value(serde_json::json!({
                "instance_id": "agent", "plugin_id": "example.agent",
                "executable": std::env::current_exe().unwrap(), "config_namespace": "/config",
                "auth": {"provider_id": "example.agent", "profile": "native",
                    "credential_namespace": "/config", "custody": "native_managed"},
            }))
            .unwrap();
        let answer = |id: &str| {
            Ok(HarnessModelsResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "list".into(),
                instance_id: instance.instance_id.clone(),
                kind: Kind::Models {
                    native_version: "1.0.0".into(),
                    models: vec![bcode_harness_models::HarnessModel {
                        model_id: id.into(),
                        display_name: id.to_uppercase(),
                        description: None,
                    }],
                },
            })
        };
        let auth = |readiness| super::super::InspectedHarnessAuth {
            status: bcode_provider_auth_models::managed::ManagedAuthStatus {
                namespace: bcode_provider_auth_models::managed::AuthNamespace {
                    plugin_id: instance.plugin_id.clone(),
                    credential_namespace: instance.auth.credential_namespace.clone(),
                },
                custody: instance.auth.custody,
                readiness,
            },
            admission: None,
        };
        let names = || -> Vec<String> {
            load(directory.path())
                .into_iter()
                .flat_map(|list| list.models)
                .map(|model| model.model_id)
                .collect()
        };
        let remember = async |named, answer: &_, readiness| {
            let auth = auth(readiness);
            let root = directory.path().to_path_buf();
            remember_models(root, &instance, named, answer, Some(&auth)).await;
        };
        remember(None, &answer("large"), AuthReadiness::Ready).await;
        assert_eq!(names(), ["large"]);
        // A name that was asked for is no offer, and silence tells nothing.
        remember(Some("typed"), &answer("typed"), AuthReadiness::Ready).await;
        remember(
            None,
            &Err(ManagedHarnessError::Deadline),
            AuthReadiness::Ready,
        )
        .await;
        assert_eq!(names(), ["large"]);
        remember(None, &answer("large"), AuthReadiness::LoginRequired).await;
        assert_eq!(names(), [] as [&str; 0]);
    }

    #[tokio::test]
    async fn candidate_discovery_requires_authenticated_context_without_native_inputs() {
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let result = discover_candidates(
            &state,
            &ManagedCaller::Client(bcode_session_models::ClientId::new()),
            bcode_plugin_sdk::managed_session::ManagedCandidatesRequest {
                request_id: "discover".into(),
            },
        )
        .await;
        assert!(matches!(result, Err(ManagedHarnessError::StaleOwner)));
        drop(state);
    }

    #[tokio::test]
    async fn empty_catalog_never_discovers_an_ambient_provider() {
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let client_id = bcode_session_models::ClientId::new();
        state
            .client_runtime_contexts
            .lock()
            .await
            .insert(client_id, crate::ClientRuntimeContext::default());
        let catalog = discover(
            &state,
            &ManagedCaller::Client(client_id),
            ManagedExecutionCatalogRequest {
                request_id: "explicit-empty".into(),
                instances: Vec::new(),
                provider_plugin_id: None,
                model_id: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(catalog.request_id, "explicit-empty");
        assert_eq!(catalog.models, []);
        assert_eq!(catalog.issues, []);
        drop(state);
    }

    #[tokio::test]
    async fn selected_start_cannot_fall_through_to_unselected_creation() {
        if bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION
            >= bcode_session_models::external_harness::SELECTED_OPEN_EVENT_SCHEMA_VERSION
            && bcode_session_models::CURRENT_SESSION_STORAGE_WRITER_EPOCH
                >= bcode_session_models::external_harness::SELECTED_OPEN_STORAGE_WRITER_EPOCH
        {
            return;
        }
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let client_id = bcode_session_models::ClientId::new();
        state
            .client_runtime_contexts
            .lock()
            .await
            .insert(client_id, crate::ClientRuntimeContext::default());
        let session_id = bcode_session_models::SessionId::new();
        let instance = bcode_harness_models::HarnessInstance {
            instance_id: "configured".into(),
            plugin_id: "native".into(),
            executable: "/native".into(),
            config_namespace: "/account".into(),
            auth: bcode_harness_models::HarnessAuthBinding {
                provider_id: "native-auth".into(),
                profile: "account".into(),
                credential_namespace: "/account".into(),
                custody: bcode_harness_models::HarnessAuthCustody::NativeManaged,
            },
        };
        let request = ManagedSelectedStartRequest {
            selection: bcode_plugin_sdk::managed_session::ExecutionModelSelection {
                model_id: "advertised-key".into(),
                route: Some(
                    bcode_plugin_sdk::managed_session::ExecutionRoute::ManagedHarness {
                        instance_id: instance.instance_id.clone(),
                        plugin_id: instance.plugin_id.clone(),
                    },
                ),
                account_reference: None,
            },
            instance,
            open: bcode_harness_models::HarnessOpenRequest {
                context: None,
                open_id: "selected-open".into(),
                session_id: session_id.to_string(),
                generation: 1,
                working_directory: "/workspace".into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
            parent_session_id: None,
        };
        assert!(matches!(
            start_selected(&state, &ManagedCaller::Client(client_id), request).await,
            Err(ManagedHarnessError::Unsupported)
        ));
        assert!(state.sessions.session_summary(session_id).await.is_err());
        drop(state);
    }

    #[tokio::test]
    async fn discovery_requires_authenticated_client_context() {
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let result = discover(
            &state,
            &ManagedCaller::Client(bcode_session_models::ClientId::new()),
            ManagedExecutionCatalogRequest {
                request_id: "unowned".into(),
                instances: Vec::new(),
                provider_plugin_id: None,
                model_id: None,
            },
        )
        .await;
        assert!(matches!(result, Err(ManagedHarnessError::StaleOwner)));
        drop(state);
    }
}
