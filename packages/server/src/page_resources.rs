//! Routing for the external resources of `page` fences.
//!
//! The page plugin owns fence promotion and resources (`page/v1`'s `observe-message` and
//! friends, [`bcode_page_models::contract`]); this module only feeds it completed assistant messages, records what it
//! reports as canonical `page_resources_resolved` events, and routes the URLs a fence waits
//! for through the normal permission flow: the authoring agent's policy and remembered rules
//! decide, and otherwise a permission request owned by the fence
//! ([`PermissionOwner::Page`]) waits in the same queue, dialogs and remember choices as tool
//! approvals. Such a request never belongs to a turn: it outlives the turn that wrote the
//! message, never blocks or reopens it, and adds no model turn. It lives in memory only, so a
//! restarted daemon raises nothing on its own; the fence's pending state stays with the page
//! record until the user asks again ([`request_fence_approval`]).

use std::sync::Arc;

use base64::Engine as _;
use bcode_agent_profile::{AgentDecision, ToolPolicyAuthorizationMetadata, ToolPolicyOperation};
use bcode_page_models::contract::client::{
    ObserveMessageEndpoint, PendingFenceResourcesEndpoint, ReadLibraryRangeEndpoint,
    ResolveFenceResourcesEndpoint,
};
use bcode_page_models::{
    FenceResourcesRequest, FenceResourcesUpdate, ObserveMessageRequest, PAGE_PLUGIN_ID, PageId,
    PageRef, ResolveFenceResourcesRequest, contract,
};
use bcode_session_models::SessionId;
use bcode_session_models::{PermissionOwner, PermissionSummary, SessionEvent, SessionEventKind};
use tokio::sync::{Mutex, Notify};

use crate::artifact_operations::ReadArtifactError;
use crate::interaction_operations;
use crate::{PendingPermission, ServerState};

/// Tool identity the policy evaluates fence resources under: fetching a fence's resources is
/// what `page_create` does for the resources of a page it writes.
const POLICY_TOOL: &str = "page_create";

/// A completed message's text, when the event is one.
fn message_text(event: &SessionEvent) -> Option<&str> {
    match &event.kind {
        SessionEventKind::AssistantMessage { text }
        | SessionEventKind::AssistantResponseSegment { text, .. }
        | SessionEventKind::PositionedAssistantResponseSegment { text, .. } => Some(text),
        _ => None,
    }
}

/// Feed a completed assistant message with `page` fences to the page plugin, off the
/// publishing path.
pub fn observe(state: &ServerState, event: &SessionEvent) {
    let Some(text) = message_text(event) else {
        return;
    };
    if !text.contains("```page") && !text.contains("~~~page") {
        return;
    }
    let Some(state) = state.shared() else {
        return;
    };
    let event = event.clone();
    tokio::spawn(async move {
        observe_now(&state, &event).await;
    });
}

async fn agent_of(state: &ServerState, session_id: SessionId) -> String {
    match state
        .session_current_turn(session_id)
        .await
        .and_then(|turn| turn.agent_profile)
    {
        Some(agent) => agent,
        None => crate::session_agent_selection(state, session_id).await,
    }
}

async fn observe_now(state: &Arc<ServerState>, event: &SessionEvent) {
    let Some(text) = message_text(event) else {
        return;
    };
    let session_id = event.session_id;
    let Ok(root) = crate::session_artifact_dir(state, session_id) else {
        return;
    };
    let request = ObserveMessageRequest {
        artifact_root: root.display().to_string(),
        message_sequence: event.sequence,
        created_at_ms: event.timestamp_ms,
        text: text.to_owned(),
        agent_id: Some(agent_of(state, session_id).await),
    };
    let response = state
        .plugins
        .invoke_endpoint::<ObserveMessageEndpoint>(
            PAGE_PLUGIN_ID,
            &contract::client::ObserveMessageRequest { request },
        )
        .await;
    match response {
        Ok(response) => apply(state, session_id, response.updates).await,
        // Without the page plugin, fences render as written.
        Err(error) => tracing::debug!(%session_id, %error, "page fences were not observed"),
    }
}

/// Record each update and route what waits for approval.
async fn apply(
    state: &Arc<ServerState>,
    session_id: SessionId,
    updates: Vec<FenceResourcesUpdate>,
) {
    for update in updates {
        record(state, session_id, &update).await;
        if !update.pending.is_empty() {
            let owner = PermissionOwner::Page {
                page_id: update.page_id.clone(),
                source_digest: update.source_digest.clone(),
                message_sequence: update.message_sequence,
            };
            let agent = match update.agent_id.clone() {
                Some(agent) => agent,
                None => agent_of(state, session_id).await,
            };
            Box::pin(route_approval(
                state,
                session_id,
                owner,
                update.pending.clone(),
                agent,
            ))
            .await;
        }
    }
}

