//! Bounded full-observation acceptance and exact submission retry state.
use std::collections::BTreeSet;

use bcode_session_view_models::controls::{
    BrowserCommandResult, MAX_COMMAND_INPUT_BYTES, SessionControlsCatalog, normalize_session_name,
    parse_slash_command_name,
};
use bcode_session_view_models::{
    ManagedComposerResponseKind, SessionViewActionOutcome, SessionViewSnapshot,
};
use serde::{Deserialize, Serialize};

/// Maximum encoded request body, for submissions, controls and artifact ranges (also enforced
/// by the HTTP bridge).
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// Maximum snapshot, action response or live batch, before parsing.
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    schema_version: u16,
    epoch: String,
    revision: u64,
    snapshot: SessionViewSnapshot,
    #[serde(default)]
    controls: Option<SessionControlsCatalog>,
    #[serde(default, rename = "policy")]
    policy: Option<serde_json::Value>,
    /// Revision of the effective policy when the backend omitted an unchanged policy.
    #[serde(default)]
    policy_revision: Option<String>,
}

impl Observation {
    /// Keep only the policy's identity (its content-hash revision): the policy itself is
    /// installed by the surface, and observations compare by revision.
    fn retain_policy_identity(&mut self) {
        if let Some(revision) = self
            .policy
            .take()
            .and_then(|policy| policy.get("revision")?.as_str().map(str::to_owned))
        {
            self.policy_revision = Some(revision);
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    #[serde(rename = "submission_id")]
    identity: String,
    #[serde(default)]
    attempt_id: Option<String>,
    /// Unmodified editor text, retained when native command syntax is normalized.
    #[serde(default)]
    draft_text: Option<String>,
    #[serde(rename = "session_id")]
    session: String,
    text: String,
    placement: String,
    #[serde(default)]
    native_only: bool,
    #[serde(default = "legacy_prepared")]
    prepared: bool,
    #[serde(default)]
    managed: Option<bcode_session_view_models::ManagedComposerRequest>,
    #[serde(default)]
    expected_native_turn_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum BrowserControl {
    CancelTurn {
        turn_id: String,
    },
    Permission {
        permission_id: String,
        approved: bool,
        remember: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remember_scope: Option<bcode_session_models::PermissionRememberScope>,
    },
    PermissionBatch {
        batch_id: String,
        approved: bool,
    },
    FenceApproval {
        page_id: String,
        source_digest: String,
    },
    Interaction {
        interaction_id: String,
        input: BrowserInteractionInput,
    },
    SetModel {
        provider_plugin_id: String,
        model_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_reference: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_auth_binding: Option<String>,
    },
    SetAgent {
        agent_id: String,
    },
    SetReasoning {
        #[serde(default)]
        effort: Option<String>,
    },
    CompactContext,
    RenameSession {
        #[serde(default)]
        name: Option<String>,
    },
    RunCommand {
        input: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum BrowserInteractionInput {
    Activate {
        control_id: String,
    },
    Change {
        control_id: String,
        value: serde_json::Value,
    },
    Focus {
        control_id: String,
    },
    Blur {
        control_id: String,
    },
    Navigate {
        direction: BrowserNavigation,
    },
    Submit {
        value: Option<serde_json::Value>,
    },
    Cancel,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BrowserNavigation {
    Next,
    Previous,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    schema_version: u16,
    session: String,
    pending: Option<Submission>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionResponse {
    schema_version: u16,
    outcome: SessionViewActionOutcome,
    #[serde(default)]
    command: Option<BrowserCommandResult>,
}

/// A submission whose durable receipt was verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledSubmission {
    /// Submission identity.
    pub identity: String,
    /// Dispatched text.
    pub text: String,
    /// Unmodified editor text the submission was prepared from.
    pub draft: String,
    /// Canonical sequence of the accepting event, when the receipt names one.
    pub sequence: Option<u64>,
}

/// What an answer of the backend settled about a submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settlement {
    /// It was taken.
    Sent(SettledSubmission),
    /// It certainly was not, so its draft is free to be sent again.
    Refused(RefusedSubmission),
}

/// A submission that was dropped, as it certainly was not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedSubmission {
    /// Unmodified editor text the submission was prepared from.
    pub draft: String,
    /// Why it cannot be sent, for the reader.
    pub reason: &'static str,
}

pub const TOO_LONG: &str =
    "This message is too long to send from the browser. Shorten it, or put the text into a file.";
const NO_NATIVE_BACKEND: &str = "This session has no native backend, so the message was not sent. Without its /native command it goes to the model.";
const NO_STEERING: &str =
    "The agent cannot take a message into its running turn now, so it was not sent.";
const UNRESOLVED: &str = "native delivery unresolved; exact input retained";
const NOT_TAKEN: &str = "The agent did not take the message.";

/// Accepted semantic snapshot and one unresolved exact submission.
/// Epoch changes require a new adapter, not silent reuse of old interaction state.
pub struct SnapshotState {
    session: String,
    accepted: Option<Observation>,
    pending: Option<Submission>,
}

impl SnapshotState {
    /// Bind this adapter to one explicitly selected session UUID.
    ///
    /// # Errors
    /// Returns a fixed diagnostic for an invalid session identity.
    pub fn new(session: String) -> Result<Self, &'static str> {
        if !uuid(&session) {
            return Err("invalid session identity");
        }
        Ok(Self {
            session,
            accepted: None,
            pending: None,
        })
    }

    /// Accept an atomic full observation; failure leaves the previous one intact. Returns
    /// `false` for a repeat of the accepted revision.
    ///
    /// # Errors
    /// Rejects oversized, malformed, stale, wrong-session, changed-epoch,
    /// duplicate-item, conflicting-revision and unsupported-schema observations, and
    /// execution lifecycles beyond presentation bounds.
    pub fn accept(&mut self, json: &str) -> Result<bool, &'static str> {
        if json.len() > MAX_RESPONSE_BYTES {
            return Err("response too large");
        }
        let mut next: Observation = serde_json::from_str(json).map_err(|_| "invalid snapshot")?;
        next.retain_policy_identity();
        if next.schema_version != 1
            || next.snapshot.schema_version != SessionViewSnapshot::SCHEMA_VERSION
            || !uuid(&next.epoch)
            || next
                .snapshot
                .session_id
                .as_ref()
                .map(ToString::to_string)
                .as_deref()
                != Some(self.session.as_str())
        {
            return Err("unsupported snapshot identity or schema");
        }
        if !next.snapshot.execution_lifecycle.is_bounded() {
            return Err("execution lifecycle exceeds presentation bounds");
        }
        if next
            .controls
            .as_ref()
            .is_some_and(|controls| !controls.is_bounded())
        {
            return Err("session controls exceed presentation bounds");
        }
        let mut ids = BTreeSet::new();
        if next
            .snapshot
            .transcript
            .items
            .iter()
            .any(|item| !ids.insert(&item.id))
        {
            return Err("duplicate transcript identity");
        }
        if let Some(previous) = &self.accepted {
            if next.epoch != previous.epoch {
                return Err("server epoch changed; remount required");
            }
            if next.revision < previous.revision {
                return Err("stale snapshot");
            }
            if next.revision == previous.revision {
                return if next.snapshot == previous.snapshot
                    && next.controls == previous.controls
                    && next.policy_revision == previous.policy_revision
                {
                    Ok(false)
                } else {
                    Err("conflicting snapshot revision")
                };
            }
        }
        self.accepted = Some(next);
        Ok(true)
    }

    /// Prepare an observation-scoped canonical artifact range for a resident transcript item.
    /// Callers name the item and a reference key, never a filesystem path or storage URI; the
    /// request carries the item's canonical artifact identity, because the transcript the
    /// browser renders comes from its own engine, not from the observed snapshot.
    ///
    /// # Errors
    /// Rejects a missing observation, items without an artifact result, unknown reference keys,
    /// empty ranges or ranges over 128 KiB, offsets past the reference's length and oversized
    /// requests.
    pub fn prepare_artifact(
        &self,
        item: &bcode_session_view_models::TranscriptViewItem,
        reference_key: &str,
        offset: u64,
        length: u32,
    ) -> Result<String, &'static str> {
        let accepted = self.accepted.as_ref().ok_or("missing observation")?;
        if length == 0 || length > 128 * 1024 {
            return Err("invalid artifact range");
        }
        let bcode_session_view_models::TranscriptViewItemKind::ToolInvocation { tool } = &item.kind
        else {
            return Err("unsupported artifact");
        };
        let Some(bcode_session_view_models::ToolResultView::Artifact { artifact }) = &tool.result
        else {
            return Err("unsupported artifact");
        };
        let reference = artifact
            .artifact
            .refs
            .iter()
            .find(|reference| reference.key == reference_key)
            .ok_or("stale artifact")?;
        if reference.byte_len.is_some_and(|length| offset > length) {
            return Err("invalid artifact range");
        }
        let json = serde_json::to_string(&serde_json::json!({
            "session_id": self.session, "epoch": accepted.epoch, "revision": accepted.revision,
            "item_id": item.id.get(), "artifact_id": artifact.artifact.artifact_id,
            "reference_key": reference_key, "offset": offset, "length": length,
        }))
        .map_err(|_| "invalid artifact request")?;
        if json.len() > MAX_REQUEST_BYTES {
            return Err("request too large");
        }
        Ok(json)
    }

    /// Prepare one bounded range of reference `reference_key` of the session artifact
    /// `artifact_id` (a page's library), named by its canonical identity.
    ///
    /// # Errors
    /// Rejects a missing observation, invalid ranges and oversized requests.
    pub fn prepare_artifact_reference(
        &self,
        artifact_id: &str,
        reference_key: &str,
        offset: u64,
        length: u32,
    ) -> Result<String, &'static str> {
        let accepted = self.accepted.as_ref().ok_or("missing observation")?;
        if length == 0 || length > 128 * 1024 || artifact_id.is_empty() {
            return Err("invalid artifact range");
        }
        let json = serde_json::to_string(&serde_json::json!({
            "session_id": self.session, "epoch": accepted.epoch, "revision": accepted.revision,
            "item_id": "page-library", "artifact_id": artifact_id,
            "reference_key": reference_key, "offset": offset, "length": length,
        }))
        .map_err(|_| "invalid artifact request")?;
        if json.len() > MAX_REQUEST_BYTES {
            return Err("request too large");
        }
        Ok(json)
    }

