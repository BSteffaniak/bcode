//! Session import orchestration for the local server.
//!
//! The public `CallPluginService` application handler delegates the import interface here.
//! This domain aggregates advertised sources and enforces resolved import policy; generic
//! plugin-host interface routing still requires a unique provider. Provider adapters own
//! locator confinement and format conversion. Portable import contracts contain only data.

use crate::ServerState;
use bcode_plugin::PluginServiceCallError;
use bcode_session_import::{
    DiscoverImportableSessionsRequest, DiscoverImportableSessionsResponse, ImportFailure,
    ImportWarning, ImportableSession, ImportableSessionEvent, ImportableSessionEventKind,
    ListImportSourcesResponse, LoadImportableSessionRequest, contract,
};
use bcode_session_models::{
    ClientId, SessionEventKind, SessionEventProvenance, SessionId, SessionImportSummary,
    SessionSummary,
};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Loaded plugins that provide the session-import contract.
pub fn import_providers(state: &ServerState) -> std::collections::BTreeSet<String> {
    state
        .plugins
        .registry()
        .service_registry()
        .providers_for(contract::INTERFACE_ID_STR)
        .cloned()
        .unwrap_or_default()
}

fn provider_failure(failure: ImportFailure) -> PluginServiceCallError {
    PluginServiceCallError::Service {
        code: failure.code,
        message: failure.message,
    }
}

/// The import sources one provider plugin exposes.
///
/// # Errors
/// Returns the provider's failure, or an invocation or contract failure.
pub async fn provider_sources(
    state: &ServerState,
    plugin_id: &str,
) -> Result<ListImportSourcesResponse, PluginServiceCallError> {
    state
        .plugins
        .invoke_endpoint::<contract::client::ListSourcesEndpoint>(plugin_id, &())
        .await
}

/// One provider plugin's importable sessions.
///
/// # Errors
/// Returns the provider's failure, or an invocation or contract failure.
pub async fn provider_discover(
    state: &ServerState,
    plugin_id: &str,
    request: DiscoverImportableSessionsRequest,
) -> Result<DiscoverImportableSessionsResponse, PluginServiceCallError> {
    state
        .plugins
        .invoke_endpoint::<contract::client::DiscoverSessionsEndpoint>(
            plugin_id,
            &contract::client::DiscoverSessionsRequest { request },
        )
        .await?
        .map_err(provider_failure)
}

/// Load one session from a provider plugin.
///
/// # Errors
/// Returns the provider's failure, or an invocation or contract failure.
pub async fn provider_load(
    state: &ServerState,
    plugin_id: &str,
    request: LoadImportableSessionRequest,
) -> Result<ImportableSession, PluginServiceCallError> {
    state
        .plugins
        .invoke_endpoint::<contract::client::LoadSessionEndpoint>(
            plugin_id,
            &contract::client::LoadSessionRequest { request },
        )
        .await?
        .map_err(provider_failure)
}

/// Secret-safe failure from unpublished remote history retrieval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRetrievalError {
    /// Normalized diagnostic; never a provider-supplied message.
    pub message: &'static str,
    /// Provider-requested minimum retry delay, if supported metadata supplied it.
    pub retry_after_seconds: Option<u64>,
}

impl From<&'static str> for HistoryRetrievalError {
    fn from(message: &'static str) -> Self {
        Self {
            message,
            retry_after_seconds: None,
        }
    }
}

impl std::fmt::Display for HistoryRetrievalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for HistoryRetrievalError {}

/// Explicit connection and configuration scope for remote history operations.
#[derive(Clone, Copy)]
pub struct HistorySource<'a> {
    /// Registered provider plugin; no auth-pool fallback is used.
    pub provider_plugin_id: &'a str,
    /// Exact configured profile name.
    pub profile: &'a str,
    /// Configuration discovery scope, supplied by the application caller.
    pub working_directory: &'a Path,
}

/// Credential-free discovery result; coverage does not imply authorization.
pub struct HistoryProfileDiscovery {
    /// Provider-owned scope coverage, retained for truthful source status.
    pub capabilities: bcode_model::HistoryCapabilities,
    /// Compatible profiles and unresolved candidates requiring attention.
    pub profiles: std::collections::BTreeMap<
        String,
        Result<
            bcode_provider_auth::ResolvedAuthProfile,
            bcode_provider_auth::AuthProfileResolutionError,
        >,
    >,
}

impl ServerState {
    /// Call one history operation of the model-provider contract with its checked frames,
    /// under the caller's deadline and cancellation.
    async fn history_call<E>(
        &self,
        provider_plugin_id: &str,
        request: &E::Request,
        timeout: std::time::Duration,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> Result<E::Response, HistoryRetrievalError>
    where
        E: bmux_plugin_sdk::TypedServiceEndpoint,
        E::Response: bcode_model::ValidateContract,
    {
        let payload = bcode_plugin_sdk::endpoint_request_payload::<E>(request)
            .map_err(|_| HistoryRetrievalError::from("history request could not be encoded"))?;
        let response = self
            .plugins
            .invoke_service_response_with_authority_scoped_cancellable(
                provider_plugin_id,
                E::INTERFACE_ID.as_str(),
                E::OPERATION.as_str(),
                payload,
                bcode_plugin::PluginInvocationScope::default(),
                None,
                timeout,
                cancellation,
            )
            .await
            .map_err(|error| history_retrieval_error(&error))?;
        decode_history_response::<E>(response)
    }

    async fn history_capabilities(
        &self,
        provider_plugin_id: &str,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> Result<bcode_model::HistoryCapabilities, HistoryRetrievalError> {
        if cancellation.is_cancelled() {
            return Err("history retrieval cancelled".into());
        }
        if !crate::serves_model_provider(self, provider_plugin_id) {
            return Err("history provider is unavailable".into());
        }
        let capabilities = self
            .history_call::<bcode_model::contract::client::HistoryCapabilitiesEndpoint>(
                provider_plugin_id,
                &bcode_model::contract::client::HistoryCapabilitiesRequest {
                    request: bcode_model::HistoryCapabilitiesRequest { schema_version: 1 },
                },
                std::time::Duration::from_secs(10),
                cancellation,
            )
            .await?;
        if capabilities.schema_version != 1 {
            return Err("history provider response is incompatible".into());
        }
        Ok(capabilities)
    }

    /// Discover configured profiles for an enabled provider without reading secrets.
    ///
    /// Results exclude policy-disabled and incompatible profiles, retaining
    /// per-profile resolution errors for enabled candidates. A resolved profile
    /// does not imply verified remote identity or permission to publish history.
    ///
    /// # Errors
    /// Returns a normalized error for an unavailable or incompatible provider, disabled history
    /// synchronization, unreadable metadata, cancellation, timeout, or exhausted admission
    /// capacity. Blocking metadata
    /// work retains its admission permit until it actually finishes.
    pub async fn discover_history_profiles(
        &self,
        provider_id: &str,
        working_directory: &Path,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> Result<HistoryProfileDiscovery, HistoryRetrievalError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        check_history_auth_active(cancellation, deadline)?;
        let provider = self
            .plugins
            .auth_provider_registry()
            .get(provider_id)
            .ok_or("history provider is unavailable")?;
        let owner = provider.plugin_id.clone();
        let discovery_owner = owner.clone();
        let provider_id = provider_id.to_owned();
        let paths = bcode_config::default_config_paths_from(working_directory);
        let permit = self
            .history_auth_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| HistoryRetrievalError {
                message: "history profile discovery is busy; retry later",
                retry_after_seconds: Some(1),
            })?;
        let task_cancellation = cancellation.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            check_history_auth_active(&task_cancellation, deadline)?;
            let config = bcode_config::load_config_from_paths(&paths)
                .map_err(|_| HistoryRetrievalError::from("history configuration is unavailable"))?;
            check_history_auth_active(&task_cancellation, deadline)?;
            if !config.session_import.enabled || !config.session_import.chatgpt.enabled {
                return Err("history synchronization is disabled".into());
            }
            let runtime = if config.active_context.is_some() {
                bcode_config::RuntimeAuthSubscriptions::default()
            } else {
                bcode_config::try_load_runtime_auth_subscriptions().map_err(|_| {
                    HistoryRetrievalError::from("history profile metadata is unavailable")
                })?
            };
            check_history_auth_active(&task_cancellation, deadline)?;
            let mut profiles = bcode_provider_auth::discover_provider_profiles(
                &config,
                &provider_id,
                &discovery_owner,
                &runtime,
            );
            retain_history_policy_profiles(&mut profiles, &config.session_import);
            Ok(profiles)
        });
        let mut profiles =
            await_history_auth(task, cancellation, std::time::Duration::from_secs(30))
                .await
                .map_err(|error| match error.message {
                    "history authentication timed out; retry or unlock the vault" => {
                        "history profile discovery timed out; retry later".into()
                    }
                    "history authentication is unavailable" => {
                        "history profile discovery is unavailable".into()
                    }
                    _ => error,
                })?;
        let capabilities = self.history_capabilities(&owner, cancellation).await?;
        profiles.retain(|_, profile| {
            profile.as_ref().map_or(true, |profile| {
                history_scheme_supported(&capabilities, profile.profile.scheme.as_deref())
            })
        });
        Ok(HistoryProfileDiscovery {
            capabilities,
            profiles,
        })
    }

    async fn history_profile_context(
        &self,
        provider_plugin_id: &str,
        profile: &str,
        working_directory: &Path,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> Result<bcode_model::ProviderRequestContext, HistoryRetrievalError> {
        if cancellation.is_cancelled() {
            return Err("history retrieval cancelled".into());
        }
        if !crate::serves_model_provider(self, provider_plugin_id) {
            return Err("history provider is unavailable".into());
        }
        let config_paths = bcode_config::default_config_paths_from(working_directory);
        let provider = provider_plugin_id.to_owned();
        let profile = profile.to_owned();
        let permit = self
            .history_auth_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| HistoryRetrievalError {
                message: "history authentication is busy; retry later",
                retry_after_seconds: Some(1),
            })?;
        let auth_cancellation = cancellation.clone();
        let auth_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        // The blocking task owns the permit: a caller timing out cannot release
        // capacity while custody is still executing. No unbounded waiter queue.
        let context = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            check_history_auth_active(&auth_cancellation, auth_deadline)?;
            let config = history_enabled_config(
                bcode_config::load_config_from_paths(&config_paths),
                &profile,
            )?;
            check_history_auth_active(&auth_cancellation, auth_deadline)?;
            bcode_provider_auth::resolve_explicit_profile_context(&config, &provider, &profile)
                .map_err(HistoryRetrievalError::from)
        });
        await_history_auth(context, cancellation, std::time::Duration::from_secs(30)).await
    }

    /// Discover one bounded metadata-only page for an explicit history profile.
    ///
    /// A short page does not establish complete coverage or verified account scope.
    /// Entries are not canonical sessions or searchable imported content.
    ///
    /// # Errors
    /// Returns a normalized error for disabled policy, unavailable authentication,
    /// cancellation, provider failure, or incompatible response metadata.
    pub async fn list_chatgpt_history_page(
        &self,
        source: HistorySource<'_>,
        offset: u64,
        archived: bool,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> Result<bcode_model::ListHistoryPageResponse, HistoryRetrievalError> {
        let HistorySource {
            provider_plugin_id,
            profile,
            working_directory,
        } = source;
        let provider_context = self
            .history_profile_context(provider_plugin_id, profile, working_directory, cancellation)
            .await?;
        let request = bcode_model::ListHistoryPageRequest {
            schema_version: 1,
            provider_context,
            offset,
            limit: 50,
            archived,
        };
        let limit = request.limit;
        let page = self
            .history_call::<bcode_model::contract::client::ListHistoryPageEndpoint>(
                provider_plugin_id,
                &bcode_model::contract::client::ListHistoryPageRequest { request },
                std::time::Duration::from_mins(1),
                cancellation,
            )
            .await?;
        validate_history_page(&page, offset, limit)?;
        finish_history_retrieval(page, cancellation)
    }

    /// Retrieve one unpublished history revision using an explicitly selected profile.
    ///
    /// This does not verify remote account scope, refresh credentials, or publish
    /// a session. Callers must establish scope before canonical publication. The import
    /// policy configured for the source's working directory applies; no model selection
    /// or auth pool is inherited.
    ///
    /// # Errors
    /// Returns a secret-safe error if policy forbids retrieval, authentication or
    /// routing fails, cancellation occurs, or the provider response is invalid.
    pub async fn load_chatgpt_history_snapshot(
        &self,
        source: HistorySource<'_>,
        conversation_id: &str,
        selected_node: Option<&str>,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> Result<bcode_session_import::ImportableHistorySnapshot, HistoryRetrievalError> {
        let HistorySource {
            provider_plugin_id,
            profile,
            working_directory,
        } = source;
        let provider_context = self
            .history_profile_context(provider_plugin_id, profile, working_directory, cancellation)
            .await?;
        let request = bcode_model::LoadHistorySnapshotRequest {
            schema_version: 1,
            provider_context,
            conversation_id: conversation_id.to_owned(),
            selected_node: selected_node.map(str::to_owned),
        };
        let snapshot = self
            .history_call::<bcode_model::contract::client::LoadHistorySnapshotEndpoint>(
                provider_plugin_id,
                &bcode_model::contract::client::LoadHistorySnapshotRequest { request },
                std::time::Duration::from_mins(1),
                cancellation,
            )
            .await?;
        validate_history_snapshot(&snapshot, conversation_id, selected_node)?;
        finish_history_retrieval(snapshot, cancellation)
    }
}

fn finish_history_retrieval<T>(
    value: T,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<T, HistoryRetrievalError> {
    if cancellation.is_cancelled() {
        Err("history retrieval cancelled".into())
    } else {
        Ok(value)
    }
}

fn retain_history_policy_profiles<T>(
    profiles: &mut std::collections::BTreeMap<String, T>,
    policy: &bcode_config::SessionImportConfig,
) {
    profiles.retain(|name, _| policy.chatgpt_sync_enabled(name));
}

fn history_scheme_supported(
    capabilities: &bcode_model::HistoryCapabilities,
    scheme: Option<&str>,
) -> bool {
    scheme.is_some_and(|scheme| {
        !scheme.trim().is_empty()
            && capabilities
                .auth_schemes
                .iter()
                .any(|accepted| accepted == scheme)
    })
}

fn check_history_auth_active(
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    deadline: std::time::Instant,
) -> Result<(), HistoryRetrievalError> {
    if cancellation.is_cancelled() {
        return Err("history retrieval cancelled".into());
    }
    if std::time::Instant::now() >= deadline {
        return Err("history authentication timed out; retry or unlock the vault".into());
    }
    Ok(())
}

async fn await_history_auth<T>(
    mut task: tokio::task::JoinHandle<Result<T, HistoryRetrievalError>>,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    timeout: std::time::Duration,
) -> Result<T, HistoryRetrievalError> {
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        if cancellation.is_cancelled() {
            task.abort();
            return Err("history retrieval cancelled".into());
        }
        tokio::select! {
            biased;
            () = &mut deadline => {
                task.abort();
                return Err("history authentication timed out; retry or unlock the vault".into());
            }
            result = &mut task => {
                if cancellation.is_cancelled() {
                    return Err("history retrieval cancelled".into());
                }
                return result.map_err(|_| HistoryRetrievalError::from("history authentication is unavailable"))?;
            }
            () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
        }
    }
}

fn history_enabled_config(
    config: Result<bcode_config::BcodeConfig, bcode_config::ConfigError>,
    profile: &str,
) -> Result<bcode_config::BcodeConfig, HistoryRetrievalError> {
    let config =
        config.map_err(|_| HistoryRetrievalError::from("history configuration is unavailable"))?;
    if !config.session_import.chatgpt_sync_enabled(profile) {
        return Err("history synchronization is disabled for this profile".into());
    }
    Ok(config)
}

fn validate_history_page(
    page: &bcode_model::ListHistoryPageResponse,
    offset: u64,
    limit: u16,
) -> Result<(), HistoryRetrievalError> {
    let mut identities = std::collections::BTreeSet::new();
    if page.schema_version != 1
        || limit == 0
        || page.entries.len() > usize::from(limit)
        || page.next_offset.is_some_and(|next| next <= offset)
        || (page.entries.is_empty() && page.next_offset.is_some())
        || page.entries.iter().any(|entry| {
            entry.conversation_id.trim().is_empty()
                || !identities.insert(&entry.conversation_id)
                || entry
                    .updated_at
                    .is_some_and(|timestamp| !timestamp.is_finite() || timestamp < 0.0)
        })
    {
        return Err("history provider returned an incompatible page".into());
    }
    Ok(())
}

fn decode_history_response<E>(
    response: bcode_plugin_sdk::ServiceResponse,
) -> Result<E::Response, HistoryRetrievalError>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
    E::Response: bcode_model::ValidateContract,
{
    if let Some(error) = response.error {
        let retry_after_seconds = if error.code == "history_rate_limited" {
            serde_json::from_str::<bcode_model::HistoryRateLimitDetails>(&error.message)
                .ok()
                .filter(|details| details.schema_version == 1)
                .and_then(|details| details.retry_after_seconds)
        } else {
            None
        };
        return Err(HistoryRetrievalError {
            message: history_retrieval_error(&bcode_plugin::PluginServiceCallError::Service {
                code: error.code,
                message: String::new(),
            }),
            retry_after_seconds,
        });
    }
    let response = bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response.payload)
        .map_err(|_| HistoryRetrievalError::from("history provider response is incompatible"))?;
    bcode_model::ValidateContract::validate_contract(&response)
        .map_err(|_| HistoryRetrievalError::from("history provider response is incompatible"))?;
    Ok(response)
}

