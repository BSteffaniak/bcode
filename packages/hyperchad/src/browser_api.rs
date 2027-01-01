//! Bounded application-semantic JSON routes, independent of the HTML renderer.
//!
//! Every successful snapshot read is a full replacement, including after reconnect. The epoch
//! and revision identify observations, not durable stream offsets. The browser transcript
//! engine reads bounded canonical history pages ([`history_page`]) and polls pushed live input
//! with an explicit resume contract ([`live`]); `?transcript=omit` slims snapshots to the
//! non-transcript state it still observes there. Errors are JSON envelopes (the `HyperChad`
//! content boundary does not expose HTTP status/header control).

mod artifact;
pub mod browser_consumers;
mod controls;
mod history;
pub mod history_page;
pub mod live;
mod permissions;
mod sessions;

use std::collections::BTreeMap;

use bcode_session_models::SessionId;
use bcode_session_view_models::{PromptPlacementView, SessionViewAction, SessionViewSnapshot};
use hyperchad::renderer::Content;
use hyperchad::router::RouteRequest;
use serde::{Deserialize, Serialize};

use crate::HyperChadAppState;

pub fn with_routes(
    router: hyperchad::router::Router,
    state: HyperChadAppState,
) -> hyperchad::router::Router {
    let submit_state = state.clone();
    let prepare_state = state.clone();
    let history_state = state.clone();
    let controls_state = state.clone();
    let artifact_state = state.clone();
    let download_state = state.clone();
    let history_page_state = state.clone();
    let live_state = state.clone();
    let sessions_state = state.clone();
    let create_state = state.clone();
    router
        .with_route("/api/sessions", move |request| {
            let state = sessions_state.clone();
            async move { state.browser_sessions(request).await }
        })
        .with_route("/api/sessions/create", move |request| {
            let state = create_state.clone();
            async move { state.browser_create_session(request).await }
        })
        .with_route("/api/session-view/history-page", move |request| {
            let state = history_page_state.clone();
            async move { state.browser_history_page(request).await }
        })
        .with_route("/api/session-view/live", move |request| {
            let state = live_state.clone();
            async move { state.browser_live(request).await }
        })
        .with_route("/api/session-view/artifact/download", move |request| {
            let state = download_state.clone();
            async move { state.browser_artifact_download(request).await }
        })
        .with_route("/api/session-view/artifact", move |request| {
            let state = artifact_state.clone();
            async move { state.browser_artifact(request).await }
        })
        .with_route("/api/session-view/prepare-submission", move |request| {
            let state = prepare_state.clone();
            async move { state.browser_prepare_submission(request).await }
        })
        .with_route("/api/session-view/history", move |request| {
            let state = history_state.clone();
            async move { state.browser_history(request).await }
        })
        .with_route("/api/session-view/control", move |request| {
            let state = controls_state.clone();
            async move { Box::pin(state.browser_control(request)).await }
        })
        .with_route("/api/session-view/submit-message", move |request| {
            let state = submit_state.clone();
            async move { state.browser_submit(request).await }
        })
        .with_route(
            hyperchad::router::RoutePath::LiteralPrefix("/api/session-view/".to_owned()),
            move |request| {
                let state = state.clone();
                async move { Box::pin(state.browser_snapshot(request)).await }
            },
        )
}

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHED_SESSIONS: usize = 8;
const BACKEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a request waits for the one of another tab. Tabs share one observation state.
const TURN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

pub struct BrowserApiState {
    epoch: SessionId,
    revision: u64,
    snapshots: BTreeMap<SessionId, (u64, SessionViewSnapshot)>,
    windows: BTreeMap<SessionId, bcode_session_models::ProjectionWindowRequest>,
    permissions: BTreeMap<SessionId, permissions::PermissionObservation>,
    controls: BTreeMap<SessionId, bcode_session_view_models::controls::SessionControlsCatalog>,
    policies: BTreeMap<SessionId, std::sync::Arc<serde_json::Value>>,
}

impl Default for BrowserApiState {
    fn default() -> Self {
        Self {
            epoch: SessionId::new(),
            revision: 0,
            snapshots: BTreeMap::new(),
            windows: BTreeMap::new(),
            permissions: BTreeMap::new(),
            controls: BTreeMap::new(),
            policies: BTreeMap::new(),
        }
    }
}