/// Append the canonical event of an update.
async fn record(state: &ServerState, session_id: SessionId, update: &FenceResourcesUpdate) {
    // The page crosses as its artifact metadata; a page that does not read back is dropped
    // from the event rather than recorded half-understood.
    let page = update
        .page
        .clone()
        .and_then(|page| serde_json::from_value::<PageRef>(page).ok());
    let kind = SessionEventKind::PageResourcesResolved {
        page_id: update.page_id.clone(),
        source_digest: update.source_digest.clone(),
        message_sequence: update.message_sequence,
        page: page.map(Box::new),
        pending: update.pending.clone(),
        not_fetched: update.not_fetched.iter().cloned().map(Into::into).collect(),
    };
    match state.sessions.append_event(session_id, kind).await {
        Ok(event) => crate::publish_session_event(state, &event).await,
        Err(error) => tracing::warn!(%session_id, %error, "page resources were not recorded"),
    }
}

/// Route the URLs a fence waits for: the authoring agent's policy allows or denies them, or
/// a permission request owned by the fence asks the user.
async fn route_approval(
    state: &Arc<ServerState>,
    session_id: SessionId,
    owner: PermissionOwner,
    urls: Vec<String>,
    agent_id: String,
) {
    if interaction_operations::pending_permission_for_owner(state, &owner)
        .await
        .is_some()
    {
        return;
    }
    let PermissionOwner::Page { page_id, .. } = &owner;
    let arguments = serde_json::json!({ "page_id": page_id, "urls": urls });
    let call = bcode_model::ToolCall {
        id: String::new(),
        name: POLICY_TOOL.to_owned(),
        arguments: arguments.clone(),
    };
    let mut operations = urls
        .iter()
        .map(|url| ToolPolicyOperation::Web {
            url: Some(url.clone()),
        })
        .collect::<Vec<_>>();
    let operation = if operations.len() == 1 {
        operations.remove(0)
    } else {
        ToolPolicyOperation::Compound { operations }
    };
    let metadata = ToolPolicyAuthorizationMetadata {
        requires_permission: true,
        aliases: Vec::new(),
        compatibility_aliases: Vec::new(),
        capabilities: Vec::new(),
        permission_category: Some("page".to_owned()),
        operation,
        summary: None,
    };
    let decision = crate::evaluate_agent_tool_policy_with_metadata(
        state, session_id, &agent_id, &call, &metadata, None,
    )
    .await;
    match decision.decision {
        AgentDecision::Allow => resolve(state, session_id, &owner, true, urls).await,
        AgentDecision::Deny => resolve(state, session_id, &owner, false, urls).await,
        AgentDecision::Ask => {
            let permission_id = interaction_operations::next_permission_id(state).await;
            let arguments_json = arguments.to_string();
            let pending = PendingPermission {
                summary: PermissionSummary {
                    native_request: None,
                    permission_id: permission_id.clone(),
                    interaction_route: None,
                    session_id,
                    tool_call_id: String::new(),
                    tool_name: "page".to_owned(),
                    arguments_json: arguments_json.clone(),
                    batch: None,
                    agent_id,
                    policy_source: None,
                    policy_reason: decision.reason.clone(),
                    can_remember_policy: false,
                    resources: decision.resources,
                    remember_options: decision.remember_options,
                    owner: Some(owner.clone()),
                },
                decision: Arc::new(Mutex::new(None)),
                notify: Arc::new(Notify::new()),
                skill_decision_key: None,
                coordinator: crate::delegated_prompts::CoordinatorView::default(),
            };
            let event = SessionEventKind::PermissionRequested {
                permission_id,
                tool_call_id: String::new(),
                producer_plugin_id: Some(PAGE_PLUGIN_ID.to_owned()),
                tool_name: "page".to_owned(),
                arguments_json,
                batch: None,
                policy_source: None,
                policy_reason: decision.reason,
                owner: Some(owner.clone()),
            };
            if interaction_operations::register_pending_permission(state, &pending, event)
                .await
                .is_err()
            {
                return;
            }
            let state = Arc::clone(state);
            tokio::spawn(async move {
                let approved = wait(&pending).await;
                resolve(&state, session_id, &owner, approved, urls).await;
            });
        }
    }
}

/// The decision of a registered request.
async fn wait(pending: &PendingPermission) -> bool {
    loop {
        // Register before reading so a decision committed in between still wakes us.
        let notified = pending.notify.notified();
        let mut notified = std::pin::pin!(notified);
        notified.as_mut().enable();
        let decided = *pending.decision.lock().await;
        if let Some(decision) = decided {
            return decision;
        }
        notified.await;
    }
}

fn fence_request(
    state: &ServerState,
    session_id: SessionId,
    owner: &PermissionOwner,
) -> Option<FenceResourcesRequest> {
    let PermissionOwner::Page {
        page_id,
        source_digest,
        ..
    } = owner;
    let root = crate::session_artifact_dir(state, session_id).ok()?;
    Some(FenceResourcesRequest {
        artifact_root: root.display().to_string(),
        page_id: PageId::new(page_id.clone()).ok()?.as_str().to_owned(),
        source_digest: source_digest.clone(),
    })
}