fn history_retrieval_error(error: &bcode_plugin::PluginServiceCallError) -> &'static str {
    use bcode_plugin::PluginServiceCallError;
    match error {
        PluginServiceCallError::Service { code, .. } => match code.as_str() {
            "cancelled" | "history_cancelled" => "history retrieval cancelled",
            "history_refresh_required" => "history credentials require provider-owned refresh",
            "history_auth_required" => "history authentication required; reconnect this profile",
            "history_profile_required" => "history requires an explicit compatible auth profile",
            "history_access_denied" => "history access denied for this profile",
            "history_access_challenge" => "history access requires an upstream challenge",
            "history_rate_limited" => "history rate limited; retry later",
            "history_not_found" => "remote history unavailable; retain imported history",
            "history_transient" => "temporary history transport or server failure; retry later",
            "history_too_large" => "history exceeds retrieval budget; import remains incomplete",
            "history_incomplete" => "history generation is incomplete; retry retrieval later",
            "history_decode_failed" | "history_revision_failed" => {
                "history conversion failed; import remains incomplete"
            }
            "history_incompatible_response" | "history_unsupported_version" => {
                "history provider response is incompatible"
            }
            "history_invalid_request" => "history request is invalid",
            "unsupported_operation" => "history retrieval is unsupported by this provider",
            _ => "history provider retrieval failed",
        },
        PluginServiceCallError::ResponseDecode(_) => "history provider response is incompatible",
        PluginServiceCallError::RequestEncode(_) => "history request could not be encoded",
        PluginServiceCallError::Invoke(_) => "history provider invocation failed",
    }
}

fn validate_history_snapshot(
    snapshot: &bcode_session_import::ImportableHistorySnapshot,
    conversation_id: &str,
    selected_node: Option<&str>,
) -> Result<(), &'static str> {
    let mut event_ids = std::collections::BTreeSet::new();
    if snapshot.schema_version != 1
        || snapshot.conversation_id != conversation_id
        || snapshot.revision_id.trim().is_empty()
        || snapshot.selected_node.trim().is_empty()
        || snapshot.events.iter().any(|event| {
            !matches!(
                event.kind,
                ImportableSessionEventKind::UserMessage { .. }
                    | ImportableSessionEventKind::AssistantMessage { .. }
            ) || event
                .external_event_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty() || !event_ids.insert(id))
        })
        || snapshot
            .message_metadata
            .keys()
            .any(|id| !event_ids.contains(id.as_str()))
        || selected_node.is_some_and(|node| node != snapshot.selected_node)
    {
        return Err("history provider returned an incompatible snapshot");
    }
    Ok(())
}

async fn all_cached_sessions(state: &ServerState) -> Vec<bcode_session_models::SessionSummary> {
    state.sessions.all_session_summaries().await
}

/// Stable synthetic ID for an external session while it is still importable.
#[must_use]
pub fn external_session_id(source_id: &str, external_session_id: &str) -> SessionId {
    let mut hasher = Sha256::new();
    hasher.update(b"bcode external session");
    hasher.update(source_id.as_bytes());
    hasher.update([0]);
    hasher.update(external_session_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    SessionId(Uuid::from_bytes(bytes))
}

fn imported_session_event_kind(
    event: ImportableSessionEventKind,
    compacted_through_sequence: &mut u64,
) -> SessionEventKind {
    match event {
        ImportableSessionEventKind::UserMessage { text } => SessionEventKind::UserMessage {
            client_id: ClientId::new(),
            text,
            admission: bcode_session_models::TurnAdmissionMetadata::default(),
        },
        ImportableSessionEventKind::AssistantMessage { text } => {
            SessionEventKind::AssistantMessage { text }
        }
        ImportableSessionEventKind::AssistantReasoningMessage { text } => {
            SessionEventKind::AssistantReasoningMessage { text }
        }
        ImportableSessionEventKind::ToolCallRequested {
            tool_call_id,
            tool_name,
            arguments_json,
        } => SessionEventKind::ToolCallRequested {
            tool_call_id,
            producer_plugin_id: None,
            tool_name,
            arguments_json,
            working_directory: None,
        },
        ImportableSessionEventKind::ToolCallFinished {
            tool_call_id,
            result,
            is_error,
        } => SessionEventKind::ToolInvocationResultRecorded {
            record: bcode_session_models::ToolInvocationResultRecord {
                invocation_id: tool_call_id,
                model_output: result.clone(),
                is_error,
                presentation: None,
                result: Some(bcode_session_models::ToolInvocationResult::Text { text: result }),
                content: Vec::new(),
            },
        },
        ImportableSessionEventKind::ModelUsage {
            input_tokens,
            output_tokens,
            total_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
            reasoning_tokens,
        } => SessionEventKind::ModelUsage {
            turn_id: "imported".to_owned(),
            usage: bcode_session_models::SessionTokenUsage {
                input_tokens,
                output_tokens,
                total_tokens,
                cached_input_tokens,
                cache_write_input_tokens,
                reasoning_tokens,
                ..bcode_session_models::SessionTokenUsage::default()
            },
        },
        ImportableSessionEventKind::ModelChanged { provider, model } => {
            // Imported history carries no selection provenance, so treat it as a resolved default
            // rather than inferring a deliberate in-session choice.
            SessionEventKind::ModelChanged {
                provider,
                model,
                selection_source: bcode_session_models::ModelSelectionSource::ConfigDefault,
                external_auth_binding: None,
                account_reference: None,
                execution_fingerprint: None,
            }
        }
        ImportableSessionEventKind::AgentChanged { agent_id } => {
            SessionEventKind::AgentChanged { agent_id }
        }
        ImportableSessionEventKind::ContextCompacted { summary } => {
            *compacted_through_sequence = compacted_through_sequence.saturating_add(1);
            SessionEventKind::ContextCompacted {
                summary,
                compacted_through_sequence: *compacted_through_sequence,
            }
        }
        ImportableSessionEventKind::SystemMessage { text } => {
            SessionEventKind::SystemMessage { text }
        }
    }
}

/// Warning code: an earlier version made the import, which may be incomplete or wrong.
const UNVERIFIED_IMPORT_CODE: &str = "unverified_earlier_import";
/// Warning code: whether an earlier import is complete could not be checked now.
const UNCHECKED_IMPORT_CODE: &str = "unchecked_earlier_import";
/// Warning code: the conversation's last agent does not exist in Bcode.
const UNKNOWN_AGENT_CODE: &str = "unknown_agent";

/// Why an explicit import failed.
///
/// Codes are stable. A failed import leaves no session behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    /// Stable failure code.
    pub code: &'static str,
    /// Secret-safe detail.
    pub message: String,
}

impl ImportError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl From<super::plugin_operations::PublicPluginError> for ImportError {
    fn from(error: super::plugin_operations::PublicPluginError) -> Self {
        Self::new(error.code, error.message)
    }
}

/// Import an external session by source/external id.
///
/// An earlier import is returned without reading the source again.
///
/// # Errors
///
/// * `session_import_configuration_unavailable` or `session_import_disabled` by configuration.
/// * `unknown_import_source` when no enabled plugin advertises `source_id`.
/// * `external_session_not_found` when the source does not list the session as available.
/// * `session_import_load_failed` when the source cannot read the session.
/// * the errors [`import_session_file`] lists for the catalog and for canonical creation.
pub async fn import_external_session(
    state: &ServerState,
    source_id: &str,
    external_session_id: &str,
    fallback_working_directory: &Path,
) -> Result<(SessionId, Vec<ImportWarning>), ImportError> {
    let config_paths = bcode_config::default_config_paths_from(fallback_working_directory);
    require_import_enabled(bcode_config::load_config_from_paths(&config_paths))?;
    let _serialized = serialize_imports(state).await?;
    if let Some(existing) = earlier_import(state, source_id, external_session_id).await {
        let warnings = unverified_import_warning(&existing).into_iter().collect();
        return Ok((existing.id, warnings));
    }
    let importable = load_listed_session(state, source_id, external_session_id).await?;
    create_import(state, importable, fallback_working_directory, None).await
}

/// Import one source-owned file the caller names, such as an SDK JSON conversation.
///
/// `external_session_id` names the session when the file holds several. The source plugin reads
/// the file without changing it. Importing the same external session again with identical content
/// returns the existing canonical session; different content under the same external session id
/// is a conflict and nothing is merged. Returns the session id, the warnings and whether a new
/// session was created.
///
/// # Errors
///
/// * `session_import_disabled` when import is turned off.
/// * `unknown_import_source` when no enabled plugin advertises `source_id`.
/// * `invalid_import_path` when `path` is not an absolute path to a file.
/// * `session_import_session_required` when the file holds several sessions and none was named;
///   the message lists them.
/// * `session_import_load_failed` when the plugin cannot read or decode the file.
/// * `session_import_invalid_source` when the plugin answers for another source, file or session.
/// * `session_import_conflict` when the external session was imported with other content.
/// * `session_import_incomplete` when an import by an earlier version stopped before all of its
///   events were written; that session must be deleted before importing again.
/// * `session_import_catalog_unavailable` when the session catalog cannot be loaded, so an
///   earlier import of the same conversation cannot be ruled out.
/// * `session_origin_invalid` or `session_import_failed` when canonical creation fails.
pub async fn import_session_file(
    state: &ServerState,
    source_id: &str,
    path: &Path,
    external_session_id: Option<&str>,
    fallback_working_directory: &Path,
    origin: Option<bcode_session_models::SessionOrigin>,
) -> Result<(SessionId, Vec<ImportWarning>, bool), ImportError> {
    if !state.startup_config.session_import.enabled {
        return Err(import_disabled());
    }
    if !path.is_absolute() || !path.is_file() {
        return Err(ImportError::new(
            "invalid_import_path",
            "the import file must be an existing absolute path",
        ));
    }
    let importable = load_session_file(state, source_id, path, external_session_id).await?;
    let digest = import_content_digest(&importable.events)?;
    let _serialized = serialize_imports(state).await?;
    let external_id = &importable.summary.external_session_id;
    if let Some(existing) = earlier_import(state, source_id, external_id).await {
        require_same_content(&existing, &digest, external_id)?;
        let events = importable.events.len();
        let warnings = match imported_events_complete(state, existing.id, events).await {
            Ok(true) => Vec::new(),
            Ok(false) => {
                return Err(ImportError::new(
                    "session_import_incomplete",
                    format!(
                        "session {} holds an import of this conversation that stopped before all of its events were written; delete it and import again",
                        existing.id
                    ),
                ));
            }
            // It says nothing about the import, which can be fine: another daemon may own it.
            Err(error) => {
                tracing::warn!(session_id = %existing.id, %error, "an earlier import could not be read");
                vec![ImportWarning::new(
                    UNCHECKED_IMPORT_CODE,
                    format!(
                        "session {} already holds this conversation; it could not be read now to check that it is complete",
                        existing.id
                    ),
                )]
            }
        };
        return Ok((existing.id, warnings, false));
    }
    let (session_id, warnings) =
        create_import(state, importable, fallback_working_directory, origin).await?;
    Ok((session_id, warnings, true))
}