impl BrowserApiState {
    fn publish_scoped_observation(
        &mut self,
        session_id: SessionId,
        snapshot: SessionViewSnapshot,
        permissions: Option<permissions::PermissionObservation>,
        controls: Option<bcode_session_view_models::controls::SessionControlsCatalog>,
        policy: Option<std::sync::Arc<serde_json::Value>>,
        known_policy_revision: Option<&str>,
    ) -> Result<Content, &'static str> {
        let policy_changed = self.policies.get(&session_id) != policy.as_ref();
        let policy_revision = policy
            .as_ref()
            .and_then(|policy| policy.get("revision")?.as_str().map(str::to_owned));
        // A browser that names the effective revision already installed this policy.
        let send_policy = policy
            .as_ref()
            .filter(|_| {
                known_policy_revision.is_none()
                    || known_policy_revision != policy_revision.as_deref()
            })
            .map(|policy| policy.as_ref().clone());
        let permissions_changed = permissions
            .as_ref()
            .is_some_and(|next| self.permissions.get(&session_id) != Some(next));
        let controls_changed = self.controls.get(&session_id) != controls.as_ref();
        let revision = self
            .snapshots
            .get(&session_id)
            .filter(|(_, previous)| {
                previous == &snapshot
                    && !permissions_changed
                    && !controls_changed
                    && !policy_changed
            })
            .map(|(revision, _)| *revision)
            .or_else(|| self.revision.checked_add(1))
            .ok_or("revision_exhausted")?;
        let envelope = BrowserSessionSnapshot {
            schema_version: 1,
            epoch: self.epoch,
            revision,
            policy: send_policy,
            policy_revision,
            controls: controls.clone(),
            snapshot,
        };
        let mut writer = BoundedJson::new();
        serde_json::to_writer(&mut writer, &envelope).map_err(|_| "response_too_large")?;
        self.observe(session_id, envelope.snapshot)
            .ok_or("revision_exhausted")?;
        // The opaque checkpoint set participates in the observation fence even
        // when presentation fields happen to be identical after re-registration.
        self.revision = self.revision.max(revision);
        if let Some((observed_revision, _)) = self.snapshots.get_mut(&session_id) {
            *observed_revision = revision;
        }
        if let Some(policy) = policy {
            self.policies.insert(session_id, policy);
        } else {
            self.policies.remove(&session_id);
        }
        if let Some(permissions) = permissions {
            self.permissions.insert(session_id, permissions);
        }
        if let Some(controls) = controls {
            self.controls.insert(session_id, controls);
        } else {
            self.controls.remove(&session_id);
        }
        Ok(Content::Raw {
            data: writer.bytes.into(),
            content_type: "application/json".to_owned(),
        })
    }

    fn observe(&mut self, session_id: SessionId, snapshot: SessionViewSnapshot) -> Option<u64> {
        if let Some((revision, previous)) = self.snapshots.get(&session_id)
            && previous == &snapshot
        {
            return Some(*revision);
        }
        self.revision = self.revision.checked_add(1)?;
        if self.snapshots.len() == MAX_CACHED_SESSIONS && !self.snapshots.contains_key(&session_id)
        {
            let oldest = self
                .snapshots
                .iter()
                .min_by_key(|(_, (revision, _))| revision)
                .map(|(id, _)| *id);
            if let Some(oldest) = oldest {
                self.snapshots.remove(&oldest);
                self.windows.remove(&oldest);
                self.permissions.remove(&oldest);
                self.controls.remove(&oldest);
                self.policies.remove(&oldest);
            }
        }
        self.snapshots.insert(session_id, (self.revision, snapshot));
        Some(self.revision)
    }
}

/// Full application observation for browser-local rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserSessionSnapshot {
    /// Browser application wire version (currently 1).
    pub schema_version: u16,
    /// Backend observation lifetime; replace local state when this changes.
    pub epoch: SessionId,
    /// Stable within the epoch for an unchanged complete observation, until a control request
    /// consumes it or the session leaves the bounded cache.
    pub revision: u64,
    /// Complete replacement, never a patch or durable resume token. Omitted when the request
    /// named the effective revision (`?policy=<revision>`): the browser already installed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<serde_json::Value>,
    /// Revision of the effective policy, present whenever a policy is in effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<String>,
    /// Bounded daemon-offered session controls and web-runnable slash commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<bcode_session_view_models::controls::SessionControlsCatalog>,
    /// Full semantic state.
    pub snapshot: SessionViewSnapshot,
}

/// Existing-session submission with canonical retry/conflict semantics.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserSubmitMessage {
    /// Retain this identity and the exact request on ambiguous failures.
    pub submission_id: String,
    /// Retained native attempt; legacy model clients may omit it.
    #[serde(default)]
    pub attempt_id: Option<String>,
    /// Editor-only recovery value; never dispatched as execution text.
    #[serde(default)]
    pub draft_text: Option<String>,
    /// Existing target session; session creation is deliberately excluded.
    pub session_id: SessionId,
    /// Nonblank prompt, within the total request byte limit.
    pub text: String,
    /// Shared queue placement policy.
    #[serde(default)]
    pub placement: PromptPlacementView,
    /// Exact prepared native envelope, retained before dispatch and on retry.
    #[serde(default)]
    pub managed: Option<bcode_session_models::ExternalHarnessRequest>,
    /// Browser-local preparation marker; never grants dispatch authority.
    #[serde(default)]
    pub prepared: bool,
    /// Explicit native-only composer input rejects a model backend.
    #[serde(default)]
    pub native_only: bool,
    /// Explicit turn expectation for native steering preparation.
    #[serde(default)]
    pub expected_native_turn_id: Option<String>,
}

/// Successful application action response; acceptance is not execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserActionResponse {
    /// Browser application wire version (currently 1).
    pub schema_version: u16,
    /// Canonical semantic result, including a durable acceptance receipt.
    pub outcome: bcode_session_view_models::SessionViewActionOutcome,
    /// Result of a web slash command control, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<bcode_session_view_models::controls::BrowserCommandResult>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservationGuard {
    session_id: SessionId,
    epoch: SessionId,
    revision: u64,
}