    /// Prepare only a narrow browser permission or permission batch decision, fence approval,
    /// turn cancellation, or producer-owned interaction input.
    /// This does not retain a retry receipt or authorize arbitrary session actions.
    ///
    /// # Errors
    /// Rejects malformed/oversized input, unsupported operations, a missing observation,
    /// nonpending IDs, inactive turns and remember choices the permission does not offer.
    pub fn prepare_control(&self, json: &str) -> Result<String, &'static str> {
        if json.len() > MAX_REQUEST_BYTES {
            return Err("request too large");
        }
        let action: BrowserControl =
            serde_json::from_str(json).map_err(|_| "invalid browser control")?;
        let snapshot = self.snapshot().ok_or("missing observation")?;
        self.validate_control(snapshot, &action)?;
        self.browser_request("action", &action)
    }

    fn validate_control(
        &self,
        snapshot: &SessionViewSnapshot,
        action: &BrowserControl,
    ) -> Result<(), &'static str> {
        match action {
            BrowserControl::CancelTurn { turn_id } => {
                if turn_id.is_empty() || snapshot.runtime.active_turn_id.as_ref() != Some(turn_id) {
                    return Err("stale browser control");
                }
            }
            BrowserControl::Permission {
                permission_id,
                approved,
                remember,
                remember_scope,
            } => {
                if !snapshot.permissions.iter().any(|value| {
                    value.permission_id == *permission_id
                        && !value.resolved
                        && (!*remember || value.can_remember)
                        && remember_scope.is_none_or(|scope| {
                            *approved
                                && value
                                    .remember_options
                                    .iter()
                                    .any(|option| option.scope == scope)
                        })
                }) {
                    return Err("stale browser control");
                }
            }
            BrowserControl::FenceApproval {
                page_id,
                source_digest,
            } => {
                let key =
                    bcode_session_view_models::pages::page_resources_key(page_id, source_digest);
                if snapshot
                    .page_resources
                    .get(&key)
                    .is_none_or(|state| state.pending.is_empty())
                {
                    return Err("stale browser control");
                }
            }
            BrowserControl::PermissionBatch { batch_id, .. } => {
                if !snapshot.permissions.iter().any(|value| {
                    !value.resolved
                        && value
                            .batch
                            .as_ref()
                            .is_some_and(|batch| batch.batch_id == *batch_id)
                }) {
                    return Err("stale browser control");
                }
            }
            BrowserControl::Interaction { interaction_id, .. } => {
                if !snapshot
                    .interactions
                    .iter()
                    .any(|value| value.interaction_id == *interaction_id && !value.resolved)
                {
                    return Err("stale browser control");
                }
            }
            _ => self.validate_session_control(snapshot, action)?,
        }
        Ok(())
    }

    fn validate_session_control(
        &self,
        snapshot: &SessionViewSnapshot,
        action: &BrowserControl,
    ) -> Result<(), &'static str> {
        let controls = self.controls().ok_or("stale browser control")?;
        match action {
            BrowserControl::SetModel {
                provider_plugin_id,
                model_id,
                account_reference,
                external_auth_binding,
            } => {
                if controls
                    .find_available_model(
                        provider_plugin_id,
                        model_id,
                        account_reference.as_deref(),
                        external_auth_binding.as_deref(),
                    )
                    .is_none()
                {
                    return Err("stale browser control");
                }
            }
            BrowserControl::SetAgent { agent_id } => {
                if controls.find_available_agent(agent_id).is_none() {
                    return Err("stale browser control");
                }
            }
            BrowserControl::SetReasoning { effort } => {
                if !controls.allows_effort(effort.as_deref()) {
                    return Err("stale browser control");
                }
            }
            BrowserControl::CompactContext => {
                if !controls.can_compact || snapshot.runtime.active_turn_id.is_some() {
                    return Err("stale browser control");
                }
            }
            BrowserControl::RenameSession { name } => {
                if !controls.can_rename {
                    return Err("stale browser control");
                }
                normalize_session_name(name.as_deref()).map_err(|_| "invalid browser control")?;
            }
            BrowserControl::RunCommand { input } => {
                if input.len() > MAX_COMMAND_INPUT_BYTES
                    || input.trim().is_empty()
                    || input
                        .chars()
                        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
                {
                    return Err("invalid browser control");
                }
                let name = parse_slash_command_name(input).ok_or("invalid browser control")?;
                if controls.find_command(name).is_none() {
                    return Err("stale browser control");
                }
            }
            _ => return Err("invalid browser control"),
        }
        Ok(())
    }

    fn browser_request(
        &self,
        field: &str,
        payload: &impl Serialize,
    ) -> Result<String, &'static str> {
        let accepted = self.accepted.as_ref().ok_or("missing observation")?;
        let mut value = serde_json::json!({ "session_id": self.session, "epoch": accepted.epoch, "revision": accepted.revision });
        value[field] = serde_json::to_value(payload).map_err(|_| "invalid browser request")?;
        let json = serde_json::to_string(&value).map_err(|_| "invalid browser request")?;
        if json.len() > MAX_REQUEST_BYTES {
            return Err("request too large");
        }
        Ok(json)
    }

    /// Validate a narrow control response; it is not an idempotency receipt.
    /// The host must refresh after every attempt, including transport ambiguity.
    ///
    /// # Errors
    /// Rejects oversized, malformed, unsupported-schema and unrelated application outcomes.
    pub fn accept_control(&self, action_json: &str, json: &str) -> Result<(), &'static str> {
        if action_json.len() > MAX_REQUEST_BYTES || json.len() > MAX_RESPONSE_BYTES {
            return Err("response too large");
        }
        let action: BrowserControl =
            serde_json::from_str(action_json).map_err(|_| "invalid browser control")?;
        let response: ActionResponse =
            serde_json::from_str(json).map_err(|_| "invalid control response")?;
        if response.schema_version != 1 {
            return Err("unsupported control schema");
        }
        match (action, response.outcome) {
            (BrowserControl::CancelTurn { .. }, SessionViewActionOutcome::Cancelled { .. }) => {
                Ok(())
            }
            (
                BrowserControl::Permission { .. },
                SessionViewActionOutcome::PermissionResolved { .. },
            )
            | (
                BrowserControl::PermissionBatch { .. },
                SessionViewActionOutcome::PermissionBatchResolved { .. },
            )
            | (
                BrowserControl::Interaction { .. },
                SessionViewActionOutcome::None
                | SessionViewActionOutcome::InteractionResolved { .. },
            )
            | (
                BrowserControl::FenceApproval { .. }
                | BrowserControl::SetModel { .. }
                | BrowserControl::SetAgent { .. }
                | BrowserControl::SetReasoning { .. },
                SessionViewActionOutcome::None,
            )
            | (BrowserControl::CompactContext, SessionViewActionOutcome::ContextCompacted { .. })
            | (
                BrowserControl::RenameSession { .. },
                SessionViewActionOutcome::SessionRenamed { .. },
            ) => Ok(()),
            (BrowserControl::RunCommand { .. }, SessionViewActionOutcome::None)
                if response.command.is_some() =>
            {
                Ok(())
            }
            _ => Err("unmatched control response"),
        }
    }

    /// Export only the unresolved operation for caller-owned in-memory recovery.
    /// Observations, revisions and presentation geometry never cross a remount.
    ///
    /// # Errors
    /// Returns an error if serialization fails.
    pub fn export_recovery(&self) -> Result<String, &'static str> {
        serde_json::to_string(&Recovery {
            schema_version: 1,
            session: self.session.clone(),
            pending: self.pending.clone(),
        })
        .map_err(|_| "invalid recovery state")
    }

    /// Restore an exact unresolved submission into a fresh adapter only.
    /// This is not a durable resume token and conveys no backend authority.
    ///
    /// # Errors
    /// Rejects oversized, malformed, foreign or unsupported recovery, invalid
    /// submissions, and attempts to overwrite already initialized state.
    pub fn restore_recovery(&mut self, json: &str) -> Result<(), &'static str> {
        if self.accepted.is_some() || self.pending.is_some() || json.len() > MAX_REQUEST_BYTES * 2 {
            return Err("invalid recovery state");
        }
        let recovery: Recovery =
            serde_json::from_str(json).map_err(|_| "invalid recovery state")?;
        if recovery.schema_version != 1 || recovery.session != self.session {
            return Err("invalid recovery identity or schema");
        }
        if let Some(pending) = &recovery.pending
            && (pending.session != self.session
                || !uuid(&pending.identity)
                || pending.text.trim().is_empty()
                || !matches!(pending.placement.as_str(), "steering" | "follow_up")
                || serde_json::to_vec(pending)
                    .map_err(|_| "invalid recovery submission")?
                    .len()
                    > MAX_REQUEST_BYTES)
        {
            return Err("invalid recovery submission");
        }
        if let Some(pending) = &recovery.pending
            && let Some(request) = &pending.managed
        {
            request
                .request()
                .map_err(|_| "invalid recovered native request")?
                .validate()
                .map_err(|_| "invalid recovered native request")?;
            let bcode_session_view_models::ManagedComposerRequestKind::Submit {
                submission, ..
            } = &request.kind
            else {
                return Err("invalid recovered native operation");
            };
            if !pending.prepared
                || submission.submission_id != pending.identity
                || submission.attempt_id
                    != pending.attempt_id.as_deref().unwrap_or(&pending.identity)
                || submission.session_id != pending.session
                || submission.text != pending.text
                || !composer_placement_matches(
                    request,
                    &pending.placement,
                    pending.expected_native_turn_id.as_deref(),
                )
            {
                return Err("recovered native input mismatch");
            }
        }
        self.pending = recovery.pending;
        Ok(())
    }

    /// Revision of the accepted canonical observation, for committed input fencing.
    #[must_use]
    pub fn revision(&self) -> Option<u64> {
        self.accepted.as_ref().map(|value| value.revision)
    }

    /// The unmodified accepted semantic snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Option<&SessionViewSnapshot> {
        self.accepted.as_ref().map(|value| &value.snapshot)
    }

    /// The accepted session controls catalog, when published by the backend.
    #[must_use]
    pub fn controls(&self) -> Option<&SessionControlsCatalog> {
        self.accepted
            .as_ref()
            .and_then(|value| value.controls.as_ref())
    }

    /// Whether a message of `text` exceeds what one request may carry, its native envelope (which
    /// repeats the text) included.
    #[must_use]
    pub fn submission_too_long(&self, text: &str) -> bool {
        // Identities, placement and the other fields of the payload.
        const ENVELOPE: usize = 2048;
        // A managed session whose model is not known yet is caught when its preparation arrives.
        let copies = 1
            + usize::from(text.starts_with("/native "))
            + usize::from(
                self.snapshot()
                    .is_some_and(|snapshot| snapshot.runtime.managed_model.is_some()),
            );
        serde_json::to_string(text)
            .is_ok_and(|json| json.len() * copies + ENVELOPE > MAX_REQUEST_BYTES)
    }

    /// Retain an exact submit payload. Never replace an unresolved operation.
    ///
    /// # Errors
    /// Rejects invalid identity, empty text, incomplete `/native` commands, absent snapshot and
    /// oversized body. None of these apply while an operation is unresolved: its payload is
    /// returned instead.
    pub fn prepare_submission(
        &mut self,
        identity: String,
        text: String,
    ) -> Result<String, &'static str> {
        if self.pending.is_some() {
            return self.retry_submission().ok_or("missing submission");
        }
        if !uuid(&identity) || text.trim().is_empty() || self.accepted.is_none() {
            return Err("invalid submission");
        }
        let native_only = text.starts_with("/native steer ") || text.starts_with("/native next ");
        let draft = text.clone();
        let (placement, expected_native_turn_id, text) =
            if let Some(rest) = text.strip_prefix("/native steer ") {
                let (expected, text) = rest
                    .split_once(char::is_whitespace)
                    .ok_or("usage: /native steer <expected-native-turn> <text>")?;
                if expected.is_empty() || text.trim().is_empty() {
                    return Err("empty native steering input");
                }
                (
                    "steering".to_owned(),
                    Some(expected.to_owned()),
                    text.trim_start().to_owned(),
                )
            } else if let Some(text) = text.strip_prefix("/native next ") {
                if text.trim().is_empty() {
                    return Err("empty native input");
                }
                ("follow_up".to_owned(), None, text.trim_start().to_owned())
            } else {
                ("follow_up".to_owned(), None, text)
            };
        let next = Submission {
            attempt_id: Some(format!("attempt-{identity}")),
            identity,
            // The text counts against the request limit, so name it twice only when it differs.
            draft_text: (draft != text).then_some(draft),
            session: self.session.clone(),
            text,
            placement,
            prepared: false,
            managed: None,
            expected_native_turn_id,
            native_only,
        };
        let body = serde_json::to_string(&next).map_err(|_| "invalid submission")?;
        if body.len() > MAX_REQUEST_BYTES {
            return Err("request too large");
        }
        self.pending = Some(next);
        Ok(body)
    }

    /// Exact retained payload, including its original identity, for ambiguous retries.
    #[must_use]
    pub fn retry_submission(&self) -> Option<String> {
        self.pending
            .as_ref()
            .and_then(|pending| serde_json::to_string(pending).ok())
    }

    /// Identity and dispatched text of the unresolved submission, if any.
    #[must_use]
    pub fn pending_submission(&self) -> Option<(String, String)> {
        self.pending
            .as_ref()
            .map(|pending| (pending.identity.clone(), pending.text.clone()))
    }

    /// Unmodified editor text the unresolved submission was prepared from, if any.
    #[must_use]
    pub fn pending_draft(&self) -> Option<&str> {
        let pending = self.pending.as_ref()?;
        Some(pending.draft_text.as_ref().unwrap_or(&pending.text))
    }

    /// Whether the exact pending operation still needs non-mutating backend preparation.
    #[must_use]
    pub fn needs_preparation(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| !pending.prepared)
    }

    /// Retain preparation before native dispatch; an existing captured envelope is immutable.
    /// This rewrites the retained payload, so send what [`Self::retry_submission`] returns
    /// afterwards. An input over the request limit and a `/native` one without a native backend can
    /// never be sent, and nothing was sent yet: the submission is dropped then, and returned.
    ///
    /// # Errors
    /// Rejects oversized, malformed, mismatched or non-preparation responses and a missing or
    /// already prepared submission. It is retained then.
    pub fn accept_preparation(
        &mut self,
        json: &str,
    ) -> Result<Option<RefusedSubmission>, &'static str> {
        let candidate = Self::matching(self.unprepared()?, json)?;
        if candidate.native_only && candidate.managed.is_none() {
            return self.refuse(NO_NATIVE_BACKEND).map(Some);
        }
        let length = serde_json::to_vec(&candidate)
            .map_err(|_| "invalid prepared input")?
            .len();
        if length > MAX_REQUEST_BYTES {
            return self.refuse(TOO_LONG).map(Some);
        }
        self.pending = Some(candidate);
        Ok(None)
    }

    /// Drop the unresolved submission when the backend refused to prepare it for good. Returns
    /// `None` when another try may work, for which it is retained.
    ///
    /// # Errors
    /// Rejects a missing submission and one that is prepared already, which may have been sent.
    pub fn refuse_preparation(
        &mut self,
        code: &str,
    ) -> Result<Option<RefusedSubmission>, &'static str> {
        self.unprepared()?;
        let reason = match code {
            "native_backend_unavailable" => NO_NATIVE_BACKEND,
            "steering_unavailable" => NO_STEERING,
            "request_too_large" => TOO_LONG,
            "invalid_request" => "The backend does not accept this message, so it was not sent.",
            _ => return Ok(None),
        };
        self.refuse(reason).map(Some)
    }

    fn unprepared(&self) -> Result<&Submission, &'static str> {
        let pending = self.pending.as_ref().ok_or("no pending submission")?;
        if pending.prepared {
            return Err("unexpected preparation");
        }
        Ok(pending)
    }

    fn refuse(&mut self, reason: &'static str) -> Result<RefusedSubmission, &'static str> {
        let refused = self.pending.take().ok_or("no pending submission")?;
        Ok(RefusedSubmission {
            draft: refused.draft_text.unwrap_or(refused.text),
            reason,
        })
    }

    /// The submission with its preparation, when that is really of it.
    fn matching(pending: &Submission, json: &str) -> Result<Submission, &'static str> {
        if json.len() > MAX_RESPONSE_BYTES {
            return Err("preparation too large");
        }
        let response: ActionResponse =
            serde_json::from_str(json).map_err(|_| "invalid preparation")?;
        if response.schema_version != 1 {
            return Err("unexpected preparation");
        }
        let SessionViewActionOutcome::SubmissionPrepared { managed } = response.outcome else {
            return Err("invalid preparation outcome");
        };
        if let Some(request) = &managed {
            if request.request_id != pending.identity {
                return Err("preparation request mismatch");
            }
            let bcode_session_view_models::ManagedComposerRequestKind::Submit {
                submission, ..
            } = &request.kind
            else {
                return Err("invalid preparation operation");
            };
            request
                .request()
                .map_err(|_| "invalid preparation")?
                .validate()
                .map_err(|_| "invalid preparation")?;
            if submission.submission_id != pending.identity
                || submission.attempt_id
                    != pending.attempt_id.as_deref().unwrap_or(&pending.identity)
                || submission.session_id != pending.session
                || submission.text != pending.text
                || !composer_placement_matches(
                    request,
                    &pending.placement,
                    pending.expected_native_turn_id.as_deref(),
                )
            {
                return Err("preparation owner mismatch");
            }
        }
        let mut candidate = pending.clone();
        if managed.is_none() && !pending.native_only {
            // Preserve the pre-existing browser model-composer steering policy. The initial
            // next-turn placement is the explicit managed default, not a model policy change.
            "steering".clone_into(&mut candidate.placement);
        }
        candidate.managed = managed.map(|request| *request);
        candidate.prepared = true;
        Ok(candidate)
    }

    /// Validate a durable receipt or a definite refusal before releasing the retained retry
    /// identity. Returns the submission so a host clears or returns only its exact draft.
    ///
    /// # Errors
    /// Rejects malformed/oversized responses, a missing pending submission, unsupported
    /// schemas, non-durable or uncertain outcomes and receipts for a different session or
    /// submission.
    pub fn settle_submission(&mut self, json: &str) -> Result<Settlement, &'static str> {
        if json.len() > MAX_RESPONSE_BYTES {
            return Err("response too large");
        }
        let response: ActionResponse =
            serde_json::from_str(json).map_err(|_| "invalid action response")?;
        let pending = self.pending.as_ref().ok_or("no pending submission")?;
        if response.schema_version != 1 {
            return Err("unsupported action schema");
        }
        let sequence = match response.outcome {
            SessionViewActionOutcome::ManagedSubmissionRecorded { response } => {
                let retained = pending
                    .managed
                    .as_ref()
                    .ok_or("unexpected native receipt")?;
                response
                    .response()
                    .map_err(|_| "native receipt mismatch")?
                    .validate_for(&retained.request().map_err(|_| "native receipt mismatch")?)
                    .map_err(|_| "native receipt mismatch")?;
                // The backend delivers one identity once and tells a retry what was recorded, so
                // what it calls refused was not taken by an earlier try either.
                let (field, value) = match response.kind {
                    ManagedComposerResponseKind::Receipt(receipt) => {
                        ("state", serde_json::to_value(receipt.state))
                    }
                    ManagedComposerResponseKind::Failure(failure) => {
                        ("failure", serde_json::to_value(failure))
                    }
                    _ => return Err(UNRESOLVED),
                };
                let value = value.map_err(|_| "invalid delivery state")?;
                match (field, value.as_str().ok_or("invalid delivery state")?) {
                    (_, "uncertain") | ("state", "delivery_attempted") => return Err(UNRESOLVED),
                    ("failure", _) | (_, "rejected") => {
                        return self.refuse(NOT_TAKEN).map(Settlement::Refused);
                    }
                    _ => None,
                }
            }
            SessionViewActionOutcome::SubmissionAccepted {
                session_id,
                receipt,
            } if pending.managed.is_none()
                && session_id.to_string() == pending.session
                && receipt.submission_id.0 == pending.identity =>
            {
                Some(receipt.accepted_event_sequence)
            }
            _ => return Err("unmatched submission receipt"),
        };
        let draft = pending
            .draft_text
            .clone()
            .unwrap_or_else(|| pending.text.clone());
        let settled = SettledSubmission {
            identity: pending.identity.clone(),
            text: pending.text.clone(),
            draft,
            sequence,
        };
        self.pending = None;
        Ok(Settlement::Sent(settled))
    }
}