/// Let one import run at a time, against the fully loaded catalog: an earlier import of the same
/// conversation is then always found, so it is never created twice.
async fn serialize_imports(
    state: &ServerState,
) -> Result<tokio::sync::MutexGuard<'_, ()>, ImportError> {
    let serialized = state.session_imports.lock().await;
    state.sessions.wait_catalog_loaded().await.map_err(|_| {
        ImportError::new(
            "session_import_catalog_unavailable",
            "the session catalog could not be loaded, so an earlier import of this conversation cannot be ruled out",
        )
    })?;
    Ok(serialized)
}

/// Find the earlier import of one external session.
///
/// Earlier versions could import a session twice. One whose content is recorded then wins.
async fn earlier_import(
    state: &ServerState,
    source_id: &str,
    external_session_id: &str,
) -> Option<SessionSummary> {
    let mut found = None;
    for session in all_cached_sessions(state).await {
        let Some(import) = session.import.as_ref().filter(|import| {
            import.source_id == source_id && import.external_session_id == external_session_id
        }) else {
            continue;
        };
        if import.content_digest.is_some() {
            return Some(session);
        }
        found = found.or(Some(session));
    }
    found
}

/// Whether all `event_count` imported events follow the import record of `session_id`.
///
/// Imported events are written in order right after the import record, so the import is
/// complete exactly when the last of them exists. Two bounded reads; nothing is replayed.
///
/// # Errors
///
/// Returns an error when the session cannot be read, for example while another daemon owns it.
async fn imported_events_complete(
    state: &ServerState,
    session_id: SessionId,
    event_count: usize,
) -> Result<bool, bcode_session::SessionError> {
    let prefix = state
        .sessions
        .session_events_range(session_id, 0, u64::MAX, 3)
        .await?;
    let Some(imported) = prefix
        .iter()
        .find(|event| matches!(event.kind, SessionEventKind::SessionImported { .. }))
        .map(|event| event.sequence)
    else {
        return Ok(false);
    };
    let last = imported.saturating_add(u64::try_from(event_count).unwrap_or(u64::MAX));
    let events = state
        .sessions
        .session_events_range(session_id, last, last, 1)
        .await?;
    Ok(events.iter().any(|event| event.sequence == last))
}

/// What to know about an import from the list that an earlier version made.
///
/// Those versions did not record the content of such an import. Only the sources they could
/// import event by event are concerned; every other import was stored at once.
fn unverified_import_warning(session: &SessionSummary) -> Option<ImportWarning> {
    let import = session.import.as_ref()?;
    if import.content_digest.is_some() {
        return None;
    }
    let fault = match import.source_id.as_str() {
        "opencode" => "shows your prompts as replies and may be cut short",
        "pi" => "may be cut short",
        _ => return None,
    };
    Some(ImportWarning::new(
        UNVERIFIED_IMPORT_CODE,
        format!(
            "session {} was imported by an earlier version of Bcode, so its history {fault}; it was not changed. To replace it, delete it and import again; anything added to it in Bcode is lost",
            session.id
        ),
    ))
}

fn require_same_content(
    session: &SessionSummary,
    digest: &str,
    external_session_id: &str,
) -> Result<(), ImportError> {
    let recorded = session
        .import
        .as_ref()
        .and_then(|import| import.content_digest.as_deref());
    if recorded == Some(digest) {
        return Ok(());
    }
    let difference = if recorded.is_some() {
        "with different content"
    } else {
        "from an earlier version of Bcode that did not record its content"
    };
    Err(ImportError::new(
        "session_import_conflict",
        format!(
            "session {} already holds external session {external_session_id} {difference}; nothing was merged. To replace it, delete it and import again",
            session.id
        ),
    ))
}

/// Create the canonical session of a loaded external session.
async fn create_import(
    state: &ServerState,
    importable: ImportableSession,
    fallback_working_directory: &Path,
    origin: Option<bcode_session_models::SessionOrigin>,
) -> Result<(SessionId, Vec<ImportWarning>), ImportError> {
    let digest = import_content_digest(&importable.events)?;
    let ImportableSession {
        summary,
        mut events,
        mut warnings,
    } = importable;
    if let Some(warning) = select_known_agent(state, &mut events).await {
        warnings.push(warning);
    }
    let name = summary
        .title
        .or_else(|| Some(summary.external_session_id.clone()));
    let working_directory = summary
        .working_directory
        .map_or_else(|| fallback_working_directory.to_path_buf(), PathBuf::from);
    let session = state
        .sessions
        .import_session_with_origin(
            name,
            working_directory,
            SessionImportSummary {
                content_digest: Some(digest),
                source_id: summary.source_id,
                source_display_name: summary.source_display_name,
                external_session_id: summary.external_session_id,
                imported_at_ms: current_unix_millis(),
            },
            canonical_events(events, &summary.locator),
            origin,
        )
        .await
        .map_err(|error| match error {
            bcode_session::SessionError::InvalidOrigin(error) => {
                ImportError::new("session_origin_invalid", error.to_string())
            }
            error => {
                tracing::warn!(%error, "session import failed");
                ImportError::new(
                    "session_import_failed",
                    "the import failed and left no session; import again to retry",
                )
            }
        })?;
    Ok((session.id, warnings))
}

/// Continue with Bcode's default agent when the conversation's last agent does not exist here.
async fn select_known_agent(
    state: &ServerState,
    events: &mut Vec<ImportableSessionEvent>,
) -> Option<ImportWarning> {
    let last = events.iter().rev().find_map(|event| match &event.kind {
        ImportableSessionEventKind::AgentChanged { agent_id } => Some(agent_id.clone()),
        _ => None,
    })?;
    if super::resolve_agent_id(state, &last).await.is_some() {
        return None;
    }
    let agent_id = super::default_agent_id(&super::list_profiles(state, None).await);
    let warning = ImportWarning::new(
        UNKNOWN_AGENT_CODE,
        format!("Bcode has no agent `{last}`; the session continues with `{agent_id}`"),
    );
    events.push(ImportableSessionEvent {
        external_event_id: None,
        timestamp_ms: None,
        kind: ImportableSessionEventKind::AgentChanged { agent_id },
    });
    Some(warning)
}

/// Convert source events into canonical events with provenance.
fn canonical_events(
    events: Vec<ImportableSessionEvent>,
    locator: &str,
) -> Vec<(SessionEventKind, Option<SessionEventProvenance>)> {
    let mut call_ids = ImportedCallIds::default();
    let mut compacted_through_sequence = 0;
    events
        .into_iter()
        .map(|mut event| {
            let provenance = import_event_provenance(&event, locator);
            call_ids.make_unique(&mut event.kind);
            let kind = imported_session_event_kind(event.kind, &mut compacted_through_sequence);
            (kind, provenance)
        })
        .collect()
}

/// Tool call ids of one import. A session holds each id once, but some providers count calls
/// from the start in every reply. The suffix keeps to the characters every provider accepts.
#[derive(Default)]
struct ImportedCallIds {
    used: std::collections::BTreeSet<String>,
    /// Source id to the number of its requests and the id of the latest.
    latest: std::collections::BTreeMap<String, (u64, String)>,
}

impl ImportedCallIds {
    fn make_unique(&mut self, kind: &mut ImportableSessionEventKind) {
        match kind {
            ImportableSessionEventKind::ToolCallRequested { tool_call_id, .. } => {
                let (requests, latest) = self.latest.entry(tool_call_id.clone()).or_default();
                *requests += 1;
                let mut unique = if *requests == 1 {
                    tool_call_id.clone()
                } else {
                    format!("{tool_call_id}_{requests}")
                };
                while !self.used.insert(unique.clone()) {
                    *requests += 1;
                    unique = format!("{tool_call_id}_{requests}");
                }
                latest.clone_from(&unique);
                *tool_call_id = unique;
            }
            ImportableSessionEventKind::ToolCallFinished { tool_call_id, .. } => {
                if let Some((_, latest)) = self.latest.get(tool_call_id) {
                    tool_call_id.clone_from(latest);
                }
            }
            _ => {}
        }
    }
}

/// Load a session its source lists as available.
async fn load_listed_session(
    state: &ServerState,
    source_id: &str,
    external_session_id: &str,
) -> Result<ImportableSession, ImportError> {
    let plugin_id = import_source_plugin(state, source_id).await?;
    let load_failed = |error: PluginServiceCallError| {
        tracing::warn!(source_id, %error, "external session could not be loaded");
        ImportError::new(
            "session_import_load_failed",
            "the import source could not read the session",
        )
    };
    let discovery = provider_discover(
        state,
        &plugin_id,
        DiscoverImportableSessionsRequest {
            source_id: Some(source_id.to_owned()),
            ..Default::default()
        },
    )
    .await
    .map_err(load_failed)?;
    let summary = discovery
        .sessions
        .into_iter()
        .find(|summary| {
            summary.status == bcode_session_import::ImportableSessionStatus::Available
                && summary.source_id == source_id
                && summary.external_session_id == external_session_id
        })
        .ok_or_else(|| {
            ImportError::new(
                "external_session_not_found",
                "external session was not found",
            )
        })?;
    let importable = provider_load(
        state,
        &plugin_id,
        LoadImportableSessionRequest {
            source_id: summary.source_id,
            external_session_id: summary.external_session_id,
            locator: summary.locator.clone(),
        },
    )
    .await
    .map_err(load_failed)?;
    require_answer(
        &importable,
        source_id,
        &summary.locator,
        Some(external_session_id),
    )?;
    Ok(importable)
}

/// Ask the source's plugin to read one named file.
async fn load_session_file(
    state: &ServerState,
    source_id: &str,
    path: &Path,
    external_session_id: Option<&str>,
) -> Result<ImportableSession, ImportError> {
    let plugin_id = import_source_plugin(state, source_id).await?;
    let locator = path.to_string_lossy().into_owned();
    let importable = provider_load(
        state,
        &plugin_id,
        LoadImportableSessionRequest {
            source_id: source_id.to_owned(),
            external_session_id: external_session_id.unwrap_or_default().to_owned(),
            locator: locator.clone(),
        },
    )
    .await
    .map_err(|error| match error {
        PluginServiceCallError::Service { code, message }
            if code == bcode_session_import::SESSION_REQUIRED_CODE =>
        {
            ImportError::new("session_import_session_required", message)
        }
        error => ImportError::new("session_import_load_failed", error.to_string()),
    })?;
    require_answer(&importable, source_id, &locator, external_session_id)?;
    Ok(importable)
}

async fn import_source_plugin(state: &ServerState, source_id: &str) -> Result<String, ImportError> {
    import_source_routes(state)
        .await?
        .remove(source_id)
        .map(|(plugin_id, _)| plugin_id)
        .ok_or_else(|| {
            ImportError::new(
                "unknown_import_source",
                "session import source is unknown or disabled",
            )
        })
}

/// Refuse an answer for another source, file or session than was asked for.
fn require_answer(
    importable: &ImportableSession,
    source_id: &str,
    locator: &str,
    external_session_id: Option<&str>,
) -> Result<(), ImportError> {
    let summary = &importable.summary;
    if summary.source_id != source_id
        || summary.locator != locator
        || summary.external_session_id.is_empty()
        || external_session_id.is_some_and(|id| id != summary.external_session_id)
    {
        return Err(ImportError::new(
            "session_import_invalid_source",
            "the importer answered for another source, file or session",
        ));
    }
    Ok(())
}

/// Digest of normalized import events, used to tell identical re-imports from conflicts.
fn import_content_digest(
    events: &[bcode_session_import::ImportableSessionEvent],
) -> Result<String, ImportError> {
    let encoded = serde_json::to_vec(events)
        .map_err(|error| ImportError::new("session_import_load_failed", error.to_string()))?;
    Ok(Sha256::digest(encoded)
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            use std::fmt::Write as _;
            let _ = write!(text, "{byte:02x}");
            text
        }))
}

fn import_event_provenance(
    event: &ImportableSessionEvent,
    locator: &str,
) -> Option<SessionEventProvenance> {
    (event.external_event_id.is_some() || event.timestamp_ms.is_some() || !locator.is_empty()).then(
        || SessionEventProvenance {
            source_event_id: event.external_event_id.clone(),
            source_timestamp_ms: event.timestamp_ms,
            source_locator: (!locator.is_empty()).then(|| locator.to_owned()),
        },
    )
}

fn import_disabled() -> ImportError {
    ImportError::new("session_import_disabled", "session import is disabled")
}

fn require_import_enabled(
    config: Result<bcode_config::BcodeConfig, bcode_config::ConfigError>,
) -> Result<(), ImportError> {
    let config = config.map_err(|_| {
        ImportError::new(
            "session_import_configuration_unavailable",
            "session import configuration is unavailable; fix configuration before retrying",
        )
    })?;
    if config.session_import.enabled {
        Ok(())
    } else {
        Err(import_disabled())
    }
}

const fn import_service_error(
    code: &'static str,
    message: &'static str,
) -> super::plugin_operations::PublicPluginError {
    super::plugin_operations::PublicPluginError { code, message }
}

type ImportSourceRoutes =
    std::collections::BTreeMap<String, (String, bcode_session_import::ImportSourceInfo)>;

/// Decode one aggregated session-import request as endpoint `E`'s checked frame.
fn decode_import_request<E>(
    payload: &[u8],
) -> Result<E::Request, super::plugin_operations::PublicPluginError>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
    E::Request: serde::de::DeserializeOwned,
{
    let invalid = || import_service_error("invalid_request", "invalid session import request");
    if payload.len() > 256 * 1024 {
        return Err(invalid());
    }
    bcode_plugin_sdk::decode_endpoint_request::<E>(&bcode_plugin_sdk::ServiceRequest {
        interface_id: E::INTERFACE_ID.as_str().to_owned(),
        operation: E::OPERATION.as_str().to_owned(),
        payload: payload.to_vec(),
    })
    .map_err(|_| invalid())
}