fn parse_body<T: serde::de::DeserializeOwned>(request: &RouteRequest) -> Result<T, &'static str> {
    if request.method.as_ref() != "POST" {
        return Err("method_not_allowed");
    }
    if !request.content_type().is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
    }) {
        return Err("invalid_content_type");
    }
    let body = request.body.as_deref().map_or(&[][..], AsRef::as_ref);
    if body.len() > MAX_REQUEST_BYTES {
        return Err("request_too_large");
    }
    serde_json::from_slice(body).map_err(|_| "invalid_request")
}

fn parse_submission(body: &[u8]) -> Result<BrowserSubmitMessage, &'static str> {
    if body.len() > MAX_REQUEST_BYTES {
        return Err("request_too_large");
    }
    let message: BrowserSubmitMessage =
        serde_json::from_slice(body).map_err(|_| "invalid_request")?;
    if message.submission_id.is_empty()
        || message.submission_id.len() > 128
        || !message
            .submission_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        || message.text.trim().is_empty()
    {
        return Err("invalid_request");
    }
    Ok(message)
}

/// Drop transcript content for a browser whose engine owns the transcript (history pages and
/// live input). Window bounds, permissions, interactions, queue, model status and lifecycle stay.
fn omit_transcript_items(snapshot: &mut SessionViewSnapshot) {
    snapshot.transcript.items.clear();
    snapshot.text_streams.clear();
}

/// Bound serialization itself rather than allocating an unbounded intermediate JSON value.
struct BoundedJson {
    bytes: Vec<u8>,
    limit: usize,
}

impl BoundedJson {
    /// A writer bounded by [`MAX_RESPONSE_BYTES`].
    const fn new() -> Self {
        Self::with_limit(MAX_RESPONSE_BYTES)
    }

    const fn with_limit(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
}

impl std::io::Write for BoundedJson {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("projection exceeds response limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_content(value: &impl Serialize) -> Content {
    json_content_within(value, MAX_RESPONSE_BYTES)
}

/// [`json_content`] bounded by `limit` bytes instead of [`MAX_RESPONSE_BYTES`].
fn json_content_within(value: &impl Serialize, limit: usize) -> Content {
    let mut writer = BoundedJson::with_limit(limit);
    if serde_json::to_writer(&mut writer, value).is_err() {
        return error("response_too_large");
    }
    Content::Raw {
        data: writer.bytes.into(),
        content_type: "application/json".to_owned(),
    }
}

fn error(code: &str) -> Content {
    Content::Raw {
        data: format!("{{\"schema_version\":1,\"error\":\"{code}\"}}")
            .into_bytes()
            .into(),
        content_type: "application/json".to_owned(),
    }
}

/// Only a refusal to steer is final. Anything else may be different at another try.
fn preparation_error(error: &bcode_client::ClientError) -> &'static str {
    match error {
        bcode_client::ClientError::Server { code, .. }
            if code == bcode_client::harness::STEERING_UNAVAILABLE_CODE =>
        {
            "steering_unavailable"
        }
        _ => "preparation_unavailable",
    }
}

/// An error with what to tell the user, which names no secrets or private details.
fn error_with_message(code: &str, message: &str) -> Content {
    json_content(&serde_json::json!({"schema_version": 1, "error": code, "message": message}))
}

/// Whether the daemon answers `code` for a session that it does not open, and would again.
/// `session_database_locked` is not among them: maintenance holds that lock for a moment.
fn session_refusal(code: &str) -> bool {
    matches!(
        code,
        "session_not_found"
            | "session_deleting"
            | "session_active_elsewhere"
            | "session_incompatible_active_client"
            | "session_location_ambiguous"
            | "session_location_unverifiable"
            | "session_location_not_primary"
            | "session_repair_required"
            | "projection_stale"
            | "session_degraded_read_only"
            | "session_migration_required"
            | "session_format_incompatible"
            | "session_writer_incompatible"
            | "session_requires_features"
            | "session_unavailable"
    )
}

/// Why a session does not open. `session_unavailable` may pass, every other code stays until
/// somebody does something about it.
fn session_error(reason: &bcode_client::ClientError) -> Content {
    let code = match reason {
        bcode_client::ClientError::Server { code, .. } if session_refusal(code) => code,
        _ => "session_unavailable",
    };
    error_with_message(code, &crate::client_error_message(reason))
}

fn submission_error(error: &bcode_client::ClientError) -> &'static str {
    // Only explicitly pre-admission failures establish rejection. Generic server
    // errors can occur after persistence; treat them like an ambiguous transport.
    match error {
        bcode_client::ClientError::Server { code, .. }
            if matches!(
                code.as_str(),
                "invalid_request" | "invalid_turn_admission" | "steering_unavailable"
            ) =>
        {
            "submission_rejected"
        }
        _ => "submission_outcome_unknown",
    }
}