/// Apply a decision through the page plugin and record what changed.
async fn resolve(
    state: &Arc<ServerState>,
    session_id: SessionId,
    owner: &PermissionOwner,
    approved: bool,
    urls: Vec<String>,
) {
    let Some(fence) = fence_request(state, session_id, owner) else {
        return;
    };
    let response = state
        .plugins
        .invoke_endpoint::<ResolveFenceResourcesEndpoint>(
            PAGE_PLUGIN_ID,
            &contract::client::ResolveFenceResourcesRequest {
                request: ResolveFenceResourcesRequest {
                    fence,
                    approved,
                    urls,
                },
            },
        )
        .await;
    match response {
        Ok(response) => {
            for update in response.updates {
                record(state, session_id, &update).await;
            }
        }
        Err(error) => tracing::warn!(%session_id, %error, "page resources were not resolved"),
    }
}

/// Ask again for what a fence waits for (the user activated its inline affordance). Returns
/// the waiting request's id: an existing one, or one raised now. Nothing is raised when the
/// fence waits for nothing or the policy decides on its own.
pub async fn request_fence_approval(
    state: &Arc<ServerState>,
    session_id: SessionId,
    page_id: String,
    source_digest: String,
) -> Option<String> {
    let probe = PermissionOwner::Page {
        page_id: page_id.clone(),
        source_digest: source_digest.clone(),
        message_sequence: 0,
    };
    let fence = fence_request(state, session_id, &probe)?;
    let pending = state
        .plugins
        .invoke_endpoint::<PendingFenceResourcesEndpoint>(
            PAGE_PLUGIN_ID,
            &contract::client::PendingFenceResourcesRequest { request: fence },
        )
        .await
        .ok()?;
    if pending.urls.is_empty() {
        return None;
    }
    let owner = PermissionOwner::Page {
        page_id,
        source_digest,
        message_sequence: pending.message_sequence,
    };
    if let Some(existing) =
        interaction_operations::pending_permission_for_owner(state, &owner).await
    {
        return Some(existing);
    }
    let agent = match pending.agent_id {
        Some(agent) => agent,
        None => agent_of(state, session_id).await,
    };
    route_approval(state, session_id, owner.clone(), pending.urls, agent).await;
    interaction_operations::pending_permission_for_owner(state, &owner).await
}

/// One bounded range of a library the session's page store serves
/// ([`bcode_page_models::PAGE_STORE_ARTIFACT_ID`]): the page plugin reads it by digest from the
/// session's own store.
///
/// # Errors
///
/// Returns [`ReadArtifactError::NotFound`] for a key that names no library, and
/// [`ReadArtifactError::Unavailable`] when the plugin cannot read it.
pub async fn read_library_range(
    state: &ServerState,
    session_id: SessionId,
    reference_key: &str,
    offset: u64,
    length: u32,
) -> Result<bcode_session_models::SessionArtifactRange, ReadArtifactError> {
    let digest = reference_key
        .strip_prefix(bcode_page_models::LIBRARY_REFERENCE_PREFIX)
        .map(|digest| bcode_page_models::AssetDigest(digest.to_owned()))
        .filter(bcode_page_models::AssetDigest::is_valid)
        .ok_or(ReadArtifactError::NotFound)?;
    let root = crate::session_artifact_dir(state, session_id)
        .map_err(|_| ReadArtifactError::Unavailable)?;
    let range = state
        .plugins
        .invoke_endpoint::<ReadLibraryRangeEndpoint>(
            PAGE_PLUGIN_ID,
            &contract::client::ReadLibraryRangeRequest {
                request: bcode_page_models::ReadLibraryRangeRequest {
                    artifact_root: root.display().to_string(),
                    digest: digest.0.clone(),
                    offset,
                    length,
                },
            },
        )
        .await
        .map_err(|_| ReadArtifactError::Unavailable)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&range.bytes_base64)
        .map_err(|_| ReadArtifactError::Failed)?;
    if bytes.len() > length as usize
        || offset.saturating_add(bytes.len() as u64) > range.total_bytes
    {
        return Err(ReadArtifactError::Failed);
    }
    Ok(bcode_session_models::SessionArtifactRange {
        artifact_id: bcode_page_models::PAGE_STORE_ARTIFACT_ID.to_owned(),
        reference_key: reference_key.to_owned(),
        content_type: None,
        offset,
        total_bytes: range.total_bytes,
        reference_bytes: Some(range.total_bytes),
        reference_revision: 0,
        finalized: true,
        finalized_event_seq: None,
        availability: None,
        complete: Some(true),
        checksum_sha256: Some(digest.0),
        bytes,
    })
}