fn validate_discovery_request(
    request: &DiscoverImportableSessionsRequest,
) -> Result<(), super::plugin_operations::PublicPluginError> {
    if request.source_id.as_ref().is_some_and(|source| {
        source.is_empty() || source.len() > 256 || source.chars().any(char::is_control)
    }) {
        return Err(import_service_error(
            "invalid_request",
            "invalid session import request",
        ));
    }
    Ok(())
}

fn configured_import_source_enabled(
    policy: &bcode_config::SessionImportConfig,
    source: &str,
) -> bool {
    policy.enabled
        && match source {
            "pi" => policy.pi.enabled,
            "opencode" => policy.opencode.enabled,
            "claude-code" => policy.claude_code.enabled,
            "codex" => policy.codex.enabled,
            _ => true,
        }
}

async fn import_source_routes(
    state: &ServerState,
) -> Result<ImportSourceRoutes, super::plugin_operations::PublicPluginError> {
    let config = &state.startup_config;
    let mut routes = std::collections::BTreeMap::new();
    if !config.session_import.enabled {
        return Ok(routes);
    }
    for plugin_id in import_providers(state) {
        let response = provider_sources(state, &plugin_id).await.map_err(|_| {
            import_service_error(
                "session_import_unavailable",
                "session import source discovery failed",
            )
        })?;
        for source in response.sources {
            if !configured_import_source_enabled(&config.session_import, &source.source_id) {
                continue;
            }
            if routes.len() >= 256 {
                return Err(import_service_error(
                    "session_import_response_limit",
                    "session import source response exceeds the public response budget",
                ));
            }
            if source.source_id.is_empty()
                || routes
                    .insert(source.source_id.clone(), (plugin_id.clone(), source))
                    .is_some()
            {
                return Err(import_service_error(
                    "session_import_ambiguous_source",
                    "session import source ownership is invalid or ambiguous",
                ));
            }
        }
    }
    Ok(routes)
}

/// Import-owned aggregation over advertised source identities; generic plugin routing is unchanged.
///
/// Requests and responses are the generated session-import contract's frames; the
/// aggregated service answers for every enabled source as one provider would.
///
/// # Errors
/// Rejects unknown operations, malformed requests, unavailable or ambiguous source ownership.
pub async fn call_import_service(
    state: &ServerState,
    operation: &str,
    payload: &[u8],
) -> Result<
    super::plugin_operations::PluginServiceOperationResult,
    super::plugin_operations::PublicPluginError,
> {
    if operation == contract::OP_LIST_SOURCES.as_str() {
        decode_import_request::<contract::client::ListSourcesEndpoint>(payload)?;
        let routes = import_source_routes(state).await?;
        return encode_import_service_response::<contract::client::ListSourcesEndpoint>(
            &ListImportSourcesResponse {
                sources: routes.into_values().map(|(_, source)| source).collect(),
            },
        );
    }
    if operation == contract::OP_DISCOVER_SESSIONS.as_str() {
        let request =
            decode_import_request::<contract::client::DiscoverSessionsEndpoint>(payload)?.request;
        validate_discovery_request(&request)?;
        let routes = import_source_routes(state).await?;
        return encode_import_service_response::<contract::client::DiscoverSessionsEndpoint>(&Ok(
            aggregate_discovery(state, &routes, &request).await?,
        ));
    }
    if operation == contract::OP_LOAD_SESSION.as_str() {
        let request =
            decode_import_request::<contract::client::LoadSessionEndpoint>(payload)?.request;
        if request.source_id.is_empty()
            || request.external_session_id.is_empty()
            || request.locator.is_empty()
        {
            return Err(import_service_error(
                "invalid_request",
                "invalid session import request",
            ));
        }
        let routes = import_source_routes(state).await?;
        let (plugin_id, _) = routes.get(&request.source_id).ok_or_else(|| {
            import_service_error(
                "unknown_import_source",
                "session import source is unknown or disabled",
            )
        })?;
        // The provider answers the caller's own frame.
        return super::plugin_operations::invoke_service(
            state,
            plugin_id,
            contract::INTERFACE_ID_STR,
            operation.to_owned(),
            payload.to_vec(),
        )
        .await;
    }
    Err(import_service_error(
        "unsupported_operation",
        "unsupported aggregated session import operation",
    ))
}

/// Ask the selected sources for their sessions.
///
/// A source that fails is skipped and reported by a row with the status `Unavailable`.
///
/// # Errors
/// Rejects an unknown source and a provider that answers for a source it does not own. A failure
/// is an error only when the request names the source.
async fn aggregate_discovery(
    state: &ServerState,
    routes: &ImportSourceRoutes,
    request: &DiscoverImportableSessionsRequest,
) -> Result<DiscoverImportableSessionsResponse, super::plugin_operations::PublicPluginError> {
    let selected = if let Some(source_id) = &request.source_id {
        let (plugin_id, _) = routes.get(source_id).ok_or_else(|| {
            import_service_error(
                "unknown_import_source",
                "session import source is unknown or disabled",
            )
        })?;
        std::collections::BTreeSet::from([plugin_id.clone()])
    } else {
        routes
            .values()
            .map(|(plugin_id, _)| plugin_id.clone())
            .collect()
    };
    let mut sessions = Vec::new();
    for plugin_id in selected {
        let Ok(discovery) = provider_discover(state, &plugin_id, request.clone()).await else {
            if request.source_id.is_some() {
                return Err(import_service_error(
                    "session_import_unavailable",
                    "session import discovery failed",
                ));
            }
            tracing::warn!(%plugin_id, "import discovery skipped a source that failed");
            sessions.extend(
                routes
                    .values()
                    .filter(|(owner, _)| owner == &plugin_id)
                    .map(|(_, source)| unavailable_source(source)),
            );
            continue;
        };
        for session in discovery.sessions {
            if routes
                .get(&session.source_id)
                .is_none_or(|(owner, _)| owner != &plugin_id)
            {
                return Err(import_service_error(
                    "session_import_invalid_source",
                    "provider returned an unowned import source",
                ));
            }
            if request
                .source_id
                .as_ref()
                .is_none_or(|source| source == &session.source_id)
            {
                sessions.push(session);
            }
        }
    }
    Ok(DiscoverImportableSessionsResponse {
        sessions: newest_within_budget(sessions, request.include_diagnostics),
    })
}

/// The row that reports a source whose discovery failed, without the provider's own message.
fn unavailable_source(
    source: &bcode_session_import::ImportSourceInfo,
) -> bcode_session_import::ImportableSessionSummary {
    source_report(
        &source.source_id,
        &source.display_name,
        "unavailable",
        bcode_session_import::ImportableSessionStatus::Unavailable,
        bcode_session_import::ImportWarning::new(
            "source_unavailable",
            format!("{} sessions could not be read", source.display_name),
        ),
    )
}

/// A row that tells something about a source and is not a session.
fn source_report(
    source_id: &str,
    source_display_name: &str,
    kind: &str,
    status: bcode_session_import::ImportableSessionStatus,
    warning: bcode_session_import::ImportWarning,
) -> bcode_session_import::ImportableSessionSummary {
    bcode_session_import::ImportableSessionSummary {
        source_id: source_id.to_owned(),
        source_display_name: source_display_name.to_owned(),
        external_session_id: format!("diagnostic:{kind}"),
        locator: String::new(),
        title: Some(warning.message.clone()),
        working_directory: None,
        created_at_ms: None,
        updated_at_ms: None,
        message_count: None,
        status,
        warnings: vec![warning],
    }
}

/// Keep the newest sessions that fit the public response budget.
///
/// Other agents can hold thousands of sessions, and one such source must not make discovery fail
/// for all. A session that is left out can still be imported by its id. With diagnostics, a row
/// says how many were left out.
fn newest_within_budget(
    mut sessions: Vec<bcode_session_import::ImportableSessionSummary>,
    include_diagnostics: bool,
) -> Vec<bcode_session_import::ImportableSessionSummary> {
    use bcode_session_import::ImportableSessionStatus;
    /// Leaves room for the omission row and the response's own framing.
    const MAX_SUMMARY_BYTES: usize = 240 * 1024;
    const MAX_SESSIONS: usize = 1023;

    // Diagnostic rows come first, so that they are never the ones left out.
    sessions.sort_by_key(|session| {
        (
            session.status == ImportableSessionStatus::Available,
            std::cmp::Reverse(session.updated_at_ms),
        )
    });
    let mut bytes = 0_usize;
    let kept = sessions
        .iter()
        .take(MAX_SESSIONS)
        .take_while(|session| {
            // JSON is never smaller than the response encoding of the same summary.
            bytes = bytes.saturating_add(
                serde_json::to_vec(session).map_or(MAX_SUMMARY_BYTES, |json| json.len()),
            );
            bytes <= MAX_SUMMARY_BYTES
        })
        .count();
    let omitted = sessions.split_off(kept);
    if let Some(first) = omitted.first() {
        tracing::warn!(
            omitted = omitted.len(),
            "import discovery returned only the newest sessions"
        );
        if include_diagnostics {
            let message = format!(
                "{} older session(s) are not listed; import them by id",
                omitted.len()
            );
            sessions.push(source_report(
                &first.source_id,
                &first.source_display_name,
                "omitted",
                ImportableSessionStatus::Diagnostic,
                bcode_session_import::ImportWarning::counted(
                    "omitted_sessions",
                    message,
                    u64::try_from(omitted.len()).unwrap_or(u64::MAX),
                ),
            ));
        }
    }
    sessions
}

fn encode_import_service_response<E>(
    response: &E::Response,
) -> Result<
    super::plugin_operations::PluginServiceOperationResult,
    super::plugin_operations::PublicPluginError,
>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
    E::Response: serde::Serialize,
{
    let response = bcode_plugin_sdk::endpoint_response::<E>(response);
    if response.error.is_some() {
        return Err(import_service_error(
            "session_import_invalid_response",
            "session import response could not be encoded",
        ));
    }
    if response.payload.len() > 256 * 1024 {
        return Err(import_service_error(
            "session_import_response_limit",
            "aggregated session import response exceeds the public response budget",
        ));
    }
    Ok(super::plugin_operations::PluginServiceOperationResult {
        payload: response.payload,
        error: None,
    })
}

/// Resolve a synthetic external session ID into an imported native Bcode session ID.
pub async fn resolve_attach_session_id(
    state: &Arc<ServerState>,
    session_id: SessionId,
    fallback_working_directory: Option<&Path>,
) -> SessionId {
    if state.sessions.session_summary(session_id).await.is_ok() {
        return session_id;
    }
    // Existing native/imported history remains accessible when import is disabled,
    // but resolving a synthetic ID must not invoke discovery before authorization.
    let Some(fallback_working_directory) = fallback_working_directory else {
        return session_id;
    };
    let config_paths = bcode_config::default_config_paths_from(fallback_working_directory);
    if let Err(error) = require_import_enabled(bcode_config::load_config_from_paths(&config_paths))
    {
        tracing::warn!("cannot discover external session: {error}");
        return session_id;
    }
    let Some((source_id, external_session_id)) =
        external_parts_from_session_id(state, session_id).await
    else {
        return session_id;
    };
    match import_external_session(
        state,
        &source_id,
        &external_session_id,
        fallback_working_directory,
    )
    .await
    {
        Ok((imported_session_id, warnings)) => {
            if let Ok(session) = state.sessions.session_summary(imported_session_id).await {
                state.session_catalog.upsert_native_session(session).await;
            }
            if !warnings.is_empty() {
                tracing::warn!(
                    "imported [{source_id}] session with {} warnings",
                    warnings.len()
                );
                for warning in warnings {
                    tracing::warn!("import warning: {}: {}", warning.code, warning.message);
                }
            }
            imported_session_id
        }
        Err(error) => {
            tracing::warn!(
                "failed to import external session {source_id}/{external_session_id}: {error}"
            );
            session_id
        }
    }
}

