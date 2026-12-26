//! Frozen historical persistence codecs grouped by released schema family.

use bcode_session_models::{
    LocalContextEstimate, ModelRequestIdentity, RequestContextObservation,
    RequestContextTokenCount, SessionEvent, SessionEventKind, SessionEventProvenance, SessionId,
    ToolArtifact, ToolArtifactRef, ToolInvocationResult, ToolInvocationResultRecord,
    current_unix_timestamp_ms,
};
use serde::Deserialize;

use crate::classification::{HistoricalDecode, HistoricalEventMetadata};
use crate::execution::HistoricalSessionEventError;

/// Stable outer shape of a persisted session event, with its kind left undecoded.
#[derive(Debug, Deserialize)]
pub struct HistoricalEnvelope {
    schema_version: u16,
    sequence: u64,
    #[serde(default = "current_unix_timestamp_ms")]
    timestamp_ms: u64,
    session_id: SessionId,
    #[serde(default)]
    provenance: Option<SessionEventProvenance>,
    kind: serde_json::Value,
}

impl HistoricalEnvelope {
    /// Return the persisted event schema.
    #[must_use]
    pub const fn schema_version(&self) -> u16 {
        self.schema_version
    }

    /// Return the single persisted event-kind name.
    ///
    /// # Errors
    ///
    /// Returns an error when the kind envelope is not an object with exactly one variant.
    pub fn source_kind_name(&self) -> Result<&str, HistoricalSessionEventError> {
        source_kind(self).map(|(kind, _)| kind)
    }

    /// Return whether this envelope belongs to a released event kind/schema pair.
    ///
    /// # Errors
    ///
    /// Returns an error when the persisted kind envelope is structurally malformed.
    pub fn is_released(&self) -> Result<bool, HistoricalSessionEventError> {
        Ok(crate::is_released_event_kind_schema(
            self.source_kind_name()?,
            self.schema_version,
        ))
    }

    /// Decode a recognized retired event as inert current history.
    ///
    /// The kind and schema are not checked: any well-formed kind is wrapped.
    ///
    /// # Errors
    ///
    /// Returns an error when the historical envelope kind is malformed.
    pub fn decode_retired_known(&self) -> Result<HistoricalDecode, HistoricalSessionEventError> {
        let (event_kind, payload) = source_kind(self)?;
        Ok(HistoricalDecode::RetiredKnown {
            event: self.materialize(SessionEventKind::InertHistory {
                event_type: event_kind.to_owned(),
                payload: payload.clone(),
            }),
            metadata: HistoricalEventMetadata {
                source_schema: self.schema_version,
                source_kind: event_kind.to_owned(),
            },
        })
    }