impl HyperChadAppState {
    /// The shared observation state, or `None` while other tabs keep it for too long.
    async fn browser_turn(&self) -> Option<tokio::sync::MutexGuard<'_, BrowserApiState>> {
        tokio::time::timeout(TURN_TIMEOUT, self.browser_api.lock())
            .await
            .ok()
    }

    pub(super) async fn browser_snapshot(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return error("unauthorized");
        }
        if request.method.as_ref() != "GET" {
            return error("method_not_allowed");
        }
        let Some(session_id) = request
            .path
            .strip_prefix("/api/session-view/")
            .and_then(crate::parse_session_id)
        else {
            return error("invalid_session");
        };
        let omit_transcript = match request.query.get("transcript").map(String::as_str) {
            None => false,
            Some("omit") => true,
            Some(_) => return error("invalid_request"),
        };
        let known_policy_revision = request.query.get("policy").map(String::as_str);
        if known_policy_revision.is_some_and(|revision| revision.is_empty() || revision.len() > 128)
        {
            return error("invalid_request");
        }
        // Serialize observations so concurrent attaches cannot publish older results after newer ones.
        let Some(mut observations) = self.browser_turn().await else {
            return error("browser_busy");
        };
        let window = observations
            .windows
            .get(&session_id)
            .cloned()
            .unwrap_or_else(crate::hyperchad_projection_window_request);
        let mut snapshot = match tokio::time::timeout(
            BACKEND_TIMEOUT,
            Box::pin(self.browser_window_snapshot(session_id, window)),
        )
        .await
        {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(reason)) => return session_error(&reason),
            Err(_) => return error("session_unavailable"),
        };
        let Ok(Ok(permissions)) = tokio::time::timeout(
            BACKEND_TIMEOUT,
            Box::pin(self.browser_permission_observation(session_id, &mut snapshot)),
        )
        .await
        else {
            return error("permission_state_unavailable");
        };
        let controls = tokio::time::timeout(
            BACKEND_TIMEOUT,
            Box::pin(self.session_controls(session_id, &snapshot)),
        )
        .await
        .ok();
        if omit_transcript {
            omit_transcript_items(&mut snapshot);
        }
        match observations.publish_scoped_observation(
            session_id,
            snapshot,
            Some(permissions),
            controls,
            self.browser_policy.clone(),
            known_policy_revision,
        ) {
            Ok(content) => content,
            Err(code) => error(code),
        }
    }

    pub(super) async fn browser_prepare_submission(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return error("unauthorized");
        }
        let message: BrowserSubmitMessage = match parse_body(&request) {
            Ok(message) => message,
            Err(code) => return error(code),
        };
        if message.submission_id.is_empty()
            || message.submission_id.len() > 128
            || message.submission_id.chars().any(char::is_control)
            || message.text.trim().is_empty()
        {
            return error("invalid_request");
        }
        let Some(_operation) = self.browser_turn().await else {
            return error("browser_busy");
        };
        if message.managed.is_some() {
            return error("already_prepared");
        }
        let action = SessionViewAction::PrepareComposerSubmission {
            session_id: message.session_id,
            submission_id: message.submission_id.clone(),
            attempt_id: message
                .attempt_id
                .unwrap_or_else(|| message.submission_id.clone()),
            text: message.text,
            placement: message.placement,
            expected_native_turn_id: message.expected_native_turn_id,
        };
        let native_only = message.native_only;
        match tokio::time::timeout(
            BACKEND_TIMEOUT,
            bcode_session_view::execute_session_view_action(&self.client, action),
        )
        .await
        {
            Ok(Ok(bcode_session_view_models::SessionViewActionOutcome::SubmissionPrepared {
                managed: None,
            })) if native_only => error("native_backend_unavailable"),
            Ok(Ok(outcome)) => json_content(&BrowserActionResponse {
                schema_version: 1,
                outcome,
                command: None,
            }),
            Ok(Err(error_value)) => error(preparation_error(&error_value)),
            Err(_) => error("preparation_unavailable"),
        }
    }

    pub(super) async fn browser_submit(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return error("unauthorized");
        }
        if request.method.as_ref() != "POST" {
            return error("method_not_allowed");
        }
        if !request.content_type().is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim() == "application/json")
        }) {
            return error("invalid_content_type");
        }
        let message = match parse_submission(request.body.as_deref().map_or(&[], AsRef::as_ref)) {
            Ok(message) => message,
            Err(code) => return error(code),
        };
        // No session creation: ambiguous retry must not create another session. Canonical
        // submission admission owns identity, exact-payload conflict checks and durable receipts.
        if message.native_only && message.managed.is_none() {
            return error("native_backend_unavailable");
        }
        let action = if let Some(retained) = message.managed {
            let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } =
                &retained.kind
            else {
                return error("invalid_managed_submission");
            };
            if submission.session_id != message.session_id.to_string()
                || submission.submission_id != message.submission_id
                || submission.text != message.text
                || message
                    .attempt_id
                    .as_ref()
                    .is_some_and(|attempt| *attempt != submission.attempt_id)
                || match &submission.placement {
                    bcode_harness_models::HarnessPlacement::NextTurn => {
                        message.placement != PromptPlacementView::FollowUp
                            || message.expected_native_turn_id.is_some()
                    }
                    bcode_harness_models::HarnessPlacement::Steer {
                        expected_native_turn_id,
                    } => {
                        message.placement != PromptPlacementView::Steering
                            || message.expected_native_turn_id.as_ref()
                                != Some(expected_native_turn_id)
                    }
                }
            {
                return error("invalid_managed_submission");
            }
            SessionViewAction::SubmitManagedMessage {
                request: Box::new(retained),
            }
        } else {
            SessionViewAction::SubmitMessage {
                submission_id: bcode_session_models::SubmissionId(message.submission_id),
                session_id: Some(message.session_id),
                launch_working_directory: None,
                text: message.text,
                placement: message.placement,
                execution: Box::default(),
            }
        };
        // Bound concurrent browser backend work: a tab waits for others for a limited time.
        // A busy response is pre-admission; clients still retain the exact operation.
        let Some(_operation) = self.browser_turn().await else {
            return error("browser_busy");
        };
        match tokio::time::timeout(
            BACKEND_TIMEOUT,
            bcode_session_view::execute_session_view_action(&self.client, action),
        )
        .await
        {
            Ok(Ok(outcome)) => json_content(&BrowserActionResponse {
                schema_version: 1,
                outcome,
                command: None,
            }),
            Ok(Err(error_value)) => error(submission_error(&error_value)),
            Err(_) => error("submission_outcome_unknown"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn observations_are_stable_changed_and_bounded() {
        let mut state = BrowserApiState::default();
        let session = SessionId::new();
        let snapshot = SessionViewSnapshot::empty();
        let first = state.observe(session, snapshot.clone()).unwrap();
        assert_eq!(state.observe(session, snapshot.clone()), Some(first));
        let mut changed = snapshot.clone();
        changed.title = Some("changed".to_owned());
        assert!(state.observe(session, changed).unwrap() > first);
        for _ in 0..MAX_CACHED_SESSIONS {
            state.observe(SessionId::new(), snapshot.clone()).unwrap();
        }
        assert_eq!(state.snapshots.len(), MAX_CACHED_SESSIONS);
        assert!(!state.snapshots.contains_key(&session));
        assert!(state.observe(session, snapshot).unwrap() > first);
    }

    fn published(content: Content) -> serde_json::Value {
        let Content::Raw { data, .. } = content else {
            panic!("expected raw JSON")
        };
        serde_json::from_slice(&data).unwrap()
    }

    #[test]
    fn an_installed_policy_revision_omits_the_unchanged_policy_from_observations() {
        let mut state = BrowserApiState::default();
        let session = SessionId::new();
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(session);
        let policy = std::sync::Arc::new(serde_json::json!({
            "schema_version": 1, "revision": "theme-1", "styles": {}, "bindings": [],
            "theme": {"large": "x".repeat(64 * 1024)},
        }));
        let full = published(
            state
                .publish_scoped_observation(
                    session,
                    snapshot.clone(),
                    None,
                    None,
                    Some(policy.clone()),
                    None,
                )
                .unwrap(),
        );
        assert_eq!(full["policy"], *policy);
        assert_eq!(full["policy_revision"], "theme-1");
        // The browser names the revision it installed: the policy is left out, the
        // observation revision is unchanged and the effective revision is still stated.
        let slim = published(
            state
                .publish_scoped_observation(
                    session,
                    snapshot.clone(),
                    None,
                    None,
                    Some(policy.clone()),
                    Some("theme-1"),
                )
                .unwrap(),
        );
        assert!(slim.get("policy").is_none());
        assert_eq!(slim["policy_revision"], "theme-1");
        assert_eq!(slim["revision"], full["revision"]);
        assert!(slim.to_string().len() < 16 * 1024);
        // A stale revision gets the complete policy again.
        let outdated = published(
            state
                .publish_scoped_observation(
                    session,
                    snapshot,
                    None,
                    None,
                    Some(policy.clone()),
                    Some("old"),
                )
                .unwrap(),
        );
        assert_eq!(outdated["policy"], *policy);
    }

    #[test]
    fn new_backend_has_a_distinct_epoch() {
        assert_ne!(
            BrowserApiState::default().epoch,
            BrowserApiState::default().epoch
        );
    }

    #[test]
    fn submission_rejects_oversize_unknown_fields_and_missing_identity() {
        assert!(parse_submission(&vec![b' '; MAX_REQUEST_BYTES + 1]).is_err());
        let valid = serde_json::json!({
            "session_id": SessionId::new(), "submission_id": "retry-1", "text": "hello"
        });
        assert!(parse_submission(&serde_json::to_vec(&valid).unwrap()).is_ok());
        for invalid in [
            serde_json::json!({"extra": true}),
            serde_json::json!({"submission_id": ""}),
            serde_json::json!({"session_id": null}),
            serde_json::json!({"text": "   "}),
        ] {
            let mut value = valid.clone();
            value
                .as_object_mut()
                .unwrap()
                .extend(invalid.as_object().unwrap().clone());
            assert!(parse_submission(&serde_json::to_vec(&value).unwrap()).is_err());
        }
    }

    #[tokio::test]
    async fn routes_reject_unauthorized_and_wrong_method_without_backend_access() {
        let state = HyperChadAppState::new(bcode_client::BcodeClient::default_endpoint(), "secret");
        let request = || {
            RouteRequest::from_path(
                "/api/session-view/not-a-session?token=secret",
                hyperchad::router::RequestInfo::default(),
            )
        };
        let decode = |content: Content| {
            let Content::Raw { data, .. } = content else {
                panic!("expected raw JSON")
            };
            serde_json::from_slice::<serde_json::Value>(&data).unwrap()
        };
        let mut unauthorized = request();
        unauthorized.query.clear();
        assert_eq!(
            decode(state.browser_snapshot(unauthorized.clone()).await)["error"],
            "unauthorized"
        );
        assert_eq!(
            decode(state.browser_submit(unauthorized).await)["error"],
            "unauthorized"
        );
        assert_eq!(
            decode(state.browser_snapshot(request()).await)["error"],
            "invalid_session"
        );
        assert_eq!(
            decode(state.browser_submit(request()).await)["error"],
            "method_not_allowed"
        );
        let mut post = request();
        post.method = "POST".parse().unwrap();
        assert_eq!(
            decode(state.browser_snapshot(post.clone()).await)["error"],
            "method_not_allowed"
        );
        assert_eq!(
            decode(state.browser_submit(post.clone()).await)["error"],
            "invalid_content_type"
        );
        post.headers
            .insert("content-type".to_owned(), "application/json".to_owned());
        post.body = Some(std::sync::Arc::new(
            vec![b' '; MAX_REQUEST_BYTES + 1].into(),
        ));
        assert_eq!(
            decode(state.browser_submit(post).await)["error"],
            "request_too_large"
        );
    }

    #[tokio::test]
    async fn registered_routes_enforce_auth_method_and_body_before_backend() {
        let state = HyperChadAppState::new(bcode_client::BcodeClient::default_endpoint(), "secret");
        let router = crate::router_from_state(state);
        for (path, method, content_type, body, expected) in [
            (
                "/api/session-view/submit-message",
                "POST",
                "application/json",
                b"{}".as_slice(),
                "unauthorized",
            ),
            (
                "/api/session-view/not-a-session?token=secret",
                "GET",
                "",
                b"".as_slice(),
                "invalid_session",
            ),
            (
                "/api/session-view/submit-message?token=secret",
                "GET",
                "",
                b"".as_slice(),
                "method_not_allowed",
            ),
            (
                "/api/session-view/submit-message?token=secret",
                "POST",
                "text/plain",
                b"{}".as_slice(),
                "invalid_content_type",
            ),
            (
                "/api/session-view/submit-message?token=secret",
                "POST",
                "application/json",
                b"{}".as_slice(),
                "invalid_request",
            ),
        ] {
            let mut request =
                RouteRequest::from_path(path, hyperchad::router::RequestInfo::default());
            request.method = method.parse().unwrap();
            request
                .headers
                .insert("content-type".to_owned(), content_type.to_owned());
            request.body = Some(std::sync::Arc::new(body.to_vec().into()));
            let content = router.navigate(request).await.unwrap().unwrap();
            let Content::Raw { data, .. } = content else {
                panic!("expected raw JSON")
            };
            let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(value["error"], expected);
        }
    }

    #[tokio::test]
    async fn session_routes_have_the_access_rules_of_the_others() {
        let state = HyperChadAppState::new(bcode_client::BcodeClient::default_endpoint(), "secret")
            .with_browser_origins(&["http://127.0.0.1:1".to_owned()])
            .unwrap();
        let router = crate::router_from_state(state);
        let long = format!(r#"{{"filter":"{}"}}"#, "x".repeat(2000));
        let huge = format!(r#"{{"filter":"{}"}}"#, "x".repeat(MAX_REQUEST_BYTES));
        let json = "application/json";
        for path in ["/api/sessions", "/api/sessions/create"] {
            for (query, origin, method, content_type, body, expected) in [
                ("", None, "POST", json, "{}", "unauthorized"),
                ("?token=wrong", None, "POST", json, "{}", "unauthorized"),
                (
                    "?token=secret",
                    Some("https://evil.example"),
                    "POST",
                    json,
                    "{}",
                    "unauthorized",
                ),
                ("?token=secret", None, "GET", json, "", "method_not_allowed"),
                (
                    "?token=secret",
                    Some("http://127.0.0.1:1"),
                    "POST",
                    "text/plain",
                    "{}",
                    "invalid_content_type",
                ),
                (
                    "?token=secret",
                    None,
                    "POST",
                    json,
                    r#"{"scope":"/"}"#,
                    "invalid_request",
                ),
                (
                    "?token=secret",
                    None,
                    "POST",
                    json,
                    &long,
                    "invalid_request",
                ),
                (
                    "?token=secret",
                    None,
                    "POST",
                    json,
                    &huge,
                    "request_too_large",
                ),
            ] {
                let mut request = RouteRequest::from_path(
                    &format!("{path}{query}"),
                    hyperchad::router::RequestInfo::default(),
                );
                request.method = method.parse().unwrap();
                request
                    .headers
                    .insert("content-type".to_owned(), content_type.to_owned());
                if let Some(origin) = origin {
                    request
                        .headers
                        .insert("origin".to_owned(), origin.to_owned());
                }
                request.body = Some(std::sync::Arc::new(body.as_bytes().to_vec().into()));
                let value = published(router.navigate(request).await.unwrap().unwrap());
                assert_eq!(
                    value["error"], expected,
                    "{path}{query} {method} {origin:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_new_session_needs_an_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        let state = HyperChadAppState::new_in_working_directory(
            bcode_client::BcodeClient::default_endpoint(),
            "secret",
            root.path().to_path_buf(),
        );
        let mut request = RouteRequest::from_path(
            "/api/sessions/create?token=secret",
            hyperchad::router::RequestInfo::default(),
        );
        request.method = "POST".parse().unwrap();
        request
            .headers
            .insert("content-type".to_owned(), "application/json".to_owned());
        request.body = Some(std::sync::Arc::new(
            br#"{"directory":"missing"}"#.to_vec().into(),
        ));
        let value = published(state.browser_create_session(request).await);
        assert_eq!(value["error"], "invalid_directory");
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains("not accessible")
        );
    }

    #[test]
    fn a_session_that_does_not_open_says_why() {
        let refused = |code: &str| {
            published(session_error(&bcode_client::ClientError::Server {
                code: code.to_owned(),
                message: "private detail /home/user".to_owned(),
            }))
        };
        let mut messages = std::collections::BTreeSet::new();
        for code in [
            "session_not_found",
            "session_active_elsewhere",
            "session_repair_required",
        ] {
            let value = refused(code);
            assert_eq!(value["error"], code);
            let message = value["message"].as_str().unwrap().to_owned();
            assert!(!message.contains("private detail"), "{message}");
            messages.insert(message);
        }
        assert_eq!(messages.len(), 3, "{messages:?}");
        for passing in ["daemon_busy", "session_database_locked"] {
            assert_eq!(refused(passing)["error"], "session_unavailable");
        }
    }

    #[tokio::test]
    async fn a_request_waits_for_the_one_of_another_tab() {
        let state = HyperChadAppState::new(bcode_client::BcodeClient::default_endpoint(), "secret");
        let other = state.browser_api.lock().await;
        let turn = state.browser_turn();
        tokio::pin!(turn);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut turn)
                .await
                .is_err()
        );
        drop(other);
        assert!(turn.await.is_some());
    }

    #[tokio::test]
    async fn narrow_routes_reject_unauthorized_methods_and_stale_guards() {
        let state = HyperChadAppState::new(bcode_client::BcodeClient::default_endpoint(), "secret");
        let router = crate::router_from_state(state);
        for endpoint in ["history", "control"] {
            for (token, method, body, expected) in [
                ("wrong", "POST", "{}".to_owned(), "unauthorized"),
                ("secret", "GET", "{}".to_owned(), "method_not_allowed"),
                ("secret", "POST", "{}".to_owned(), "invalid_request"),
                (
                    "secret",
                    "POST",
                    if endpoint == "history" {
                        serde_json::json!({"session_id": SessionId::new(), "epoch": SessionId::new(), "revision": 1, "direction": "older"}).to_string()
                    } else {
                        serde_json::json!({"session_id": SessionId::new(), "epoch": SessionId::new(), "revision": 1, "action": {"type": "permission", "permission_id": "p", "approved": true, "remember": false}}).to_string()
                    },
                    "stale_observation",
                ),
            ] {
                let mut request = RouteRequest::from_path(
                    &format!("/api/session-view/{endpoint}?token={token}"),
                    hyperchad::router::RequestInfo::default(),
                );
                request.method = method.parse().unwrap();
                request
                    .headers
                    .insert("content-type".to_owned(), "application/json".to_owned());
                request.body = Some(std::sync::Arc::new(body.into_bytes().into()));
                let Content::Raw { data, .. } = router.navigate(request).await.unwrap().unwrap()
                else {
                    panic!("expected JSON")
                };
                let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(value["error"], expected);
            }
        }
    }

    #[test]
    fn slim_snapshots_keep_non_transcript_state() {
        let session = SessionId::new();
        let mut view = bcode_session_view::SessionView::new();
        view.apply_event(&bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 1,
            session_id: session,
            provenance: None,
            kind: bcode_session_models::SessionEventKind::AssistantMessage {
                text: "transcript".to_owned(),
            },
        });
        let mut snapshot = view.into_snapshot();
        snapshot.title = Some("kept".to_owned());
        snapshot.transcript.source_start_sequence = Some(1);
        snapshot.transcript.has_older_history = true;
        assert!(!snapshot.transcript.items.is_empty(), "fixture has items");
        let before = snapshot.clone();
        omit_transcript_items(&mut snapshot);
        assert!(snapshot.transcript.items.is_empty() && snapshot.text_streams.is_empty());
        assert_eq!(snapshot.title, before.title);
        assert_eq!(
            (
                snapshot.transcript.source_start_sequence,
                snapshot.transcript.has_older_history
            ),
            (
                before.transcript.source_start_sequence,
                before.transcript.has_older_history
            )
        );
        assert_eq!(snapshot.interactions, before.interactions);
        assert_eq!(snapshot.runtime, before.runtime);
    }

    #[tokio::test]
    async fn snapshot_rejects_unknown_transcript_modes_before_backend_access() {
        let state = HyperChadAppState::new(bcode_client::BcodeClient::default_endpoint(), "secret");
        let request = RouteRequest::from_path(
            &format!(
                "/api/session-view/{}?token=secret&transcript=full",
                SessionId::new()
            ),
            hyperchad::router::RequestInfo::default(),
        );
        let Content::Raw { data, .. } = state.browser_snapshot(request).await else {
            panic!("expected raw JSON")
        };
        let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(value["error"], "invalid_request");
    }

    #[test]
    fn submission_errors_distinguish_rejection_from_ambiguous_receipt_without_details() {
        let rejected = bcode_client::ClientError::Server {
            code: "invalid_turn_admission".to_owned(),
            message: "private token and provider detail".to_owned(),
        };
        assert_eq!(submission_error(&rejected), "submission_rejected");
        assert_eq!(
            submission_error(&bcode_client::ClientError::Server {
                code: "session_operation_failed".to_owned(),
                message: "potential post-commit failure".to_owned(),
            }),
            "submission_outcome_unknown"
        );
        assert_eq!(
            submission_error(&bcode_client::ClientError::UnexpectedResponse),
            "submission_outcome_unknown"
        );
        assert_eq!(
            submission_error(&bcode_client::ClientError::RequestTimeout {
                timeout: std::time::Duration::from_secs(1),
            }),
            "submission_outcome_unknown"
        );
    }

    #[test]
    fn preparation_errors_tell_a_refusal_to_steer_from_what_another_try_may_change() {
        let server = |code: &str| bcode_client::ClientError::Server {
            code: code.to_owned(),
            message: "private provider detail".to_owned(),
        };
        assert_eq!(
            preparation_error(&server(bcode_client::harness::STEERING_UNAVAILABLE_CODE)),
            "steering_unavailable"
        );
        for error in [
            server("managed_session_unavailable"),
            bcode_client::ClientError::UnexpectedResponse,
        ] {
            assert_eq!(preparation_error(&error), "preparation_unavailable");
        }
    }

    #[test]
    fn serialization_stops_at_bound_without_partial_response() {
        let mut writer = BoundedJson::new();
        assert!(writer.write_all(&vec![b'x'; MAX_RESPONSE_BYTES]).is_ok());
        assert!(writer.write_all(b"x").is_err());
        assert_eq!(writer.bytes.len(), MAX_RESPONSE_BYTES);
        let response = json_content(&"x".repeat(MAX_RESPONSE_BYTES));
        let Content::Raw { data, .. } = response else {
            panic!("expected raw JSON")
        };
        let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(value["error"], "response_too_large");
    }

    #[test]
    fn controls_timeout_evicts_cached_catalog_bumps_revision_and_recovers_cleanly() {
        let mut api = BrowserApiState::default();
        let session_id = SessionId::new();
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(session_id);
        let controls = bcode_session_view_models::controls::SessionControlsCatalog {
            can_compact: true,
            can_rename: true,
            ..Default::default()
        };
        let mut client_surface =
            bcode_tui_web::SessionSurface::new(session_id.to_string(), 80, 20).unwrap();

        let publish = |api: &mut BrowserApiState,
                       controls: Option<
            bcode_session_view_models::controls::SessionControlsCatalog,
        >| {
            let Content::Raw { data, .. } = api
                .publish_scoped_observation(
                    session_id,
                    snapshot.clone(),
                    None,
                    controls,
                    None,
                    None,
                )
                .unwrap()
            else {
                panic!("expected JSON content");
            };
            let raw = String::from_utf8(data.to_vec()).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            (raw, parsed)
        };
        let has_controls =
            |surface: &bcode_tui_web::SessionSurface| surface.session_controls().is_some();

        // 1. Initial observation with controls.
        let (raw1, v1) = publish(&mut api, Some(controls.clone()));
        assert_eq!(v1["revision"], 1);
        assert!(api.controls.contains_key(&session_id));
        client_surface.accept_snapshot(&raw1).unwrap();
        assert!(has_controls(&client_surface));

        // 2. Identical observation with controls keeps same revision.
        let (raw1_same, v1_same) = publish(&mut api, Some(controls.clone()));
        assert_eq!(v1_same["revision"], 1);
        client_surface.accept_snapshot(&raw1_same).unwrap();

        // 3. Controls timeout (Some -> None) MUST bump revision and evict cached controls.
        let (raw2, v2) = publish(&mut api, None);
        assert_eq!(v2["revision"], 2);
        assert!(v2.get("controls").is_none());
        assert!(!api.controls.contains_key(&session_id));
        client_surface.accept_snapshot(&raw2).unwrap();
        assert!(!has_controls(&client_surface));

        // 4. Subsequent None -> None keeps revision 2.
        let (raw2_same, v2_same) = publish(&mut api, None);
        assert_eq!(v2_same["revision"], 2);
        client_surface.accept_snapshot(&raw2_same).unwrap();

        // 5. Recovery (None -> Some) bumps revision again and restores controls.
        let (raw3, v3) = publish(&mut api, Some(controls));
        assert_eq!(v3["revision"], 3);
        assert!(api.controls.contains_key(&session_id));
        client_surface.accept_snapshot(&raw3).unwrap();
        assert!(has_controls(&client_surface));
    }
}