async fn external_parts_from_session_id(
    state: &ServerState,
    session_id: SessionId,
) -> Option<(String, String)> {
    for plugin_id in import_providers(state) {
        let response = provider_discover(
            state,
            &plugin_id,
            DiscoverImportableSessionsRequest::default(),
        )
        .await
        .ok()?;
        for summary in response.sessions {
            if summary.status != bcode_session_import::ImportableSessionStatus::Available {
                continue;
            }
            if external_session_id(&summary.source_id, &summary.external_session_id) == session_id {
                return Some((summary.source_id, summary.external_session_id));
            }
        }
    }
    None
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use bcode_session_import::contract::{self, client};

    /// The checked request frame a generated client sends for endpoint `E`.
    fn frame<E: bmux_plugin_sdk::TypedServiceEndpoint>(request: &E::Request) -> Vec<u8> {
        bmux_plugin_sdk::service_contract::encode(
            E::INTERFACE_ID.as_str(),
            E::SERVICE_CONTRACT,
            &bmux_plugin_sdk::encode_service_message(request).unwrap(),
        )
        .unwrap()
    }

    /// Decode endpoint `E`'s checked response frame.
    fn answer<E: bmux_plugin_sdk::TypedServiceEndpoint>(payload: &[u8]) -> E::Response {
        bmux_plugin_sdk::decode_service_message(
            bmux_plugin_sdk::service_contract::decode_response(payload).unwrap(),
        )
        .unwrap()
    }

    fn discover_frame(source_id: Option<&str>) -> Vec<u8> {
        frame::<client::DiscoverSessionsEndpoint>(&client::DiscoverSessionsRequest {
            request: bcode_session_import::DiscoverImportableSessionsRequest {
                source_id: source_id.map(str::to_owned),
                ..Default::default()
            },
        })
    }

    fn load_frame(source_id: &str, locator: &str) -> Vec<u8> {
        frame::<client::LoadSessionEndpoint>(&client::LoadSessionRequest {
            request: bcode_session_import::LoadImportableSessionRequest {
                source_id: source_id.into(),
                external_session_id: "fixture".into(),
                locator: locator.into(),
            },
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configured_disabled_pi_is_excluded_with_real_provider_loaded() {
        let pi = crate::tests::shared_test_plugin(
            include_str!("../../../plugins/pi-session-import-plugin/bcode-plugin.toml"),
            bcode_pi_session_import_plugin::plugin_definition,
        );
        let mut state = fixture_import_state(
            &[pi],
            std::collections::BTreeSet::from(["bcode.pi-session-import".into()]),
        );
        // Pi still advertises its source. The import application applies resolved policy.
        let advertised = super::provider_sources(&state, "bcode.pi-session-import")
            .await
            .unwrap();
        assert!(
            advertised
                .sources
                .iter()
                .any(|source| source.source_id == "pi")
        );
        state.startup_config.session_import.pi.enabled = false;
        let response = super::call_import_service(
            &state,
            contract::OP_LIST_SOURCES.as_str(),
            &frame::<client::ListSourcesEndpoint>(&()),
        )
        .await
        .unwrap();
        let sources = answer::<client::ListSourcesEndpoint>(&response.payload);
        assert_eq!(
            sources.sources,
            [] as [bcode_session_import::ImportSourceInfo; 0]
        );
        let response = super::call_import_service(
            &state,
            contract::OP_DISCOVER_SESSIONS.as_str(),
            &discover_frame(None),
        )
        .await
        .unwrap();
        let discovery = answer::<client::DiscoverSessionsEndpoint>(&response.payload).unwrap();
        assert_eq!(
            discovery.sessions,
            [] as [bcode_session_import::ImportableSessionSummary; 0]
        );
        for (operation, payload) in [
            (contract::OP_DISCOVER_SESSIONS, discover_frame(Some("pi"))),
            (contract::OP_LOAD_SESSION, load_frame("pi", "fixture")),
        ] {
            assert_eq!(
                super::call_import_service(&state, operation.as_str(), &payload)
                    .await
                    .unwrap_err()
                    .code,
                "unknown_import_source"
            );
        }
        drop(state);
    }

    #[cfg(unix)]
    fn import_definition<P: Plugin + Default>(
        manifest: &'static str,
    ) -> bcode_plugin_sdk::definition::PluginDefinition {
        fixture_definition!(
            P,
            manifest,
            [(
                contract::SERVICE_DESCRIPTOR,
                bcode_session_import::bpdl::SERVICE_PACKAGES
            )]
        )
    }

    /// Provide `session-import/v1` through `$plugin`'s `source()`, which may refuse.
    #[cfg(unix)]
    macro_rules! import_provider {
        ([$($generics:tt)*] $plugin:ty) => {
            #[cfg(unix)]
            impl $($generics)* Plugin for $plugin {
                fn declare(d: &mut Declarations<Self>) {
                    d.provide::<dyn contract::v1::SessionImport>();
                }
            }

            #[cfg(unix)]
            impl $($generics)* contract::v1::SessionImport for $plugin {
                async fn list_sources(
                    &self,
                    _cx: &Call,
                ) -> author::Result<bcode_session_import::ListImportSourcesResponse> {
                    Ok(SessionImportService::list_sources(&Self::source()?).await)
                }

                async fn discover_sessions(
                    &self,
                    _cx: &Call,
                    request: bcode_session_import::DiscoverImportableSessionsRequest,
                ) -> author::Result<
                    Result<
                        bcode_session_import::DiscoverImportableSessionsResponse,
                        bcode_session_import::ImportFailure,
                    >,
                > {
                    Ok(SessionImportService::discover_sessions(&Self::source()?, request).await)
                }

                async fn load_session(
                    &self,
                    _cx: &Call,
                    request: bcode_session_import::LoadImportableSessionRequest,
                ) -> author::Result<
                    Result<
                        bcode_session_import::ImportableSession,
                        bcode_session_import::ImportFailure,
                    >,
                > {
                    Ok(SessionImportService::load_session(&Self::source()?, request).await)
                }
            }
        };
    }

    #[cfg(unix)]
    static IMPORT_FIXTURE_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    #[cfg(unix)]
    #[derive(Default)]
    struct CountingImportFixture;

    #[cfg(unix)]
    impl CountingImportFixture {
        fn source() -> author::Result<FixtureSource> {
            IMPORT_FIXTURE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(author::Error::service(
                "unexpected_call",
                "must not enumerate invalid requests",
            ))
        }
    }

    #[cfg(unix)]
    import_provider!([] CountingImportFixture);

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_import_requests_do_not_enumerate_providers() {
        let bundle = bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/pi-session-import-plugin/bcode-plugin.toml"),
            || {
                import_definition::<CountingImportFixture>(include_str!(
                    "../../../plugins/pi-session-import-plugin/bcode-plugin.toml"
                ))
            },
        );
        let state = fixture_import_state(
            &[bundle],
            std::collections::BTreeSet::from(["bcode.pi-session-import".into()]),
        );
        IMPORT_FIXTURE_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        let unframed = bmux_plugin_sdk::encode_service_message(&client::LoadSessionRequest {
            request: bcode_session_import::LoadImportableSessionRequest {
                source_id: "pi".into(),
                external_session_id: "fixture".into(),
                locator: "fixture-locator".into(),
            },
        })
        .unwrap();
        let empty_locator = load_frame("pi", "");
        for (operation, payload, code) in [
            ("future_operation", b"".as_slice(), "unsupported_operation"),
            (
                contract::OP_LIST_SOURCES.as_str(),
                b"{".as_slice(),
                "invalid_request",
            ),
            (
                contract::OP_DISCOVER_SESSIONS.as_str(),
                b"{".as_slice(),
                "invalid_request",
            ),
            // A request without the contract identity of a generated client.
            (
                contract::OP_LOAD_SESSION.as_str(),
                unframed.as_slice(),
                "invalid_request",
            ),
            (
                contract::OP_LOAD_SESSION.as_str(),
                empty_locator.as_slice(),
                "invalid_request",
            ),
        ] {
            assert_eq!(
                super::call_import_service(&state, operation, payload)
                    .await
                    .unwrap_err()
                    .code,
                code
            );
        }
        assert_eq!(
            IMPORT_FIXTURE_CALLS.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        drop(state);
    }

    #[cfg(unix)]
    fn fixture_import_summary(source: &str) -> bcode_session_import::ImportableSessionSummary {
        bcode_session_import::ImportableSessionSummary {
            source_id: source.into(),
            source_display_name: source.into(),
            external_session_id: "fixture".into(),
            locator: "fixture-locator".into(),
            title: None,
            working_directory: None,
            created_at_ms: None,
            updated_at_ms: None,
            message_count: None,
            status: bcode_session_import::ImportableSessionStatus::Available,
            warnings: vec![],
        }
    }

    /// Replies the fixture conversation holds; enough to stop an import between two of them.
    #[cfg(unix)]
    const FIXTURE_REPLIES: usize = 30;

    /// A conversation whose provider counts tool calls from the start in every reply, held with
    /// an agent Bcode does not have.
    #[cfg(unix)]
    fn fixture_import_events() -> Vec<bcode_session_import::ImportableSessionEvent> {
        let event = |kind| bcode_session_import::ImportableSessionEvent {
            external_event_id: None,
            timestamp_ms: None,
            kind,
        };
        let mut events = vec![
            event(ImportableSessionEventKind::AgentChanged {
                agent_id: "foreign".into(),
            }),
            event(ImportableSessionEventKind::UserMessage {
                text: "question".into(),
            }),
        ];
        for reply in 0..FIXTURE_REPLIES {
            events.extend([
                event(ImportableSessionEventKind::ToolCallRequested {
                    tool_call_id: "call_0".into(),
                    tool_name: "read".into(),
                    arguments_json: "{}".into(),
                }),
                event(ImportableSessionEventKind::ToolCallFinished {
                    tool_call_id: "call_0".into(),
                    result: format!("result {reply}"),
                    is_error: false,
                }),
                event(ImportableSessionEventKind::AssistantMessage {
                    text: format!("reply {reply}"),
                }),
            ]);
        }
        events
    }

    #[cfg(unix)]
    #[derive(Default)]
    struct ImportFixture<const PI: bool, const ADVERTISE_PI: bool = false>;

    /// The fixture source behind the generated providers.
    #[cfg(unix)]
    struct FixtureSource {
        pi: bool,
        advertise_pi: bool,
    }

    #[cfg(unix)]
    type Reply<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

    #[cfg(unix)]
    impl FixtureSource {
        const fn source(&self) -> &'static str {
            if self.pi { "pi" } else { "opencode" }
        }
    }

    #[cfg(unix)]
    impl bcode_session_import::SessionImportService for FixtureSource {
        fn list_sources(&self) -> Reply<'_, bcode_session_import::ListImportSourcesResponse> {
            Box::pin(std::future::ready(
                bcode_session_import::ListImportSourcesResponse {
                    sources: vec![bcode_session_import::ImportSourceInfo {
                        source_id: if self.advertise_pi { "pi" } else { "opencode" }.into(),
                        display_name: "fixture".into(),
                        description: None,
                    }],
                },
            ))
        }

        fn discover_sessions(
            &self,
            _request: bcode_session_import::DiscoverImportableSessionsRequest,
        ) -> Reply<
            '_,
            Result<
                bcode_session_import::DiscoverImportableSessionsResponse,
                bcode_session_import::ImportFailure,
            >,
        > {
            Box::pin(std::future::ready(Ok(
                bcode_session_import::DiscoverImportableSessionsResponse {
                    sessions: vec![fixture_import_summary(self.source())],
                },
            )))
        }

        fn load_session(
            &self,
            _request: bcode_session_import::LoadImportableSessionRequest,
        ) -> Reply<
            '_,
            Result<bcode_session_import::ImportableSession, bcode_session_import::ImportFailure>,
        > {
            Box::pin(std::future::ready(Ok(
                bcode_session_import::ImportableSession {
                    summary: fixture_import_summary(self.source()),
                    events: fixture_import_events(),
                    warnings: vec![],
                },
            )))
        }
    }

    #[cfg(unix)]
    impl<const PI: bool, const ADVERTISE_PI: bool> ImportFixture<PI, ADVERTISE_PI> {
        #[allow(
            clippy::unnecessary_wraps,
            reason = "the provider macro accepts a refusing source"
        )]
        const fn source() -> author::Result<FixtureSource> {
            Ok(FixtureSource {
                pi: PI,
                advertise_pi: PI || ADVERTISE_PI,
            })
        }
    }

    #[cfg(unix)]
    import_provider!(
        [<const PI: bool, const ADVERTISE_PI: bool>] ImportFixture<PI, ADVERTISE_PI>
    );

    /// A failure envelope carrying a plausible success body, which must still fail.
    #[cfg(unix)]
    fn failure_with_a_success_body(
        _call: bmux_plugin_sdk::definition::PluginCallContext,
        context: &bmux_plugin_sdk::NativeServiceContext,
    ) -> bmux_plugin_sdk::definition::PluginFuture<
        'static,
        author::Result<bmux_plugin_sdk::ServiceResponse>,
    > {
        let operation = context.request.operation.clone();
        Box::pin(async move {
            let source = FixtureSource {
                pi: true,
                advertise_pi: true,
            };
            let mut response = if operation == contract::OP_LIST_SOURCES.as_str() {
                bcode_plugin_sdk::endpoint_response::<client::ListSourcesEndpoint>(
                    &source.list_sources().await,
                )
            } else if operation == contract::OP_DISCOVER_SESSIONS.as_str() {
                bcode_plugin_sdk::endpoint_response::<client::DiscoverSessionsEndpoint>(
                    &source
                        .discover_sessions(
                            bcode_session_import::DiscoverImportableSessionsRequest::default(),
                        )
                        .await,
                )
            } else {
                bcode_plugin_sdk::endpoint_response::<client::LoadSessionEndpoint>(
                    &source
                        .load_session(bcode_session_import::LoadImportableSessionRequest {
                            source_id: "pi".into(),
                            external_session_id: "fixture".into(),
                            locator: "fixture-locator".into(),
                        })
                        .await,
                )
            };
            assert!(response.error.is_none() && !response.payload.is_empty());
            Ok(bmux_plugin_sdk::ServiceResponse {
                payload: std::mem::take(&mut response.payload),
                error: Some(bmux_plugin_sdk::ServiceError {
                    code: "fixture_failure".into(),
                    message: "private-fixture-secret".into(),
                }),
            })
        })
    }

    #[cfg(unix)]
    fn fixture_import_state(
        bundles: &[bcode_plugin::StaticBundledPlugin],
        enabled: std::collections::BTreeSet<String>,
    ) -> crate::ServerState {
        crate::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::default(),
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled,
                    disabled: std::collections::BTreeSet::new(),
                },
                bundles,
            )
            .unwrap(),
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn import_source_ambiguity_and_error_envelopes_fail_closed() {
        const PI_MANIFEST: &str =
            include_str!("../../../plugins/pi-session-import-plugin/bcode-plugin.toml");
        const OPENCODE_MANIFEST: &str =
            include_str!("../../../plugins/opencode-session-import-plugin/bcode-plugin.toml");
        let pi = bcode_plugin::StaticBundledPlugin::from_definition(PI_MANIFEST, || {
            import_definition::<ImportFixture<true, true>>(PI_MANIFEST)
        });
        let duplicate =
            bcode_plugin::StaticBundledPlugin::from_definition(OPENCODE_MANIFEST, || {
                import_definition::<ImportFixture<false, true>>(OPENCODE_MANIFEST)
            });
        let error = bcode_plugin::StaticBundledPlugin::from_definition(OPENCODE_MANIFEST, || {
            crate::fixture_plugin::raw_definition(OPENCODE_MANIFEST, failure_with_a_success_body)
        });
        for (provider, expected) in [
            (duplicate, "session_import_ambiguous_source"),
            (error, "session_import_unavailable"),
        ] {
            let state = fixture_import_state(
                &[pi, provider],
                std::collections::BTreeSet::from([
                    "bcode.pi-session-import".into(),
                    "bcode.opencode-session-import".into(),
                ]),
            );
            for (operation, payload) in [
                (
                    contract::OP_LIST_SOURCES,
                    frame::<client::ListSourcesEndpoint>(&()),
                ),
                (contract::OP_DISCOVER_SESSIONS, discover_frame(Some("pi"))),
                (
                    contract::OP_LOAD_SESSION,
                    load_frame("pi", "fixture-locator"),
                ),
            ] {
                let failure = super::call_import_service(&state, operation.as_str(), &payload)
                    .await
                    .unwrap_err();
                assert_eq!(failure.code, expected);
                assert!(!failure.message.contains("private-fixture-secret"));
            }
            drop(state);
        }
    }

    /// The sources the catalog lists once it is done looking.
    #[cfg(unix)]
    async fn settled_sources(
        state: &std::sync::Arc<crate::ServerState>,
        directory: &std::path::Path,
        expected: usize,
    ) -> Vec<String> {
        for _ in 0..500 {
            let snapshot = state.session_catalog.snapshot(state, directory).await;
            if snapshot.sources.len() >= expected {
                return snapshot
                    .sources
                    .into_iter()
                    .map(|source| source.source_id)
                    .collect();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the catalog did not list {expected} sources");
    }

    /// A state with one import provider and the given `auto_discover_on_startup`.
    #[cfg(unix)]
    fn state_with_auto_discovery(
        directory: &std::path::Path,
        at_once: bool,
    ) -> std::sync::Arc<crate::ServerState> {
        const MANIFEST: &str =
            include_str!("../../../plugins/pi-session-import-plugin/bcode-plugin.toml");
        let pi = bcode_plugin::StaticBundledPlugin::from_definition(MANIFEST, || {
            import_definition::<ImportFixture<true>>(MANIFEST)
        });
        let mut state = fixture_import_state(
            &[pi],
            std::collections::BTreeSet::from(["bcode.pi-session-import".into()]),
        );
        state.locations = Some(
            bcode_config::resolve_state_location_set(
                &bcode_config::StateConfig {
                    root: Some(directory.to_path_buf()),
                    ..bcode_config::StateConfig::default()
                },
                &bcode_config::StateLocationSelection::default(),
            )
            .unwrap(),
        );
        state.startup_config.session_import.auto_discover_on_startup = at_once;
        std::sync::Arc::new(state)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sessions_of_others_are_looked_for_at_once_or_only_when_asked() {
        let directory = tempfile::tempdir().unwrap();
        for at_once in [true, false] {
            let state = state_with_auto_discovery(directory.path(), at_once);
            let native = settled_sources(&state, directory.path(), 1).await;
            if !at_once {
                // The provider is not even asked, so there is nothing to wait for.
                let plans = state.session_catalog.planned_imports().await;
                assert_eq!(plans, 0);
                assert!(!native.contains(&"pi".to_owned()), "{native:?}");
                state
                    .session_catalog
                    .refresh(&state, directory.path(), None)
                    .await;
            }
            let all = settled_sources(&state, directory.path(), 2).await;
            assert!(all.contains(&"pi".to_owned()), "{all:?}");
            drop(state);
        }
    }

    #[cfg(unix)]
    async fn assert_discovery_and_load_routes(client: &bcode_client::BcodeClient, both: bool) {
        use bcode_session_import::application::ImportApplication as _;
        for source in [None, Some("pi"), both.then_some("opencode")] {
            let discovery = client
                .discover_importable_sessions(
                    bcode_session_import::DiscoverImportableSessionsRequest {
                        source_id: source.map(str::to_owned),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                discovery.sessions.len(),
                if source.is_none() && both { 2 } else { 1 }
            );
            if let Some(source) = source {
                assert!(
                    discovery
                        .sessions
                        .iter()
                        .all(|session| session.source_id == source)
                );
            }
        }
        for source in std::iter::once("pi").chain(both.then_some("opencode")) {
            let imported = client
                .load_importable_session(bcode_session_import::LoadImportableSessionRequest {
                    source_id: source.into(),
                    external_session_id: "fixture".into(),
                    locator: "fixture-locator".into(),
                })
                .await
                .unwrap();
            assert_eq!(imported.summary.source_id, source);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn public_import_sources_aggregate_and_route_with_disabled_and_unknown_sources() {
        use bcode_session_import::application::ImportApplication as _;
        let pi = bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/pi-session-import-plugin/bcode-plugin.toml"),
            || {
                import_definition::<ImportFixture<true>>(include_str!(
                    "../../../plugins/pi-session-import-plugin/bcode-plugin.toml"
                ))
            },
        );
        let opencode = bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/opencode-session-import-plugin/bcode-plugin.toml"),
            || {
                import_definition::<ImportFixture<false>>(include_str!(
                    "../../../plugins/opencode-session-import-plugin/bcode-plugin.toml"
                ))
            },
        );
        for both in [true, false] {
            let directory = crate::tests::test_socket_dir().unwrap();
            let endpoint =
                bcode_ipc::IpcEndpoint::unix_socket(directory.path().join("imports.sock"));
            let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
            let client = bcode_client::BcodeClient::new(endpoint);
            let shutdown = bcode_agent_runtime::CancellationToken::new();
            let daemon = bcode_config::DaemonConfig {
                idle_shutdown: false,
                ..Default::default()
            };
            let server = Box::pin(crate::run_constructed_server(
                std::sync::Arc::new(fixture_import_state(
                    &[pi, opencode],
                    std::iter::once("bcode.pi-session-import".to_owned())
                        .chain(both.then(|| "bcode.opencode-session-import".to_owned()))
                        .collect(),
                )),
                listener,
                &daemon,
                false,
                &[],
                shutdown.clone(),
            ));
            let probe = async {
                let sources = client.import_sources().await.unwrap();
                assert_eq!(sources.sources.len(), if both { 2 } else { 1 });
                assert!(
                    sources
                        .sources
                        .iter()
                        .any(|source| source.source_id == "pi")
                );
                assert_discovery_and_load_routes(&client, both).await;
                let discover = |source: &str| {
                    client.discover_importable_sessions(
                        bcode_session_import::DiscoverImportableSessionsRequest {
                            source_id: Some(source.to_owned()),
                            ..Default::default()
                        },
                    )
                };
                let error = discover("unknown").await.unwrap_err();
                assert_eq!(error.code, "unknown_import_source");
                if !both {
                    assert!(discover("opencode").await.is_err());
                }
                shutdown.cancel();
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let (result, ()) = tokio::join!(server, probe);
                result.unwrap();
            })
            .await
            .unwrap();
        }
    }

    /// The `OpenCode` source, whose sessions cannot be read.
    #[cfg(unix)]
    #[derive(Default)]
    struct UnreadableImportFixture;

    #[cfg(unix)]
    impl Plugin for UnreadableImportFixture {
        fn declare(d: &mut Declarations<Self>) {
            d.provide::<dyn contract::v1::SessionImport>();
        }
    }

    #[cfg(unix)]
    impl contract::v1::SessionImport for UnreadableImportFixture {
        async fn list_sources(
            &self,
            _cx: &Call,
        ) -> author::Result<bcode_session_import::ListImportSourcesResponse> {
            let source = FixtureSource {
                pi: false,
                advertise_pi: false,
            };
            Ok(SessionImportService::list_sources(&source).await)
        }

        fn discover_sessions(
            &self,
            _cx: &Call,
            _request: bcode_session_import::DiscoverImportableSessionsRequest,
        ) -> impl Future<
            Output = author::Result<
                Result<
                    bcode_session_import::DiscoverImportableSessionsResponse,
                    bcode_session_import::ImportFailure,
                >,
            >,
        > + Send {
            std::future::ready(Ok(Err(bcode_session_import::ImportFailure::new(
                "discover_failed",
                "private-fixture-secret",
            ))))
        }

        fn load_session(
            &self,
            _cx: &Call,
            _request: bcode_session_import::LoadImportableSessionRequest,
        ) -> impl Future<
            Output = author::Result<
                Result<
                    bcode_session_import::ImportableSession,
                    bcode_session_import::ImportFailure,
                >,
            >,
        > + Send {
            std::future::ready(Err(author::Error::service("unexpected_call", "not loaded")))
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_skips_and_reports_a_source_that_fails() {
        use bcode_session_import::ImportableSessionStatus;
        const PI_MANIFEST: &str =
            include_str!("../../../plugins/pi-session-import-plugin/bcode-plugin.toml");
        const OPENCODE_MANIFEST: &str =
            include_str!("../../../plugins/opencode-session-import-plugin/bcode-plugin.toml");
        let pi = bcode_plugin::StaticBundledPlugin::from_definition(PI_MANIFEST, || {
            import_definition::<ImportFixture<true>>(PI_MANIFEST)
        });
        let unreadable =
            bcode_plugin::StaticBundledPlugin::from_definition(OPENCODE_MANIFEST, || {
                import_definition::<UnreadableImportFixture>(OPENCODE_MANIFEST)
            });
        let state = fixture_import_state(
            &[pi, unreadable],
            std::collections::BTreeSet::from([
                "bcode.pi-session-import".into(),
                "bcode.opencode-session-import".into(),
            ]),
        );
        let discover = |source| {
            let frame = discover_frame(source);
            let state = &state;
            async move {
                super::call_import_service(state, contract::OP_DISCOVER_SESSIONS.as_str(), &frame)
                    .await
            }
        };
        let response = discover(None).await.unwrap();
        let sessions = answer::<client::DiscoverSessionsEndpoint>(&response.payload)
            .unwrap()
            .sessions;
        let rows = sessions
            .iter()
            .map(|row| (row.source_id.as_str(), row.status))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                ("opencode", ImportableSessionStatus::Unavailable),
                ("pi", ImportableSessionStatus::Available),
            ]
        );
        assert_eq!(sessions[0].warnings[0].code, "source_unavailable");
        assert!(!format!("{sessions:?}").contains("private-fixture-secret"));

        assert!(discover(Some("pi")).await.is_ok());
        let failure = discover(Some("opencode")).await.unwrap_err();
        assert_eq!(failure.code, "session_import_unavailable");
    }

    #[test]
    fn each_configured_source_can_be_disabled() {
        let mut policy = bcode_config::SessionImportConfig::default();
        for source in ["pi", "opencode", "claude-code", "codex"] {
            assert!(super::configured_import_source_enabled(&policy, source));
        }
        policy.claude_code.enabled = false;
        policy.codex.enabled = false;
        assert!(!super::configured_import_source_enabled(
            &policy,
            "claude-code"
        ));
        assert!(!super::configured_import_source_enabled(&policy, "codex"));
        assert!(super::configured_import_source_enabled(&policy, "pi"));
    }

    #[cfg(unix)]
    #[test]
    fn discovery_of_thousands_of_sessions_keeps_the_newest_within_the_budget() {
        let sessions = (0..5_000_u64)
            .map(|index| {
                let mut summary = fixture_import_summary("pi");
                summary.external_session_id = index.to_string();
                summary.title = Some("t".repeat(120));
                summary.updated_at_ms = Some(index);
                summary
            })
            .collect::<Vec<_>>();
        let few = super::newest_within_budget(sessions[..3].to_vec(), true);
        assert_eq!(few.len(), 3);

        let kept = super::newest_within_budget(sessions.clone(), false);
        assert!(kept.len() > 500, "{}", kept.len());
        let ids = kept
            .iter()
            .map(|session| session.external_session_id.clone())
            .collect::<Vec<_>>();
        let newest = (0..5_000_u64)
            .rev()
            .take(kept.len())
            .map(|index| index.to_string())
            .collect::<Vec<_>>();
        assert_eq!(ids, newest);

        let reported = super::newest_within_budget(sessions, true);
        let row = reported.last().unwrap();
        assert_eq!(
            row.status,
            bcode_session_import::ImportableSessionStatus::Diagnostic
        );
        assert_eq!(
            row.warnings[0].count,
            Some(u64::try_from(5_001 - reported.len()).unwrap())
        );
        assert!(
            super::encode_import_service_response::<client::DiscoverSessionsEndpoint>(&Ok(
                bcode_session_import::DiscoverImportableSessionsResponse { sessions: reported }
            ))
            .is_ok()
        );
    }

    #[test]
    fn history_snapshot_requires_unique_source_message_provenance() {
        let event = bcode_session_import::ImportableSessionEvent {
            external_event_id: Some("node-1".into()),
            timestamp_ms: Some(1),
            kind: bcode_session_import::ImportableSessionEventKind::UserMessage {
                text: "historical content".into(),
            },
        };
        let mut snapshot = bcode_session_import::ImportableHistorySnapshot {
            schema_version: 1,
            conversation_id: "conversation".into(),
            title: None,
            selected_node: "leaf".into(),
            revision_id: "revision".into(),
            events: vec![event.clone()],
            message_metadata: std::collections::BTreeMap::new(),
            warnings: vec![],
        };
        assert!(super::validate_history_snapshot(&snapshot, "conversation", None).is_ok());
        snapshot.events.push(event);
        assert!(super::validate_history_snapshot(&snapshot, "conversation", None).is_err());
        snapshot.events.pop();
        for id in [None, Some(String::new()), Some(" ".into())] {
            snapshot.events[0].external_event_id = id;
            assert_eq!(
                super::validate_history_snapshot(&snapshot, "conversation", None),
                Err("history provider returned an incompatible snapshot")
            );
        }
        // A genuinely empty branch is not fabricated into a message.
        snapshot.events.clear();
        assert!(super::validate_history_snapshot(&snapshot, "conversation", None).is_ok());
    }

    #[test]
    fn history_snapshot_rejects_operational_events() {
        use bcode_session_import::{
            ImportableHistorySnapshot, ImportableSessionEvent, ImportableSessionEventKind as Kind,
        };
        let mut snapshot = ImportableHistorySnapshot {
            schema_version: 1,
            conversation_id: "conversation".into(),
            title: None,
            selected_node: "node".into(),
            revision_id: "revision".into(),
            events: vec![],
            message_metadata: std::collections::BTreeMap::new(),
            warnings: vec![],
        };
        for kind in [
            Kind::SystemMessage {
                text: "untrusted".into(),
            },
            Kind::AgentChanged {
                agent_id: "untrusted".into(),
            },
            Kind::ModelChanged {
                provider: "untrusted".into(),
                model: "untrusted".into(),
            },
            Kind::ContextCompacted {
                summary: "untrusted".into(),
            },
            Kind::ToolCallRequested {
                tool_call_id: "call".into(),
                tool_name: "shell".into(),
                arguments_json: "{}".into(),
            },
            Kind::ToolCallFinished {
                tool_call_id: "call".into(),
                result: "untrusted".into(),
                is_error: false,
            },
            Kind::AssistantReasoningMessage {
                text: "untrusted".into(),
            },
            Kind::ModelUsage {
                input_tokens: None,
                output_tokens: None,
                total_tokens: None,
                cached_input_tokens: None,
                cache_write_input_tokens: None,
                reasoning_tokens: None,
            },
        ] {
            snapshot.events = vec![ImportableSessionEvent {
                external_event_id: Some("node".into()),
                timestamp_ms: None,
                kind,
            }];
            assert_eq!(
                super::validate_history_snapshot(&snapshot, "conversation", None),
                Err("history provider returned an incompatible snapshot")
            );
        }
        for kind in [
            Kind::UserMessage {
                text: "historical text".into(),
            },
            Kind::AssistantMessage {
                text: "historical tool activity".into(),
            },
        ] {
            snapshot.events[0].kind = kind;
            assert!(super::validate_history_snapshot(&snapshot, "conversation", None).is_ok());
        }
    }

    #[test]
    fn history_snapshot_metadata_must_reference_imported_nodes() {
        use bcode_session_import::{
            HistoryMessageMetadata, ImportableHistorySnapshot, ImportableSessionEvent,
            ImportableSessionEventKind,
        };
        let metadata = HistoryMessageMetadata {
            message_id: Some("message-distinct-from-node".into()),
            model: None,
            role: "user".into(),
            author: None,
            recipient: None,
            content_type: None,
        };
        let mut snapshot = ImportableHistorySnapshot {
            schema_version: 1,
            conversation_id: "conversation".into(),
            title: None,
            selected_node: "node".into(),
            revision_id: "revision".into(),
            events: vec![ImportableSessionEvent {
                external_event_id: Some("node".into()),
                timestamp_ms: None,
                kind: ImportableSessionEventKind::UserMessage {
                    text: "text".into(),
                },
            }],
            message_metadata: [("node".into(), metadata.clone())].into(),
            warnings: vec![],
        };
        assert!(super::validate_history_snapshot(&snapshot, "conversation", None).is_ok());
        for key in ["", " ", "unknown-node", "message-distinct-from-node"] {
            snapshot
                .message_metadata
                .insert(key.into(), metadata.clone());
            assert_eq!(
                super::validate_history_snapshot(&snapshot, "conversation", None),
                Err("history provider returned an incompatible snapshot")
            );
            snapshot.message_metadata.remove(key);
        }
        snapshot.events.clear();
        assert!(super::validate_history_snapshot(&snapshot, "conversation", None).is_err());
        snapshot.message_metadata.clear();
        assert!(super::validate_history_snapshot(&snapshot, "conversation", None).is_ok());
    }

    #[test]
    fn history_discovery_policy_excludes_disabled_candidates_without_losing_errors() {
        let candidates = std::collections::BTreeMap::from([
            ("openai".to_owned(), Ok(())),
            ("openai-2".to_owned(), Err("unresolved")),
            ("new-profile".to_owned(), Ok(())),
        ]);
        let mut policy = bcode_config::SessionImportConfig::default();
        let mut profiles = candidates.clone();
        super::retain_history_policy_profiles(&mut profiles, &policy);
        assert_eq!(profiles, candidates);
        policy.chatgpt.profiles.insert(
            "openai".into(),
            serde_json::from_value(serde_json::json!({"enabled": false})).unwrap(),
        );
        super::retain_history_policy_profiles(&mut profiles, &policy);
        assert!(!profiles.contains_key("openai"));
        assert_eq!(profiles.get("openai-2"), Some(&Err("unresolved")));
        assert!(profiles.contains_key("new-profile"));
        policy.chatgpt.enabled = false;
        super::retain_history_policy_profiles(&mut profiles, &policy);
        assert!(profiles.is_empty());
        policy.chatgpt.enabled = true;
        policy.enabled = false;
        profiles = candidates;
        super::retain_history_policy_profiles(&mut profiles, &policy);
        assert!(profiles.is_empty());
    }

    #[test]
    fn history_scheme_selection_requires_explicit_provider_support() {
        use bcode_model::{HistoryCapabilities, HistoryScopeSupport};
        let capabilities = HistoryCapabilities {
            schema_version: 1,
            auth_schemes: ["chatgpt".to_owned()].into(),
            ordinary: HistoryScopeSupport::Unverified,
            archived: HistoryScopeSupport::Unverified,
            projects: HistoryScopeSupport::Unsupported,
        };
        assert!(super::history_scheme_supported(
            &capabilities,
            Some("chatgpt")
        ));
        for scheme in [None, Some(""), Some(" "), Some("api_key"), Some("CHATGPT")] {
            assert!(!super::history_scheme_supported(&capabilities, scheme));
        }
        let unsupported = HistoryCapabilities {
            auth_schemes: Vec::new(),
            ..capabilities
        };
        assert!(!super::history_scheme_supported(
            &unsupported,
            Some("chatgpt")
        ));
    }

    use super::*;
    #[cfg(unix)]
    use bcode_session_import::SessionImportService;
    #[cfg(unix)]
    use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};

    #[test]
    fn history_auth_admission_rejects_cancelled_or_expired_work() {
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let now = std::time::Instant::now();
        let future = now + std::time::Duration::from_secs(30);
        assert!(super::check_history_auth_active(&cancellation, future).is_ok());
        assert_eq!(
            super::check_history_auth_active(&cancellation, now)
                .unwrap_err()
                .message,
            "history authentication timed out; retry or unlock the vault"
        );
        cancellation.cancel();
        for deadline in [now, future] {
            assert_eq!(
                super::check_history_auth_active(&cancellation, deadline)
                    .unwrap_err()
                    .message,
                "history retrieval cancelled"
            );
        }
    }

    #[tokio::test]
    async fn timed_out_history_auth_retains_capacity_until_blocking_work_finishes() {
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = gate.clone().try_acquire_owned().unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let result = release_rx.recv_timeout(std::time::Duration::from_secs(5));
            drop(permit);
            let _ = finished_tx.send(());
            result.map_err(|_| super::HistoryRetrievalError::from("fixture timed out"))
        });
        started_rx.await.unwrap();
        let error = super::await_history_auth(
            task,
            &bcode_plugin_sdk::ServiceCancellation::default(),
            std::time::Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert!(error.message.contains("timed out"));
        assert!(gate.clone().try_acquire_owned().is_err());
        release_tx.send(()).unwrap();
        finished_rx.await.unwrap();
        assert!(gate.try_acquire_owned().is_ok());
    }

    #[tokio::test]
    async fn history_auth_wait_observes_cancellation_deadline_and_success() {
        use std::time::Duration;
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let task = tokio::spawn(async { Ok::<_, super::HistoryRetrievalError>(42) });
        assert_eq!(
            super::await_history_auth(task, &cancellation, Duration::from_secs(1))
                .await
                .unwrap(),
            42
        );
        let task = tokio::spawn(std::future::pending::<
            Result<(), super::HistoryRetrievalError>,
        >());
        let error = super::await_history_auth(task, &cancellation, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(
            error.message,
            "history authentication timed out; retry or unlock the vault"
        );
        let task = tokio::spawn(std::future::pending::<
            Result<(), super::HistoryRetrievalError>,
        >());
        let trigger = cancellation.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            trigger.cancel();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            super::await_history_auth(task, &cancellation, Duration::from_secs(10)),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().message, "history retrieval cancelled");
    }

    #[test]
    fn history_policy_fails_closed_for_unavailable_and_disabled_configuration() {
        let config = bcode_config::BcodeConfig::default();
        assert!(super::history_enabled_config(Ok(config.clone()), "profile").is_ok());
        let mut disabled = config;
        disabled.session_import.enabled = false;
        assert_eq!(
            super::history_enabled_config(Ok(disabled), "profile")
                .unwrap_err()
                .message,
            "history synchronization is disabled for this profile"
        );
        let error = super::history_enabled_config(
            Err(bcode_config::ConfigError::Composition {
                message: "private-path".into(),
            }),
            "profile",
        )
        .unwrap_err();
        assert_eq!(error.message, "history configuration is unavailable");
        assert!(!format!("{error:?}").contains("private"));
    }

    #[test]
    fn history_cancellation_discards_completed_content() {
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        assert_eq!(super::finish_history_retrieval(42, &cancellation), Ok(42));
        let content = std::sync::Arc::new("private content".to_owned());
        cancellation.cancel();
        let error = super::finish_history_retrieval(content.clone(), &cancellation).unwrap_err();
        assert_eq!(error.message, "history retrieval cancelled");
        assert!(!format!("{error:?}").contains("private content"));
        assert_eq!(std::sync::Arc::strong_count(&content), 1);
    }

    #[test]
    fn history_pages_reject_invalid_boundaries_without_exposing_content() {
        use bcode_model::{HistoryPageEntry, ListHistoryPageResponse};
        let entry = HistoryPageEntry {
            conversation_id: "private-id".into(),
            title: Some("private-title".into()),
            updated_at: Some(123.0),
        };
        let valid = ListHistoryPageResponse {
            schema_version: 1,
            entries: vec![entry.clone()],
            next_offset: Some(11),
        };
        assert!(super::validate_history_page(&valid, 10, 1).is_ok());
        let mut invalid = Vec::new();
        let mut page = valid.clone();
        page.schema_version = 2;
        invalid.push(page);
        for next in [0, 10] {
            let mut page = valid.clone();
            page.next_offset = Some(next);
            invalid.push(page);
        }
        let mut page = valid.clone();
        page.entries.clear();
        invalid.push(page);
        let mut page = valid.clone();
        page.entries.push(entry);
        invalid.push(page);
        let mut page = valid.clone();
        page.entries[0].conversation_id = " \t".into();
        invalid.push(page);
        for timestamp in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            let mut page = valid.clone();
            page.entries[0].updated_at = Some(timestamp);
            invalid.push(page);
        }
        for page in invalid {
            let error = super::validate_history_page(&page, 10, 50).unwrap_err();
            assert_eq!(
                error.message,
                "history provider returned an incompatible page"
            );
            assert!(!format!("{error:?}").contains("private"));
        }
        assert!(super::validate_history_page(&valid, 10, 0).is_err());
        let empty = ListHistoryPageResponse {
            entries: Vec::new(),
            next_offset: None,
            ..valid
        };
        assert!(super::validate_history_page(&empty, u64::MAX, 50).is_ok());
        assert!(super::validate_history_page(&empty, 0, 0).is_err());
    }

    #[test]
    fn history_retry_metadata_is_versioned_and_never_successful_content() {
        for (payload, expected) in [
            (r#"{"schema_version":1,"retry_after_seconds":37}"#, Some(37)),
            (r#"{"schema_version":1,"retry_after_seconds":0}"#, Some(0)),
            (r#"{"schema_version":2,"retry_after_seconds":37}"#, None),
            (r#"{"schema_version":1}"#, None),
            ("private-malformed-payload", None),
        ] {
            let response =
                bcode_plugin_sdk::ServiceResponse::error("history_rate_limited", payload);
            let error = decode_history_response::<
                bcode_model::contract::client::ListHistoryPageEndpoint,
            >(response)
            .unwrap_err();
            assert_eq!(error.retry_after_seconds, expected);
            assert_eq!(error.message, "history rate limited; retry later");
            assert!(!format!("{error:?}").contains("private"));
        }
        let response = bcode_plugin_sdk::ServiceResponse::error(
            "history_auth_required",
            r#"{"schema_version":1,"retry_after_seconds":37}"#,
        );
        assert_eq!(
            decode_history_response::<bcode_model::contract::client::ListHistoryPageEndpoint>(
                response
            )
            .unwrap_err()
            .retry_after_seconds,
            None
        );
    }

    #[test]
    fn history_errors_preserve_actionable_categories_without_provider_messages() {
        let cases = [
            (
                "history_auth_required",
                "history authentication required; reconnect this profile",
            ),
            (
                "history_refresh_required",
                "history credentials require provider-owned refresh",
            ),
            ("history_rate_limited", "history rate limited; retry later"),
            ("history_cancelled", "history retrieval cancelled"),
            ("cancelled", "history retrieval cancelled"),
            (
                "history_access_denied",
                "history access denied for this profile",
            ),
            (
                "history_access_challenge",
                "history access requires an upstream challenge",
            ),
            (
                "history_not_found",
                "remote history unavailable; retain imported history",
            ),
            (
                "history_too_large",
                "history exceeds retrieval budget; import remains incomplete",
            ),
            ("private-unknown-code", "history provider retrieval failed"),
        ];
        for (code, expected) in cases {
            let error = bcode_plugin::PluginServiceCallError::Service {
                code: code.into(),
                message: "private-token-and-transcript".into(),
            };
            assert_eq!(history_retrieval_error(&error), expected);
            assert!(!history_retrieval_error(&error).contains("private"));
        }
    }

    #[test]
    fn history_snapshot_validation_rejects_wrong_identity_branch_and_version() {
        let mut snapshot = bcode_session_import::ImportableHistorySnapshot {
            schema_version: 1,
            conversation_id: "conversation".into(),
            title: None,
            selected_node: "leaf".into(),
            revision_id: "revision".into(),
            events: Vec::new(),
            message_metadata: std::collections::BTreeMap::new(),
            warnings: Vec::new(),
        };
        assert!(validate_history_snapshot(&snapshot, "conversation", None).is_ok());
        assert!(validate_history_snapshot(&snapshot, "conversation", Some("leaf")).is_ok());
        assert!(validate_history_snapshot(&snapshot, "other", None).is_err());
        assert!(validate_history_snapshot(&snapshot, "conversation", Some("other")).is_err());
        snapshot.schema_version = 2;
        assert!(validate_history_snapshot(&snapshot, "conversation", None).is_err());
        snapshot.schema_version = 1;
        snapshot.revision_id.clear();
        assert!(validate_history_snapshot(&snapshot, "conversation", None).is_err());
    }

    #[test]
    fn import_configuration_errors_fail_closed_without_exposing_details() {
        let error = require_import_enabled(Err(bcode_config::ConfigError::Composition {
            message: "private-configuration-detail".into(),
        }))
        .unwrap_err();
        assert_eq!(error.code, "session_import_configuration_unavailable");
        assert!(!error.message.contains("private-configuration-detail"));
        let mut config = bcode_config::BcodeConfig::default();
        assert!(require_import_enabled(Ok(config.clone())).is_ok());
        config.session_import.enabled = false;
        assert_eq!(
            require_import_enabled(Ok(config)).unwrap_err().code,
            "session_import_disabled"
        );
    }

    #[test]
    fn imported_tool_result_preserves_typed_text_fallback_without_presentation() {
        let mut compacted_through_sequence = 0;
        let kind = imported_session_event_kind(
            ImportableSessionEventKind::ToolCallFinished {
                tool_call_id: "imported-call".to_owned(),
                result: "imported tool output".to_owned(),
                is_error: false,
            },
            &mut compacted_through_sequence,
        );

        let SessionEventKind::ToolInvocationResultRecorded { record } = kind else {
            panic!("tool completion must import as a canonical result")
        };
        assert_eq!(record.invocation_id, "imported-call");
        assert_eq!(record.model_output, "imported tool output");
        assert_eq!(record.presentation, None);
        assert_eq!(
            record.result,
            Some(bcode_session_models::ToolInvocationResult::Text {
                text: "imported tool output".to_owned(),
            })
        );
    }

    fn sdk_file(dir: &std::path::Path, name: &str, replies: &[&str]) -> std::path::PathBuf {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "Which tables changed?"}]
        })];
        messages.extend(replies.iter().map(|reply| {
            serde_json::json!({"role": "assistant", "content": [{"type": "text", "text": reply}]})
        }));
        let path = dir.join(name);
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "session_id": "0e8a7a52-5b1f-4a7e-9a52-3f0d6d2c1b11",
                "messages": messages,
            }))
            .unwrap(),
        )
        .unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sdk_json_files_import_once_with_origin_and_report_conflicts() {
        let root = tempfile::tempdir().unwrap();
        let state = crate::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::persistent(root.path().join("sessions")).unwrap(),
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled: std::collections::BTreeSet::from(["bcode.sdk-session-import".into()]),
                    disabled: std::collections::BTreeSet::new(),
                },
                &[bcode_plugin::StaticBundledPlugin::from_definition(
                    include_str!("../../../plugins/sdk-session-import-plugin/bcode-plugin.toml"),
                    bcode_sdk_session_import_plugin::plugin_definition,
                )],
            )
            .unwrap(),
        );
        let origin = bcode_session_models::SessionOrigin::new("bdata")
            .with_context("connection", "prod-replica");
        let file = sdk_file(root.path(), "1700000000000.json", &["orders and users"]);
        let original = std::fs::read(&file).unwrap();

        let (session_id, _, created) = super::import_session_file(
            &state,
            "sdk-json",
            &file,
            None,
            root.path(),
            Some(origin.clone()),
        )
        .await
        .unwrap();
        assert!(created);
        let summary = state.sessions.session_summary(session_id).await.unwrap();
        assert_eq!(summary.origin.as_ref(), Some(&origin));
        let import = summary.import.expect("import provenance");
        assert_eq!(import.source_id, "sdk-json");
        assert_eq!(
            import.external_session_id,
            "0e8a7a52-5b1f-4a7e-9a52-3f0d6d2c1b11"
        );
        assert!(import.content_digest.is_some());
        let texts = state
            .sessions
            .session_events_range(session_id, 0, u64::MAX, 64)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.kind {
                bcode_session_models::SessionEventKind::UserMessage { text, .. }
                | bcode_session_models::SessionEventKind::AssistantMessage { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(texts, ["Which tables changed?", "orders and users"]);

        let (again, _, created) = super::import_session_file(
            &state,
            "sdk-json",
            &file,
            None,
            root.path(),
            Some(origin.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            (again, created),
            (session_id, false),
            "identical import is idempotent"
        );

        let changed = sdk_file(
            root.path(),
            "changed.json",
            &["orders and users", "and audit"],
        );
        let conflict =
            super::import_session_file(&state, "sdk-json", &changed, None, root.path(), None)
                .await
                .unwrap_err();
        assert_eq!(conflict.code, "session_import_conflict");

        let corrupt = root.path().join("corrupt.json");
        std::fs::write(&corrupt, b"{").unwrap();
        let failure =
            super::import_session_file(&state, "sdk-json", &corrupt, None, root.path(), None)
                .await
                .unwrap_err();
        assert_eq!(failure.code, "session_import_load_failed");
        assert_eq!(std::fs::read(&corrupt).unwrap(), b"{");
        assert_eq!(
            std::fs::read(&file).unwrap(),
            original,
            "sources are only read"
        );
        assert_eq!(
            super::import_session_file(&state, "pi", &file, None, root.path(), None)
                .await
                .unwrap_err()
                .code,
            "unknown_import_source"
        );
        drop(state);
    }

    fn sdk_import_state(root: &std::path::Path) -> crate::ServerState {
        crate::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::persistent(root.join("sessions")).unwrap(),
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled: std::collections::BTreeSet::from(["bcode.sdk-session-import".into()]),
                    disabled: std::collections::BTreeSet::new(),
                },
                &[bcode_plugin::StaticBundledPlugin::from_definition(
                    include_str!("../../../plugins/sdk-session-import-plugin/bcode-plugin.toml"),
                    bcode_sdk_session_import_plugin::plugin_definition,
                )],
            )
            .unwrap(),
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_and_restarted_imports_of_one_file_create_one_session() {
        let root = tempfile::tempdir().unwrap();
        let file = sdk_file(root.path(), "conversation.json", &["orders and users"]);
        let state = sdk_import_state(root.path());
        let (first, second) = tokio::join!(
            super::import_session_file(&state, "sdk-json", &file, None, root.path(), None),
            super::import_session_file(&state, "sdk-json", &file, None, root.path(), None),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first.0, second.0, "both imports name one session");
        assert_ne!(first.2, second.2, "exactly one of them created it");
        drop(state);

        // A daemon that starts again finds the earlier import before its catalog is warm.
        let restarted = sdk_import_state(root.path());
        let (again, _, created) =
            super::import_session_file(&restarted, "sdk-json", &file, None, root.path(), None)
                .await
                .unwrap();
        assert_eq!((again, created), (first.0, false));
        drop(restarted);
    }

    #[cfg(unix)]
    fn listed_import_state(root: &std::path::Path) -> crate::ServerState {
        const PI_MANIFEST: &str =
            include_str!("../../../plugins/pi-session-import-plugin/bcode-plugin.toml");
        crate::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::persistent_lazy(root.join("sessions")),
            crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled: std::collections::BTreeSet::from(["bcode.pi-session-import".into()]),
                    disabled: std::collections::BTreeSet::new(),
                },
                &[bcode_plugin::StaticBundledPlugin::from_definition(
                    PI_MANIFEST,
                    || import_definition::<ImportFixture<true>>(PI_MANIFEST),
                )],
            )
            .unwrap(),
        )
    }

    #[cfg(unix)]
    async fn import_fixture(
        state: &crate::ServerState,
    ) -> Result<(SessionId, Vec<bcode_session_import::ImportWarning>), super::ImportError> {
        super::import_external_session(state, "pi", "fixture", std::path::Path::new("/")).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_import_that_stopped_early_is_reported_not_returned() {
        let root = tempfile::tempdir().unwrap();
        let state = sdk_import_state(root.path());
        let file = sdk_file(root.path(), "conversation.json", &["first", "second"]);
        let mut importable = super::load_session_file(&state, "sdk-json", &file, None)
            .await
            .unwrap();
        let digest = super::import_content_digest(&importable.events).unwrap();
        // An import by an earlier version recorded the content but only wrote its first event.
        importable.events.truncate(1);
        let partial = super::canonical_events(importable.events, &importable.summary.locator);
        let stopped = state
            .sessions
            .import_session(
                None,
                root.path().to_path_buf(),
                SessionImportSummary {
                    source_id: "sdk-json".into(),
                    source_display_name: "Bcode SDK JSON".into(),
                    external_session_id: importable.summary.external_session_id,
                    imported_at_ms: 1,
                    content_digest: Some(digest),
                },
                partial,
            )
            .await
            .unwrap();
        let error = super::import_session_file(&state, "sdk-json", &file, None, root.path(), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, "session_import_incomplete");
        assert!(error.message.contains(&stopped.id.to_string()), "{error:?}");
        drop(state);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn listed_imports_at_once_while_the_catalog_loads_create_one_session() {
        let root = tempfile::tempdir().unwrap();
        // The agent Bcode does not have is followed by one it has.
        let events = fixture_import_events().len() + 1;
        let state = listed_import_state(root.path());
        let (id, warnings) = import_fixture(&state).await.unwrap();
        let codes = |warnings: &[bcode_session_import::ImportWarning]| {
            warnings
                .iter()
                .map(|warning| warning.code.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(codes(&warnings), [super::UNKNOWN_AGENT_CODE]);
        assert_eq!(
            super::imported_events_complete(&state, id, events)
                .await
                .ok(),
            Some(true)
        );
        assert_ne!(
            state
                .sessions
                .current_agent_selection(id)
                .await
                .unwrap()
                .as_deref(),
            Some("foreign")
        );
        drop(state);

        let state = listed_import_state(root.path());
        assert!(!state.sessions.catalog_loaded());
        let (first, second) = tokio::join!(import_fixture(&state), import_fixture(&state));
        assert_eq!(first.unwrap(), (id, Vec::new()));
        assert_eq!(second.unwrap(), (id, Vec::new()));
        assert_eq!(super::all_cached_sessions(&state).await.len(), 1);
        drop(state);

        let root = tempfile::tempdir().unwrap();
        let state = listed_import_state(root.path());
        assert!(!state.sessions.catalog_loaded());
        let (first, second) = tokio::join!(import_fixture(&state), import_fixture(&state));
        assert_eq!(first.unwrap().0, second.unwrap().0);
        assert_eq!(super::all_cached_sessions(&state).await.len(), 1);
        drop(state);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_complete_import_that_cannot_be_read_is_never_called_faulty() {
        let root = tempfile::tempdir().unwrap();
        let file = sdk_file(root.path(), "conversation.json", &["orders and users"]);
        let import = async |state: &crate::ServerState| {
            super::import_session_file(state, "sdk-json", &file, None, root.path(), None)
                .await
                .unwrap()
        };
        let owner = sdk_import_state(root.path());
        let (id, _, _) = import(&owner).await;
        drop(owner);

        let state = sdk_import_state(root.path());
        state.sessions.wait_catalog_loaded().await.unwrap();
        let stored = root.path().join("sessions").join(id.to_string());
        let away = root.path().join("away");
        std::fs::rename(&stored, &away).unwrap();
        let (again, warnings, created) = import(&state).await;
        assert_eq!((again, created), (id, false));
        assert_eq!(warnings[0].code, super::UNCHECKED_IMPORT_CODE);
        assert!(!warnings[0].message.contains("delete"), "{warnings:?}");
        drop(state);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_import_of_an_earlier_version_is_kept_and_named_unverified() {
        let root = tempfile::tempdir().unwrap();
        let state = listed_import_state(root.path());
        let earlier = state
            .sessions
            .import_session(
                None,
                root.path().to_path_buf(),
                earlier_import_record("pi", None),
                Vec::new(),
            )
            .await
            .unwrap();
        let (id, warnings) = import_fixture(&state).await.unwrap();
        assert_eq!(id, earlier.id);
        assert_eq!(warnings[0].code, super::UNVERIFIED_IMPORT_CODE);
        assert!(warnings[0].message.contains(&id.to_string()));

        // Only OpenCode sessions had the wrong speakers, and only these sources were imported
        // event by event.
        let warning = |source: &str, digest: Option<&str>| {
            let mut session = earlier.clone();
            session.import = Some(earlier_import_record(source, digest));
            super::unverified_import_warning(&session).map(|warning| warning.message)
        };
        assert!(warning("opencode", None).unwrap().contains("prompts"));
        assert!(!warning("pi", None).unwrap().contains("prompts"));
        for source in ["claude-code", "codex", "sdk-json"] {
            assert_eq!(warning(source, None), None);
        }
        assert_eq!(warning("opencode", Some("digest")), None);
        drop(state);
    }

    fn earlier_import_record(source: &str, digest: Option<&str>) -> SessionImportSummary {
        SessionImportSummary {
            source_id: source.into(),
            source_display_name: source.into(),
            external_session_id: "fixture".into(),
            imported_at_ms: 1,
            content_digest: digest.map(str::to_owned),
        }
    }

    #[test]
    fn repeated_tool_call_ids_become_unique_with_their_results() {
        let mut ids = super::ImportedCallIds::default();
        let mut converted = Vec::new();
        for id in ["a", "a_2", "a"] {
            for mut kind in [
                ImportableSessionEventKind::ToolCallRequested {
                    tool_call_id: id.into(),
                    tool_name: "read".into(),
                    arguments_json: "{}".into(),
                },
                ImportableSessionEventKind::ToolCallFinished {
                    tool_call_id: id.into(),
                    result: String::new(),
                    is_error: false,
                },
            ] {
                ids.make_unique(&mut kind);
                if let ImportableSessionEventKind::ToolCallRequested { tool_call_id, .. }
                | ImportableSessionEventKind::ToolCallFinished { tool_call_id, .. } = kind
                {
                    converted.push(tool_call_id);
                }
            }
        }
        assert_eq!(converted, ["a", "a", "a_2", "a_2", "a_3", "a_3"]);
    }
}