    /// Decode the released creation shape without inventing a composed spawn request.
    ///
    /// # Errors
    /// Returns an error when the historical kind envelope is malformed or its
    /// child-creation payload does not match the released request-only shape.
    pub fn decode_child_session_created(
        &self,
    ) -> Result<HistoricalDecode, HistoricalSessionEventError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ChildSessionCreated {
            request: Box<bcode_session_models::SessionChildCreateRequest>,
        }
        let (event_kind, payload) = source_kind(self)?;
        let child =
            serde_json::from_value::<ChildSessionCreated>(payload.clone()).map_err(|error| {
                HistoricalSessionEventError::InvalidEvent {
                    schema_version: self.schema_version,
                    event_kind: event_kind.to_owned(),
                    reason: error.to_string(),
                }
            })?;
        Ok(HistoricalDecode::Converted {
            event: self.materialize(SessionEventKind::ChildSessionCreated {
                request: child.request,
                spawning: None,
            }),
            metadata: HistoricalEventMetadata {
                source_schema: self.schema_version,
                source_kind: event_kind.to_owned(),
            },
        })
    }

    /// Decode schema 52 without inventing checkpoints or reapplying older conversion policy.
    ///
    /// Current-equivalent kinds require acceptance by the supplied current decoder. Explicit
    /// historical conversions remain migration-owned and retain schema-52 recorded values.
    ///
    /// # Errors
    /// Returns an error for an unreleased kind, a current-equivalent payload rejected by the
    /// current decoder, or an invalid schema-52 payload.
    pub fn decode_schema_52(
        &self,
        current: Result<SessionEvent, String>,
    ) -> Result<HistoricalDecode, HistoricalSessionEventError> {
        let (event_kind, _) = source_kind(self)?;
        if !crate::is_released_event_kind_schema(event_kind, 52) {
            return Err(HistoricalSessionEventError::UnsupportedEventKind {
                schema_version: 52,
                event_kind: event_kind.to_owned(),
            });
        }
        if crate::RELEASED_EVENT_VARIANTS.iter().any(|variant| {
            variant.kind == event_kind
                && variant.treatment == crate::ReleasedEventTreatment::RetiredKnown
        }) {
            return self.decode_retired_known();
        }
        let decoded_kind = if crate::RELEASED_EVENT_VARIANTS.iter().any(|variant| {
            variant.kind == event_kind
                && variant.treatment == crate::ReleasedEventTreatment::CurrentEquivalent
        }) {
            current.map(|event| event.kind)
        } else {
            serde_json::from_value::<SessionEventKind>(self.kind.clone())
                .map_err(|error| error.to_string())
        };
        let kind = decoded_kind.map_err(|reason| HistoricalSessionEventError::InvalidEvent {
            schema_version: 52,
            event_kind: event_kind.to_owned(),
            reason,
        })?;
        Ok(HistoricalDecode::Converted {
            event: self.materialize(kind),
            metadata: HistoricalEventMetadata {
                source_schema: 52,
                source_kind: event_kind.to_owned(),
            },
        })
    }

    /// Reject recovery/interaction families, observations, and selection fields newer than
    /// their schema.
    /// This is historical decoding policy, not native protocol interpretation.
    ///
    /// # Errors
    /// Returns an error if the historical kind envelope is malformed, the schema is the reserved
    /// schema 56, the kind is an unpublished interaction or continuation family, or the payload
    /// uses a recovery, observation, harness, account-reference, delegation, permission-mode or
    /// host-decision shape that its declared schema does not support.
    pub fn validate_observation_compatibility(&self) -> Result<(), HistoricalSessionEventError> {
        let (event_kind, payload) = source_kind(self)?;
        if self.schema_version == 56 {
            return Err(HistoricalSessionEventError::UnsupportedSchema {
                schema_version: self.schema_version,
            });
        }
        if matches!(
            event_kind,
            "durable_interaction_committed" | "turn_continuation_committed"
        ) {
            return Err(HistoricalSessionEventError::UnsupportedEventKind {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
            });
        }
        if event_kind == "external_harness_operation"
            && self.schema_version
                < bcode_session_models::external_harness::NATIVE_PARITY_EVENT_SCHEMA_VERSION
            && matches!(
                payload
                    .pointer("/operation/record/kind")
                    .and_then(serde_json::Value::as_str),
                Some("transport_released" | "recovery_prepared")
            )
        {
            return Err(HistoricalSessionEventError::InvalidEvent {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
                reason: "recovery operations require event schema 58".into(),
            });
        }
        if self.schema_version <= 55 && event_kind == "external_harness_operation" {
            let selected_request = [
                "/operation/record/open_request/kind/operation",
                "/operation/record/request/kind/operation",
            ]
            .iter()
            .any(|pointer| {
                payload.pointer(pointer).and_then(serde_json::Value::as_str)
                    == Some("open_selected")
            });
            let selected_response = payload
                .pointer("/operation/record/response/kind/kind")
                .and_then(serde_json::Value::as_str)
                == Some("selected");
            if selected_request || selected_response {
                return Err(HistoricalSessionEventError::InvalidEvent {
                    schema_version: self.schema_version,
                    event_kind: event_kind.to_owned(),
                    reason: "selected-open evidence is absent from released schema 55".into(),
                });
            }
        }
        if self.schema_version <= 57
            && event_kind == "external_harness_operation"
            && [
                "/operation/record/open_request/kind/operation",
                "/operation/record/request/kind/operation",
            ]
            .iter()
            .any(|pointer| {
                payload.pointer(pointer).and_then(serde_json::Value::as_str) == Some("configure")
            })
        {
            return Err(HistoricalSessionEventError::InvalidEvent {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
                reason: "configuration requests require event schema 58".into(),
            });
        }
        if self.schema_version <= 58
            && event_kind == "model_changed"
            && payload
                .get("account_reference")
                .is_some_and(|value| !value.is_null())
        {
            return Err(HistoricalSessionEventError::InvalidEvent {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
                reason: "explicit account references require event schema 59".into(),
            });
        }
        self.validate_delegation_compatibility(event_kind, payload)?;
        self.validate_host_decision_compatibility(event_kind, payload)?;
        if self.schema_version <= 55
            && event_kind == "external_harness_operation"
            && payload
                .pointer("/operation/version")
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|version| version != 1)
        {
            return Err(HistoricalSessionEventError::InvalidEvent {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
                reason: "released harness operations require version 1".into(),
            });
        }
        self.validate_legacy_observation_variants(event_kind, payload)
    }

    /// Reject native delegation intents and `always_ask` admissions before schema 60.
    fn validate_delegation_compatibility(
        &self,
        event_kind: &str,
        payload: &serde_json::Value,
    ) -> Result<(), HistoricalSessionEventError> {
        if self.schema_version <= 59
            && event_kind == "child_session_created"
            && payload
                .pointer("/spawning/delegation")
                .is_some_and(|value| !value.is_null())
        {
            return Err(HistoricalSessionEventError::InvalidEvent {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
                reason: "native delegation intents require event schema 60".into(),
            });
        }
        if self.schema_version <= 59 && carries_always_ask_permission_mode(payload) {
            return Err(HistoricalSessionEventError::InvalidEvent {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
                reason: "always-ask turn permission mode requires event schema 60".into(),
            });
        }
        Ok(())
    }

    /// Reject host approval decisions and approval reasons before schema 61.
    fn validate_host_decision_compatibility(
        &self,
        event_kind: &str,
        payload: &serde_json::Value,
    ) -> Result<(), HistoricalSessionEventError> {
        if self.schema_version > 60 || event_kind != "external_harness_operation" {
            return Ok(());
        }
        let host_decisions = payload
            .pointer("/operation/record/host_decisions")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|decisions| !decisions.is_empty());
        let approval_reason = payload
            .pointer("/operation/record/request/kind/request/response/value/reason")
            .is_some_and(|reason| !reason.is_null());
        if host_decisions || approval_reason {
            return Err(HistoricalSessionEventError::InvalidEvent {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
                reason: "host approval decisions require event schema 61".into(),
            });
        }
        Ok(())
    }

    fn validate_legacy_observation_variants(
        &self,
        event_kind: &str,
        payload: &serde_json::Value,
    ) -> Result<(), HistoricalSessionEventError> {
        if self.schema_version >= 58 {
            return Ok(());
        }
        let observations: Vec<&serde_json::Value> = match event_kind {
            "external_observation_recorded" => {
                payload.pointer("/observation").into_iter().collect()
            }
            "external_harness_operation" => payload
                .pointer("/operation/record/page/observations")
                .and_then(serde_json::Value::as_array)
                .map(|values| values.iter().collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let required_schema = observations
            .iter()
            .filter_map(|observation| {
                let parity_detail = [
                    "/kind/segment_id",
                    "/kind/input_json",
                    "/kind/interaction/tool_name",
                    "/kind/interaction/input_preview",
                ]
                .iter()
                .any(|pointer| {
                    observation
                        .pointer(pointer)
                        .is_some_and(|value| !value.is_null())
                });
                if parity_detail {
                    return Some(58);
                }
                match observation
                    .pointer("/kind/kind")
                    .and_then(serde_json::Value::as_str)
                {
                    Some("reasoning" | "tool_result" | "usage" | "interaction_withdrawn") => {
                        Some(58)
                    }
                    Some("execution") => Some(55),
                    Some(
                        "submission_consumed"
                        | "submission_result_observed"
                        | "native_turn_terminal",
                    ) => Some(54),
                    _ => None,
                }
            })
            .max();
        if let Some(required_schema) =
            required_schema.filter(|required| self.schema_version < *required)
        {
            return Err(HistoricalSessionEventError::InvalidEvent {
                schema_version: self.schema_version,
                event_kind: event_kind.to_owned(),
                reason: format!("observation variant requires event schema {required_schema}"),
            });
        }
        Ok(())
    }

    fn materialize(&self, kind: SessionEventKind) -> SessionEvent {
        SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: self.sequence,
            timestamp_ms: self.timestamp_ms,
            session_id: self.session_id,
            provenance: self.provenance.clone(),
            kind,
        }
    }
}