const fn legacy_prepared() -> bool {
    // Legacy recovery may already have sent a model submission. Never reprepare it as native.
    true
}

fn composer_placement_matches(
    request: &bcode_session_view_models::ManagedComposerRequest,
    placement: &str,
    expected: Option<&str>,
) -> bool {
    let bcode_session_view_models::ManagedComposerRequestKind::Submit { submission, .. } =
        &request.kind
    else {
        return false;
    };
    if submission.submission_id != request.request_id {
        return false;
    }
    let Ok(value) = serde_json::to_value(&submission.placement) else {
        return false;
    };
    match placement {
        "follow_up" => value["kind"] == "next_turn" && expected.is_none(),
        "steering" => {
            value["kind"] == "steer"
                && value["expected_native_turn_id"].as_str() == expected
                && expected.is_some()
        }
        _ => false,
    }
}

fn uuid(value: &str) -> bool {
    value.len() == 36 && uuid::Uuid::parse_str(value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(settlement: Result<Settlement, &'static str>) -> SettledSubmission {
        match settlement.unwrap() {
            Settlement::Sent(settled) => settled,
            Settlement::Refused(refused) => panic!("{refused:?}"),
        }
    }
    const SESSION: &str = "00000000-0000-4000-8000-000000000001";
    const EPOCH: &str = "00000000-0000-4000-8000-000000000002";

    fn observation(revision: u64) -> String {
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(SESSION.parse().unwrap());
        serde_json::json!({"schema_version":1,"epoch":EPOCH,"revision":revision,"snapshot":snapshot}).to_string()
    }

    #[test]
    fn cancel_control_is_fenced_to_exact_active_turn_and_receipt_kind() {
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(SESSION.parse().unwrap());
        snapshot.runtime.active_turn_id = Some("active".into());
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        state.accept(&serde_json::json!({"schema_version":1,"epoch":EPOCH,"revision":u64::MAX,"snapshot":snapshot}).to_string()).unwrap();
        let action = r#"{"type":"cancel_turn","turn_id":"active"}"#;
        let request = state.prepare_control(action).unwrap();
        assert!(request.contains("18446744073709551615"));
        assert!(
            state
                .prepare_control(r#"{"type":"cancel_turn","turn_id":"stale"}"#)
                .is_err()
        );
        assert!(
            state
                .accept_control(
                    action,
                    r#"{"schema_version":1,"outcome":{"type":"cancelled","cancelled":true}}"#
                )
                .is_ok()
        );
        assert!(
            state
                .accept_control(action, r#"{"schema_version":1,"outcome":{"type":"none"}}"#)
                .is_err()
        );
    }

    #[test]
    fn remember_controls_name_only_an_offered_scope_to_approve() {
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(SESSION.parse().unwrap());
        let permission: bcode_session_view_models::PermissionView =
            serde_json::from_value(serde_json::json!({
                "permission_id": "web", "session_id": SESSION, "tool_call_id": "call",
                "tool_name": "page_create", "producer_plugin_id": null, "arguments_json": "{}",
                "agent_id": "build", "resolved": false, "approved": null, "can_remember": false,
                "resources": ["https://cdn.example/a.js"],
                "remember_options": [{"scope": "hosts", "rules": [
                    {"category": "web", "pattern": "https://cdn.example/*", "action": "allow"}]}],
            }))
            .unwrap();
        snapshot.permissions.push(permission);
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        state.accept(&serde_json::json!({"schema_version":1,"epoch":EPOCH,"revision":1,"snapshot":snapshot}).to_string()).unwrap();
        let hosts = r#"{"type":"permission","permission_id":"web","approved":true,"remember":false,"remember_scope":"hosts"}"#;
        let request: serde_json::Value =
            serde_json::from_str(&state.prepare_control(hosts).unwrap()).unwrap();
        assert_eq!(request["action"]["remember_scope"], "hosts");
        for refused in [
            r#"{"type":"permission","permission_id":"web","approved":true,"remember":false,"remember_scope":"exact_urls"}"#,
            r#"{"type":"permission","permission_id":"web","approved":false,"remember":false,"remember_scope":"hosts"}"#,
        ] {
            assert!(state.prepare_control(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn fence_approval_controls_name_a_fence_that_waits() {
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(SESSION.parse().unwrap());
        let key = bcode_session_view_models::pages::page_resources_key("chart", "digest");
        snapshot.page_resources.insert(
            key,
            bcode_session_view_models::pages::PageResourcesView {
                page_id: "chart".into(),
                source_digest: "digest".into(),
                message_sequence: 1,
                sequence: 2,
                page: None,
                pending: vec!["https://cdn.example/a.js".into()],
                not_fetched: Vec::new(),
            },
        );
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        state.accept(&serde_json::json!({"schema_version":1,"epoch":EPOCH,"revision":1,"snapshot":snapshot}).to_string()).unwrap();
        let action = r#"{"type":"fence_approval","page_id":"chart","source_digest":"digest"}"#;
        let request: serde_json::Value =
            serde_json::from_str(&state.prepare_control(action).unwrap()).unwrap();
        assert_eq!(request["action"]["type"], "fence_approval");
        assert!(
            state
                .prepare_control(
                    r#"{"type":"fence_approval","page_id":"other","source_digest":"digest"}"#
                )
                .is_err(),
            "a fence that waits for nothing is stale"
        );
        assert!(
            state
                .accept_control(action, r#"{"schema_version":1,"outcome":{"type":"none"}}"#)
                .is_ok()
        );
    }

    #[test]
    fn observation_ordering_is_exact_u64_and_atomic() {
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        let first = observation(u64::MAX - 1);
        assert_eq!(state.accept(&first), Ok(true));
        assert_eq!(state.accept(&first), Ok(false));
        assert!(state.accept(&observation(1)).is_err());
        let mut conflicting: serde_json::Value = serde_json::from_str(&first).unwrap();
        conflicting["snapshot"]["title"] = "changed".into();
        assert!(state.accept(&conflicting.to_string()).is_err());
        conflicting["epoch"] = SESSION.into();
        assert!(state.accept(&conflicting.to_string()).is_err());
        assert_eq!(state.accept(&observation(u64::MAX)), Ok(true));
        assert!(state.accept(&" ".repeat(MAX_RESPONSE_BYTES + 1)).is_err());
    }

    #[test]
    fn browser_requests_use_exact_u64_observation_and_narrow_authority() {
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        state.accept(&observation(u64::MAX)).unwrap();
        let item: bcode_session_view_models::TranscriptViewItem = serde_json::from_value(serde_json::json!({
            "id":"artifact","revision":1,"sequence":null,"timestamp_ms":null,"streaming":false,
            "kind":{"type":"tool_invocation","tool":{
                "tool_call_id":"call","producer_plugin_id":"p","tool_name":"t","arguments_json":"{}","working_directory":null,
                "status":"finished","result_text":null,"is_error":false,"timing":{},
                "result":{"type":"artifact","artifact":{
                    "artifact":{"artifact_id":"canonical","producer_plugin_id":"p","schema":"s","schema_version":1,"metadata":{},"refs":[{"key":"bytes","content_type":"text/plain","byte_len":4}]},
                    "generic_payload":{}
                }}
            }}
        })).unwrap();
        let request: serde_json::Value =
            serde_json::from_str(&state.prepare_artifact(&item, "bytes", 0, 4).unwrap()).unwrap();
        assert_eq!(request["artifact_id"], "canonical");
        assert!(
            state
                .prepare_artifact(&item, "bytes", 0, 4)
                .unwrap()
                .contains("18446744073709551615")
        );
        assert!(state.prepare_artifact(&item, "foreign", 0, 4).is_err());
        assert!(state.prepare_artifact(&item, "bytes", 5, 4).is_err());
        assert!(
            state
                .prepare_control(r#"{"type":"invoke_skill","skill_id":"shell"}"#)
                .is_err()
        );
        assert!(state.prepare_control(r#"{"type":"permission","permission_id":"missing","approved":true,"remember":false}"#).is_err());
        let action =
            r#"{"type":"permission","permission_id":"p","approved":false,"remember":false}"#;
        assert!(state.accept_control(action, r#"{"schema_version":1,"outcome":{"type":"permission_resolved","resolved":false}}"#).is_ok());
        assert!(
            state
                .accept_control(
                    action,
                    r#"{"schema_version":1,"outcome":{"type":"cancelled","cancelled":true}}"#
                )
                .is_err()
        );
    }

    #[test]
    fn managed_preparation_recovery_keeps_exact_attempt_and_rejects_foreign_receipts() {
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        state.accept(&observation(1)).unwrap();
        state
            .prepare_submission(EPOCH.into(), "native input".into())
            .unwrap();
        let retained = serde_json::json!({
            "schema_version":1,"request_id":EPOCH,
            "instance":{"instance_id":"native","plugin_id":"native.plugin","executable":"/native","config_namespace":"isolated",
                "auth":{"provider_id":"native","profile":"work","credential_namespace":"isolated","custody":"native_managed"}},
            "kind":{"operation":"submit","request":{
                "target":{"state":"prepared","session":{"open_id":"open","session_id":SESSION,"instance_id":"native","generation":3,"native_version":"1","requested_native_session_id":null}},
                "submission":{"submission_id":EPOCH,"attempt_id":format!("attempt-{EPOCH}"),"session_id":SESSION,"generation":3,"text":"native input","placement":{"kind":"next_turn"}}
            }}
        });
        let typed: Result<bcode_session_view_models::ManagedComposerRequest, _> =
            serde_json::from_value(retained);
        let retained = typed.expect("fixture must match the real portable contract");
        let preparation = serde_json::json!({"schema_version":1,"outcome":{"type":"submission_prepared","managed":retained}});
        let original = state.retry_submission().unwrap();
        let mut foreign = preparation.clone();
        foreign["outcome"]["managed"]["kind"]["request"]["submission"]["attempt_id"] =
            "foreign-attempt".into();
        assert!(state.accept_preparation(&foreign.to_string()).is_err());
        assert_eq!(state.retry_submission().as_deref(), Some(original.as_str()));
        assert!(state.needs_preparation());
        state.accept_preparation(&preparation.to_string()).unwrap();
        assert!(
            state.accept_preparation(&preparation.to_string()).is_err(),
            "captured target is immutable"
        );
        let exact = state.retry_submission().unwrap();
        let mut recovered = SnapshotState::new(SESSION.into()).unwrap();
        recovered
            .restore_recovery(&state.export_recovery().unwrap())
            .unwrap();
        assert_eq!(
            recovered.retry_submission().as_deref(),
            Some(exact.as_str())
        );
        assert!(!recovered.needs_preparation());
        let receipt = serde_json::json!({"schema_version":1,"outcome":{"type":"managed_submission_recorded","response":{
            "schema_version":1,"request_id":EPOCH,"operation":"submit","kind":{"kind":"receipt","response":{
                "submission_id":EPOCH,"attempt_id":format!("attempt-{EPOCH}"),"session_id":SESSION,"generation":3,"state":"uncertain","native_request_id":null
            }}
        }}});
        assert!(recovered.settle_submission(&receipt.to_string()).is_err());
        assert_eq!(
            recovered.retry_submission().as_deref(),
            Some(exact.as_str())
        );
        let mut attempted = receipt.clone();
        attempted["outcome"]["response"]["kind"]["response"]["state"] = "delivery_attempted".into();
        assert!(recovered.settle_submission(&attempted.to_string()).is_err());
        assert_eq!(
            recovered.retry_submission().as_deref(),
            Some(exact.as_str())
        );
        let mut wrong = receipt.clone();
        wrong["outcome"]["response"]["kind"]["response"]["generation"] = 4.into();
        wrong["outcome"]["response"]["kind"]["response"]["state"] = "accepted".into();
        assert!(recovered.settle_submission(&wrong.to_string()).is_err());
        let mut accepted = receipt;
        let mut rejected = accepted["outcome"]["response"]["kind"].clone();
        rejected["response"]["state"] = "rejected".into();
        accepted["outcome"]["response"]["kind"]["response"]["state"] = "accepted".into();
        let mut refused = SnapshotState::new(SESSION.into()).unwrap();
        for kind in [
            serde_json::json!({"kind":"failure","response":"uncertain"}),
            serde_json::json!({"kind":"failure","response":"policy"}),
            serde_json::json!({"kind":"failure","response":"unavailable"}),
            rejected,
        ] {
            refused
                .restore_recovery(&recovered.export_recovery().unwrap())
                .unwrap();
            let mut answer = accepted.clone();
            answer["outcome"]["response"]["kind"] = kind.clone();
            let settled = refused.settle_submission(&answer.to_string());
            if kind["response"] == "uncertain" {
                settled.expect_err("it may have been delivered");
                assert_eq!(refused.retry_submission().as_deref(), Some(exact.as_str()));
                refused = SnapshotState::new(SESSION.into()).unwrap();
                continue;
            }
            let Settlement::Refused(settled) = settled.unwrap() else {
                panic!("{kind} is a refusal");
            };
            assert_eq!(settled.draft, "native input");
            assert!(refused.retry_submission().is_none());
        }
        let settled = sent(recovered.settle_submission(&accepted.to_string()));
        assert_eq!(settled.draft, "native input");
        assert_eq!(settled.sequence, None);
        assert!(recovered.retry_submission().is_none());
    }

    #[test]
    fn pending_capture_budget_rejects_oversize_without_losing_existing_retry() {
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        state.accept(&observation(1)).unwrap();
        assert!(
            state
                .prepare_submission(EPOCH.into(), "x".repeat(MAX_REQUEST_BYTES))
                .is_err()
        );
        assert!(state.retry_submission().is_none());
        let exact = state
            .prepare_submission(EPOCH.into(), "bounded input".into())
            .unwrap();
        assert_eq!(
            state
                .prepare_submission(SESSION.into(), "x".repeat(MAX_REQUEST_BYTES))
                .unwrap(),
            exact
        );
        assert_eq!(state.retry_submission().as_deref(), Some(exact.as_str()));
        let mut oversized =
            serde_json::from_str::<serde_json::Value>(&state.export_recovery().unwrap()).unwrap();
        oversized["pending"]["text"] = "x".repeat(MAX_REQUEST_BYTES).into();
        let mut fresh = SnapshotState::new(SESSION.into()).unwrap();
        assert!(fresh.restore_recovery(&oversized.to_string()).is_err());
        assert!(fresh.retry_submission().is_none());
    }

    #[test]
    fn explicit_native_steering_is_retained_and_rejects_missing_turn() {
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        state.accept(&observation(1)).unwrap();
        let body = state
            .prepare_submission(EPOCH.into(), "/native steer turn-7 hello".into())
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["placement"], "steering");
        assert_eq!(value["expected_native_turn_id"], "turn-7");
        assert_eq!(value["text"], "hello");
        assert_eq!(value["draft_text"], "/native steer turn-7 hello");
        assert_eq!(state.retry_submission().as_deref(), Some(body.as_str()));
    }

    #[test]
    fn recovery_preserves_exact_retry_without_old_observation_authority() {
        let mut old = SnapshotState::new(SESSION.into()).unwrap();
        old.accept(&observation(5)).unwrap();
        let exact = old
            .prepare_submission(EPOCH.into(), "draft 🦀".into())
            .unwrap();
        let recovery = old.export_recovery().unwrap();
        let mut fresh = SnapshotState::new(SESSION.into()).unwrap();
        fresh.restore_recovery(&recovery).unwrap();
        assert_eq!(fresh.retry_submission(), Some(exact));
        assert!(fresh.snapshot().is_none());
        let mut restarted: serde_json::Value = serde_json::from_str(&observation(1)).unwrap();
        restarted["epoch"] = SESSION.into();
        assert_eq!(fresh.accept(&restarted.to_string()), Ok(true));
        assert!(fresh.restore_recovery(&recovery).is_err());
        let mut foreign = SnapshotState::new(EPOCH.into()).unwrap();
        assert!(foreign.restore_recovery(&recovery).is_err());
        assert!(foreign.retry_submission().is_none());
    }

    #[test]
    fn ambiguous_retry_never_changes_payload_and_wrong_receipt_keeps_it() {
        let mut state = SnapshotState::new(SESSION.into()).unwrap();
        state.accept(&observation(1)).unwrap();
        let body = state
            .prepare_submission(EPOCH.into(), "draft 🦀".into())
            .unwrap();
        assert_eq!(
            state
                .prepare_submission(SESSION.into(), "different".into())
                .unwrap(),
            body
        );
        assert!(
            state
                .settle_submission(r#"{"schema_version":1,"outcome":{"type":"none"}}"#)
                .is_err()
        );
        assert_eq!(state.retry_submission().as_deref(), Some(body.as_str()));
        let receipt = serde_json::json!({"schema_version":1,"outcome":{"type":"submission_accepted","session_id":SESSION,"receipt":{"submission_id":EPOCH,"accepted_event_sequence":1}}});
        let settled = sent(state.settle_submission(&receipt.to_string()));
        assert_eq!(settled.draft, "draft 🦀");
        assert_eq!(settled.identity, EPOCH);
        assert_eq!(settled.sequence, Some(1));
        assert!(state.retry_submission().is_none());
    }
}