fn source_kind(
    envelope: &HistoricalEnvelope,
) -> Result<(&str, &serde_json::Value), HistoricalSessionEventError> {
    let Some(kind) = envelope.kind.as_object() else {
        return Err(HistoricalSessionEventError::InvalidEvent {
            schema_version: envelope.schema_version,
            event_kind: "<invalid>".to_owned(),
            reason: "kind is not an object".to_owned(),
        });
    };
    if kind.len() != 1 {
        return Err(HistoricalSessionEventError::InvalidEvent {
            schema_version: envelope.schema_version,
            event_kind: "<invalid>".to_owned(),
            reason: "kind must contain exactly one event variant".to_owned(),
        });
    }
    let (event_kind, payload) = kind.iter().next().expect("kind length was validated");
    Ok((event_kind, payload))
}

/// Persisted turn admission metadata locations whose execution options carry a permission mode.
const ADMISSION_PERMISSION_MODE_POINTERS: [&str; 3] = [
    "/admission/execution/permission_mode",
    "/submission/admission/execution/permission_mode",
    "/spawning/admission/execution/permission_mode",
];

/// Whether any persisted turn admission in this event payload selects `always_ask`.
fn carries_always_ask_permission_mode(payload: &serde_json::Value) -> bool {
    ADMISSION_PERMISSION_MODE_POINTERS.iter().any(|pointer| {
        payload.pointer(pointer).and_then(serde_json::Value::as_str) == Some("always_ask")
    })
}

/// Frozen codecs for released tool-result, context-usage, execution-session and schema-28 event
/// families.
pub mod historical_event_families {
    use super::{
        HistoricalDecode, HistoricalEnvelope, HistoricalEventMetadata, HistoricalSessionEventError,
        LocalContextEstimate, ModelRequestIdentity, RequestContextObservation,
        RequestContextTokenCount, SessionEventKind, ToolArtifact, ToolArtifactRef,
        ToolInvocationResult, ToolInvocationResultRecord, source_kind,
    };
    use bcode_session_models::{
        EXECUTION_SESSION_PROVENANCE_VERSION, ExecutionSessionContextMode,
        ExecutionSessionProvenance, SessionVisibility,
    };
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct ToolCallFinished {
        tool_call_id: String,
        result: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        semantic_result: Option<ToolInvocationResultDto>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum ToolInvocationResultDto {
        Text { text: String },
        Json { value: String },
        Artifact { artifact: Box<ToolArtifactDto> },
        ShellRun { result: ShellRunResultDto },
        FileChange { result: FileChangeResultDto },
    }

    #[derive(Debug, serde::Serialize, Deserialize)]
    #[serde(tag = "mode", rename_all = "snake_case")]
    enum ShellRunResultDto {
        Terminal {
            #[serde(default)]
            exit_code: Option<i32>,
            #[serde(default)]
            timed_out: bool,
            #[serde(default)]
            cancelled: bool,
            #[serde(default)]
            duration_ms: Option<u64>,
            #[serde(default)]
            output_tail: String,
            #[serde(default)]
            output_truncated: bool,
            #[serde(default)]
            output_bytes: Option<u64>,
            #[serde(default)]
            retained_output_bytes: Option<u64>,
            #[serde(default = "default_terminal_columns")]
            columns: u16,
            #[serde(default = "default_terminal_rows")]
            rows: u16,
        },
        Captured {
            #[serde(default)]
            exit_code: Option<i32>,
            #[serde(default)]
            timed_out: bool,
            #[serde(default)]
            cancelled: bool,
            #[serde(default)]
            duration_ms: Option<u64>,
            #[serde(default)]
            stdout: String,
            #[serde(default)]
            stderr: String,
            #[serde(default)]
            stdout_truncated: bool,
            #[serde(default)]
            stderr_truncated: bool,
            #[serde(default)]
            stdout_bytes: Option<u64>,
            #[serde(default)]
            stderr_bytes: Option<u64>,
        },
    }

    const fn default_terminal_columns() -> u16 {
        80
    }

    const fn default_terminal_rows() -> u16 {
        24
    }

    #[derive(Debug, serde::Serialize, Deserialize)]
    struct FileChangeResultDto {
        tool_name: String,
        summary: String,
        #[serde(default)]
        path: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct ToolArtifactDto {
        artifact_id: String,
        producer_plugin_id: String,
        schema: String,
        schema_version: u32,
        #[serde(default)]
        tool_call_id: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        metadata: serde_json::Value,
        #[serde(default)]
        refs: Vec<ToolArtifactRefDto>,
    }

    impl From<ToolArtifactDto> for ToolArtifact {
        fn from(value: ToolArtifactDto) -> Self {
            Self {
                artifact_id: value.artifact_id,
                producer_plugin_id: value.producer_plugin_id,
                schema: value.schema,
                schema_version: value.schema_version,
                tool_call_id: value.tool_call_id,
                title: value.title,
                metadata: value.metadata,
                refs: value.refs.into_iter().map(Into::into).collect(),
            }
        }
    }

    #[derive(Debug, Deserialize)]
    struct ToolArtifactRefDto {
        key: String,
        #[serde(default)]
        content_type: Option<String>,
        #[serde(default)]
        storage_uri: Option<String>,
        #[serde(default)]
        byte_len: Option<u64>,
        #[serde(default)]
        metadata: Option<serde_json::Value>,
    }

    impl From<ToolArtifactRefDto> for ToolArtifactRef {
        fn from(value: ToolArtifactRefDto) -> Self {
            Self {
                key: value.key,
                content_type: value.content_type,
                storage_uri: value.storage_uri,
                byte_len: value.byte_len,
                metadata: value.metadata,
            }
        }
    }

    impl ToolInvocationResultDto {
        fn into_current(self) -> ToolInvocationResult {
            match self {
                Self::Text { text } => ToolInvocationResult::Text { text },
                Self::Json { value } => ToolInvocationResult::Json { value },
                Self::Artifact { artifact } => ToolInvocationResult::Artifact {
                    artifact: Box::new((*artifact).into()),
                },
                Self::ShellRun { result } => ToolInvocationResult::Json {
                    value: serde_json::json!({
                        "type": "shell_run",
                        "result": result,
                    })
                    .to_string(),
                },
                Self::FileChange { result } => ToolInvocationResult::Json {
                    value: serde_json::json!({
                        "type": "file_change",
                        "result": result,
                    })
                    .to_string(),
                },
            }
        }
    }

    #[derive(Debug, Deserialize)]
    struct HistoricalModelInvocationIdentity {
        provider_plugin_id: String,
        #[serde(default)]
        requested_model_id: Option<String>,
        effective_model_id: String,
        request_id: String,
        model_turn_id: String,
        round: u32,
        request_fingerprint: String,
        #[serde(default)]
        effective_auth_profile: Option<String>,
        #[serde(default)]
        context_format_version: Option<u16>,
        #[serde(default)]
        compatibility_key: Option<String>,
        #[serde(default)]
        context_epoch: u64,
    }

    impl From<HistoricalModelInvocationIdentity> for ModelRequestIdentity {
        fn from(value: HistoricalModelInvocationIdentity) -> Self {
            Self {
                provider_plugin_id: value.provider_plugin_id,
                requested_model_id: value.requested_model_id,
                effective_model_id: value.effective_model_id,
                request_id: value.request_id,
                model_turn_id: value.model_turn_id,
                round: value.round,
                request_fingerprint: value.request_fingerprint,
                effective_auth_profile: value.effective_auth_profile,
                context_format_version: value.context_format_version,
                compatibility_key: value.compatibility_key,
                context_epoch: value.context_epoch,
            }
        }
    }

    #[derive(Debug, Deserialize)]
    struct HistoricalContextUsageSnapshot {
        #[serde(default)]
        invocation: Option<HistoricalModelInvocationIdentity>,
        #[serde(default)]
        provider_plugin_id: Option<String>,
        #[serde(default)]
        model_id: Option<String>,
        #[serde(default)]
        input_tokens: Option<u64>,
        context_through_sequence: u64,
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        model_turn_id: Option<String>,
        #[serde(default)]
        round: Option<u32>,
        #[serde(default)]
        request_fingerprint: Option<String>,
        #[serde(default)]
        auth_profile: Option<String>,
        #[serde(default)]
        context_format_version: Option<u16>,
        #[serde(default)]
        compatibility_key: Option<String>,
        #[serde(default)]
        context_epoch: u64,
        #[serde(default)]
        estimated_input_tokens: Option<u64>,
        #[serde(default)]
        context_input_tokens: Option<u64>,
        #[serde(default)]
        local_request_estimate_tokens: Option<u64>,
        source: ContextUsageSource,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum ContextUsageSource {
        Provider,
        Estimated,
    }

    enum ContextUsageConversion {
        Active(Box<RequestContextObservation>),
        Inert,
    }

    impl HistoricalContextUsageSnapshot {
        fn into_current(self) -> ContextUsageConversion {
            let Some(context_input_tokens) = self.context_input_tokens.or(self.input_tokens) else {
                return ContextUsageConversion::Inert;
            };
            let local_estimate_tokens = self
                .local_request_estimate_tokens
                .or(self.estimated_input_tokens)
                .unwrap_or(context_input_tokens);
            let request = if let Some(invocation) = self.invocation {
                invocation.into()
            } else {
                let (
                    Some(provider_plugin_id),
                    Some(effective_model_id),
                    Some(request_id),
                    Some(model_turn_id),
                    Some(round),
                    Some(request_fingerprint),
                ) = (
                    self.provider_plugin_id,
                    self.model_id,
                    self.request_id,
                    self.model_turn_id,
                    self.round,
                    self.request_fingerprint,
                )
                else {
                    return ContextUsageConversion::Inert;
                };
                ModelRequestIdentity {
                    provider_plugin_id,
                    requested_model_id: Some(effective_model_id.clone()),
                    effective_model_id,
                    request_id,
                    model_turn_id,
                    round,
                    request_fingerprint,
                    effective_auth_profile: self.auth_profile,
                    context_format_version: self.context_format_version,
                    compatibility_key: self.compatibility_key,
                    context_epoch: self.context_epoch,
                }
            };
            let context_tokens = match self.source {
                ContextUsageSource::Provider => {
                    RequestContextTokenCount::ProviderExact(context_input_tokens)
                }
                ContextUsageSource::Estimated => {
                    RequestContextTokenCount::Estimated(context_input_tokens)
                }
            };
            ContextUsageConversion::Active(Box::new(RequestContextObservation {
                request,
                context_through_sequence: self.context_through_sequence,
                context_tokens,
                local_estimate: LocalContextEstimate {
                    tokens: local_estimate_tokens,
                    algorithm_version: 1,
                },
            }))
        }
    }

    #[derive(Debug, Deserialize)]
    struct LegacyExecutionSessionCreated {
        provenance: LegacyExecutionSessionProvenance,
        visibility: SessionVisibility,
    }

    #[derive(Debug, Deserialize)]
    struct LegacyExecutionSessionProvenance {
        owner: String,
        run_id: String,
        node_id: String,
        attempt: u32,
        parent_session_id: bcode_session_models::SessionId,
        context_mode: ExecutionSessionContextMode,
        #[serde(default)]
        parent_generation: Option<u64>,
        /// Present from the schema where activation identity was introduced.
        ///
        /// Captured so converting a later historical schema cannot silently drop it.
        #[serde(default)]
        activation_id: Option<String>,
        /// Present from the schema where workspace snapshots were introduced.
        ///
        /// Captured so converting a later historical schema cannot silently drop it.
        #[serde(default)]
        workspace_snapshot: Option<String>,
    }

    pub fn decode_execution_session_created(
        envelope: &HistoricalEnvelope,
    ) -> Result<HistoricalDecode, HistoricalSessionEventError> {
        let (event_kind, event_payload) = source_kind(envelope)?;
        let source = serde_json::from_value::<LegacyExecutionSessionCreated>(event_payload.clone())
            .map_err(|error| HistoricalSessionEventError::InvalidEvent {
                schema_version: envelope.schema_version,
                event_kind: event_kind.to_owned(),
                reason: error.to_string(),
            })?;
        let metadata = HistoricalEventMetadata {
            source_schema: envelope.schema_version,
            source_kind: event_kind.to_owned(),
        };
        Ok(HistoricalDecode::Converted {
            event: envelope.materialize(SessionEventKind::ExecutionSessionCreated {
                provenance: Box::new(ExecutionSessionProvenance {
                    version: EXECUTION_SESSION_PROVENANCE_VERSION,
                    owner: source.provenance.owner,
                    run_id: source.provenance.run_id,
                    node_id: source.provenance.node_id,
                    activation_id: source.provenance.activation_id,
                    attempt: source.provenance.attempt,
                    parent_session_id: source.provenance.parent_session_id,
                    context_mode: source.provenance.context_mode,
                    workspace_snapshot: source.provenance.workspace_snapshot,
                    parent_generation: source.provenance.parent_generation,
                }),
                visibility: source.visibility,
            }),
            metadata,
        })
    }

    pub fn decode_tool_call_finished(
        envelope: &HistoricalEnvelope,
    ) -> Result<HistoricalDecode, HistoricalSessionEventError> {
        let (event_kind, event_payload) = source_kind(envelope)?;
        if event_kind != "tool_call_finished" {
            return Err(HistoricalSessionEventError::UnsupportedEventKind {
                schema_version: envelope.schema_version,
                event_kind: event_kind.to_owned(),
            });
        }
        let metadata = HistoricalEventMetadata {
            source_schema: envelope.schema_version,
            source_kind: event_kind.to_owned(),
        };
        let source =
            serde_json::from_value::<ToolCallFinished>(event_payload.clone()).map_err(|error| {
                HistoricalSessionEventError::InvalidEvent {
                    schema_version: envelope.schema_version,
                    event_kind: event_kind.to_owned(),
                    reason: error.to_string(),
                }
            })?;
        Ok(HistoricalDecode::Converted {
            event: envelope.materialize(SessionEventKind::ToolInvocationResultRecorded {
                record: ToolInvocationResultRecord {
                    invocation_id: source.tool_call_id,
                    model_output: source.result.clone(),
                    is_error: source.is_error,
                    presentation: None,
                    result: source
                        .semantic_result
                        .map(ToolInvocationResultDto::into_current),
                    content: Vec::new(),
                },
            }),
            metadata,
        })
    }

    pub fn decode_context_usage_observed(
        envelope: &HistoricalEnvelope,
    ) -> Result<HistoricalDecode, HistoricalSessionEventError> {
        let (event_kind, event_payload) = source_kind(envelope)?;
        if event_kind != "context_usage_observed" {
            return Err(HistoricalSessionEventError::UnsupportedEventKind {
                schema_version: envelope.schema_version,
                event_kind: event_kind.to_owned(),
            });
        }
        let metadata = HistoricalEventMetadata {
            source_schema: envelope.schema_version,
            source_kind: event_kind.to_owned(),
        };
        let snapshot = event_payload.get("snapshot").cloned().ok_or_else(|| {
            HistoricalSessionEventError::InvalidEvent {
                schema_version: envelope.schema_version,
                event_kind: event_kind.to_owned(),
                reason: "missing snapshot".to_owned(),
            }
        })?;
        let snapshot = serde_json::from_value::<HistoricalContextUsageSnapshot>(snapshot).map_err(
            |error| HistoricalSessionEventError::InvalidEvent {
                schema_version: envelope.schema_version,
                event_kind: event_kind.to_owned(),
                reason: error.to_string(),
            },
        )?;
        let observation = match snapshot.into_current() {
            ContextUsageConversion::Active(observation) => *observation,
            ContextUsageConversion::Inert => {
                return Ok(HistoricalDecode::RetiredKnown {
                    event: envelope.materialize(SessionEventKind::InertHistory {
                        event_type: event_kind.to_owned(),
                        payload: event_payload.clone(),
                    }),
                    metadata,
                });
            }
        };
        Ok(HistoricalDecode::Converted {
            event: envelope.materialize(SessionEventKind::RequestContextObserved { observation }),
            metadata,
        })
    }

    pub fn decode_schema_28(
        envelope: &HistoricalEnvelope,
    ) -> Result<HistoricalDecode, HistoricalSessionEventError> {
        let (event_kind, event_payload) = source_kind(envelope)?;
        let metadata = HistoricalEventMetadata {
            source_schema: envelope.schema_version,
            source_kind: event_kind.to_owned(),
        };
        match event_kind {
            "tool_call_finished" => decode_tool_call_finished(envelope),
            "context_usage_observed" => decode_context_usage_observed(envelope),
            "tool_invocation_stream" => Ok(HistoricalDecode::RetiredKnown {
                event: envelope.materialize(SessionEventKind::InertHistory {
                    event_type: event_kind.to_owned(),
                    payload: event_payload.clone(),
                }),
                metadata,
            }),
            _ => Err(HistoricalSessionEventError::UnsupportedEventKind {
                schema_version: envelope.schema_version,
                event_kind: event_kind.to_owned(),
            }),
        }
    }
}
