//! Durable JSON codec for the current session event schema.
//!
//! These persistence DTOs intentionally live in the session package instead of IPC because the
//! durable JSON and non-self-describing wire formats have different requirements. Historical
//! conversion and retired-event policy live exclusively in `bcode_session_migration`; this module
//! strictly accepts only the current durable event schema.

use bcode_session_models::{
    CURRENT_SESSION_EVENT_SCHEMA_VERSION, ClientId, ModelTurnOutcome, ProviderContextSnapshot,
    RecordedStorageFeature, RequestContextObservation, RuntimeWorkKind, RuntimeWorkStatus,
    SessionEvent, SessionEventKind, SessionEventProvenance, SessionId, SessionTokenUsage,
    SessionTraceEvent, StorageFeatureAccess, TurnAdmissionMetadata, WorkId,
    current_unix_timestamp_ms,
};
use bcode_skill_models::{SkillActivationMode, SkillId, SkillSource};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use thiserror::Error;

/// Independent decode limits for an initial observation event page.
///
/// Counts use session-owned structural dimensions, not guessed allocator overhead.
/// The decoded byte limit also bounds JSON parser string scratch space. A page shares
/// one budget across events; exhausted admission is distinct from canonical damage.
#[derive(Debug)]
pub struct EventDecodeBudget {
    remaining_decoded_bytes: usize,
    limits: bcode_session_models::retention::ObservationRetentionLimits,
    usage: bcode_session_models::retention::ObservationRetentionUsage,
    exceeded: bool,
}

impl EventDecodeBudget {
    /// Create an explicit page budget; no hidden defaults or byte multipliers.
    #[must_use]
    pub const fn new(
        max_decoded_bytes: usize,
        limits: bcode_session_models::retention::ObservationRetentionLimits,
    ) -> Self {
        Self {
            remaining_decoded_bytes: max_decoded_bytes,
            limits,
            usage: bcode_session_models::retention::ObservationRetentionUsage {
                scalar_capacity_bytes: 0,
                collection_entries: 0,
                value_nodes: 0,
                depth: 0,
                copies: 0,
            },
            exceeded: false,
        }
    }

    /// Inspect an already-decoded source before an initial-page clone.
    /// # Errors
    /// Uninspected domains or exhausted aggregate structural policy fail closed.
    pub(crate) fn admit_source_clone(
        &mut self,
        event: &SessionEvent,
    ) -> Result<(), EventDecodeError> {
        if event.schema_version != CURRENT_SESSION_EVENT_SCHEMA_VERSION {
            return Err(EventDecodeError::ResourceLimit);
        }
        let source_limits = bcode_session_models::retention::SessionObservationSourceLimits {
            max_scalar_capacity_bytes: self.limits.scalar_capacity_bytes,
            max_collection_entries: self.limits.collection_entries,
            max_value_nodes: self.limits.value_nodes,
            max_depth: self.limits.depth,
            max_queued_events: self.limits.copies,
            max_in_flight_events: 0,
        };
        let usage = bcode_session_models::retention_events::inspect_durable(event, &source_limits)
            .map_err(|_| EventDecodeError::ResourceLimit)?;
        self.usage
            .try_add(usage, self.limits)
            .map_err(|_| EventDecodeError::ResourceLimit)?;
        Ok(())
    }

    fn charge(&mut self, scalars: usize, entries: usize, depth: usize) -> Result<(), ()> {
        let Some(scalar_capacity_bytes) = self.usage.scalar_capacity_bytes.checked_add(scalars)
        else {
            self.exceeded = true;
            return Err(());
        };
        let Some(collection_entries) = self.usage.collection_entries.checked_add(entries) else {
            self.exceeded = true;
            return Err(());
        };
        let Some(value_nodes) = self.usage.value_nodes.checked_add(1) else {
            self.exceeded = true;
            return Err(());
        };
        let next = bcode_session_models::retention::ObservationRetentionUsage {
            scalar_capacity_bytes,
            collection_entries,
            value_nodes,
            depth: self.usage.depth.max(depth),
            copies: 1,
        };
        if next.check(self.limits).is_err() {
            self.exceeded = true;
            return Err(());
        }
        self.usage = next;
        Ok(())
    }
}

/// Initial-page resource exhaustion is not canonical corruption or an unsupported version.
#[derive(Debug, thiserror::Error)]
pub enum EventDecodeError {
    /// Explicit observation resource policy cannot admit this event page.
    #[error("initial observation event decode resource limit exceeded")]
    ResourceLimit,
    /// Existing canonical decoding classification is retained unchanged.
    #[error(transparent)]
    Canonical(#[from] PersistedSessionEventError),
}

struct EventShapeSeed<'a> {
    budget: &'a mut EventDecodeBudget,
    depth: usize,
}

impl<'de> serde::de::DeserializeSeed<'de> for EventShapeSeed<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        self.budget
            .charge(0, 0, self.depth)
            .map_err(|()| serde::de::Error::custom("event resource limit"))?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for EventShapeSeed<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("canonical JSON value within observation limits")
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<(), E> {
        self.budget
            .charge(value.len(), 0, self.depth)
            .map_err(|()| E::custom("event resource limit"))
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        if seq.size_hint().is_some_and(|hint| {
            hint > self
                .budget
                .limits
                .collection_entries
                .saturating_sub(self.budget.usage.collection_entries)
        }) {
            self.budget.exceeded = true;
            return Err(serde::de::Error::custom("event resource limit"));
        }
        loop {
            // Charge the prospective slot before decoding it, without allocating a vector.
            self.budget
                .charge(0, 1, self.depth)
                .map_err(|()| serde::de::Error::custom("event resource limit"))?;
            if seq
                .next_element_seed(EventShapeSeed {
                    budget: self.budget,
                    depth: self.depth.saturating_add(1),
                })?
                .is_none()
            {
                self.budget.usage.collection_entries -= 1;
                break;
            }
        }
        Ok(())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        if map.size_hint().is_some_and(|hint| {
            hint > self
                .budget
                .limits
                .collection_entries
                .saturating_sub(self.budget.usage.collection_entries)
        }) {
            self.budget.exceeded = true;
            return Err(serde::de::Error::custom("event resource limit"));
        }
        loop {
            self.budget
                .charge(0, 1, self.depth)
                .map_err(|()| serde::de::Error::custom("event resource limit"))?;
            if map
                .next_key_seed(EventShapeSeed {
                    budget: self.budget,
                    depth: self.depth.saturating_add(1),
                })?
                .is_none()
            {
                self.budget.usage.collection_entries -= 1;
                break;
            }
            map.next_value_seed(EventShapeSeed {
                budget: self.budget,
                depth: self.depth.saturating_add(1),
            })?;
        }
        Ok(())
    }
}

/// Decode one current canonical event after bounded decompression and streaming shape admission.
///
/// The streaming pass retains no JSON tree; collection hints never cause reservations.
/// Encoded/decompressed bytes bound parser scratch before parsing. The admitted shape
/// is then decoded by the existing canonical decoder. This bounds initial-page inputs,
/// not all allocations or every session read path.
/// # Errors
/// Returns a distinct resource limit or the existing canonical damage/version error.
pub fn decode_session_event_with_budget(
    payload: &str,
    budget: &mut EventDecodeBudget,
) -> Result<SessionEvent, EventDecodeError> {
    use serde::de::DeserializeSeed as _;
    if budget.exceeded {
        return Err(EventDecodeError::ResourceLimit);
    }
    // Bound the decompressor before any output allocation. Structural scratch admission
    // uses the explicit remaining output cap, not a guessed heap multiplier.
    let output_limit = budget.remaining_decoded_bytes.min(
        budget
            .limits
            .scalar_capacity_bytes
            .saturating_sub(budget.usage.scalar_capacity_bytes),
    );
    let decoded = crate::event_compression::decode_event_payload_with_limit(payload, output_limit)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::OutOfMemory {
                EventDecodeError::ResourceLimit
            } else {
                EventDecodeError::Canonical(PersistedSessionEventError::Compression(error))
            }
        })?;
    budget.remaining_decoded_bytes -= decoded.len();
    // Reserve decoded text and parser scratch independently before either JSON tree exists.
    budget
        .charge(decoded.len(), 0, 1)
        .map_err(|()| EventDecodeError::ResourceLimit)?;
    budget
        .charge(decoded.len(), 0, 1)
        .map_err(|()| EventDecodeError::ResourceLimit)?;
    let mut deserializer = serde_json::Deserializer::from_str(&decoded);
    let checked = EventShapeSeed { budget, depth: 1 }.deserialize(&mut deserializer);
    if let Err(error) = checked {
        return Err(if budget.exceeded {
            EventDecodeError::ResourceLimit
        } else {
            EventDecodeError::Canonical(PersistedSessionEventError::Json(error))
        });
    }
    deserializer
        .end()
        .map_err(PersistedSessionEventError::Json)?;
    decode_session_event(&decoded).map_err(EventDecodeError::Canonical)
}

#[cfg(test)]
mod initial_decode_budget_tests {
    use super::*;
    fn budget(bytes: usize, entries: usize, depth: usize) -> EventDecodeBudget {
        EventDecodeBudget::new(
            bytes,
            bcode_session_models::retention::ObservationRetentionLimits {
                scalar_capacity_bytes: 4096,
                collection_entries: entries,
                value_nodes: 4096,
                depth,
                copies: 1,
            },
        )
    }
    #[test]
    fn structural_limits_are_distinct_from_invalid_canonical_json() {
        assert!(matches!(
            decode_session_event_with_budget("[0,0,0,0]", &mut budget(100, 2, 10)),
            Err(EventDecodeError::ResourceLimit)
        ));
        assert!(matches!(
            decode_session_event_with_budget("[[[[0]]]]", &mut budget(100, 100, 2)),
            Err(EventDecodeError::ResourceLimit)
        ));
        assert!(matches!(
            decode_session_event_with_budget("{", &mut budget(100, 100, 10)),
            Err(EventDecodeError::Canonical(_))
        ));
        assert!(matches!(
            decode_session_event_with_budget("\"oversize\"", &mut budget(2, 100, 10)),
            Err(EventDecodeError::ResourceLimit)
        ));
    }
    #[test]
    fn page_budget_is_aggregate_and_old_decoder_classification_is_preserved() {
        let mut page = budget(8, 100, 10);
        assert!(matches!(
            decode_session_event_with_budget("null", &mut page),
            Err(EventDecodeError::Canonical(_))
        ));
        assert!(matches!(
            decode_session_event_with_budget("null", &mut page),
            Err(EventDecodeError::Canonical(_))
        ));
        assert!(matches!(
            decode_session_event_with_budget("null", &mut page),
            Err(EventDecodeError::ResourceLimit)
        ));
        let future = r#"{"schema_version":65535,"kind":{"Future":null}}"#;
        assert!(matches!(
            decode_session_event_with_budget(future, &mut budget(100, 100, 10)),
            Err(EventDecodeError::Canonical(
                PersistedSessionEventError::UnsupportedSchemaVersion { .. }
            ))
        ));
    }
}

/// Decode a persisted session event from durable JSON.
///
/// # Errors
///
/// Returns an error when the event is not a supported persisted session-event
/// shape or cannot be converted into the current domain model.
pub fn decode_session_event(payload: &str) -> Result<SessionEvent, PersistedSessionEventError> {
    let payload = crate::event_compression::decode_event_payload(payload)?;
    let value = serde_json::from_str::<serde_json::Value>(&payload)?;
    if let Some(raw) = value.get("original_usage") {
        let original: bcode_session_models::OriginalUsage = serde_json::from_value(raw.clone())
            .map_err(|_| PersistedSessionEventError::InvalidOriginalUsage)?;
        original
            .validate()
            .map_err(|_| PersistedSessionEventError::InvalidOriginalUsage)?;
    }
    let features = event_storage_features(&value)?;
    if let Some(event) = inert_unknown_feature_event(&value, &features)? {
        return Ok(event);
    }
    reject_unsupported_future_shape(&value)?;
    let persisted = serde_json::from_value::<PersistedSessionEvent>(value)?;
    persisted.into_domain()
}

/// Read the storage features an event lists, rejecting the event when this build cannot decode
/// one of them.
fn event_storage_features(
    value: &serde_json::Value,
) -> Result<Vec<RecordedStorageFeature>, PersistedSessionEventError> {
    let Some(raw) = value.get("storage_features") else {
        return Ok(Vec::new());
    };
    let features: Vec<RecordedStorageFeature> = serde_json::from_value(raw.clone())?;
    if let StorageFeatureAccess::Unavailable { missing } =
        StorageFeatureAccess::for_this_build(&features)
    {
        return Err(PersistedSessionEventError::UnsupportedStorageFeature {
            features: bcode_session_models::describe_missing_storage_features(&missing),
        });
    }
    Ok(features)
}

/// An event of a kind this build does not know, listing a feature this build does not know but
/// may read past, is preserved as inert history rather than interpreted.
fn inert_unknown_feature_event(
    value: &serde_json::Value,
    features: &[RecordedStorageFeature],
) -> Result<Option<SessionEvent>, PersistedSessionEventError> {
    if features
        .iter()
        .all(|feature| bcode_session_models::is_known_storage_feature(&feature.id))
    {
        return Ok(None);
    }
    let Some(kind) = value.get("kind") else {
        return Ok(None);
    };
    match serde_json::from_value::<PersistedSessionEventKind>(kind.clone()) {
        Err(error) if is_unknown_variant_error(&error) => {}
        Ok(_) | Err(_) => return Ok(None),
    }
    let Some((event_type, payload)) = kind.as_object().and_then(|object| object.iter().next())
    else {
        return Ok(None);
    };
    let header = serde_json::from_value::<PersistedEventHeader>(value.clone())?;
    if header.schema_version != CURRENT_SESSION_EVENT_SCHEMA_VERSION {
        return Err(PersistedSessionEventError::UnsupportedSchemaVersion {
            actual: header.schema_version,
            current: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        });
    }
    Ok(Some(SessionEvent {
        schema_version: header.schema_version,
        sequence: header.sequence,
        timestamp_ms: header.timestamp_ms,
        session_id: header.session_id,
        provenance: header.provenance,
        kind: SessionEventKind::InertHistory {
            event_type: event_type.clone(),
            payload: payload.clone(),
        },
    }))
}

/// The envelope fields of a persisted event, without its kind.
#[derive(Deserialize)]
struct PersistedEventHeader {
    schema_version: u16,
    sequence: u64,
    #[serde(default = "current_unix_timestamp_ms")]
    timestamp_ms: u64,
    session_id: SessionId,
    #[serde(default)]
    provenance: Option<SessionEventProvenance>,
}

/// Encode a session event into the durable JSON persistence DTO shape.
///
/// # Errors
///
/// Returns an error when the event cannot be serialized as JSON.
pub fn encode_session_event(event: &SessionEvent) -> Result<String, serde_json::Error> {
    if let SessionEventKind::ChildSessionCreated {
        spawning: Some(spawn),
        ..
    } = &event.kind
    {
        spawn
            .validate_storage(
                event.schema_version,
                bcode_session_models::CURRENT_SESSION_STORAGE_WRITER_EPOCH,
            )
            .map_err(<serde_json::Error as serde::ser::Error>::custom)?;
    }
    if let SessionEventKind::ExternalHarnessOperation { operation } = &event.kind {
        operation
            .validate_event_schema(event.schema_version)
            .map_err(|_| {
                <serde_json::Error as serde::ser::Error>::custom(
                    "invalid or unsupported managed harness envelope",
                )
            })?;
    }
    if let SessionEventKind::DurableInteractionCommitted { operation } = &event.kind {
        operation.validate().map_err(|_| {
            <serde_json::Error as serde::ser::Error>::custom(
                "invalid or unsupported durable interaction envelope",
            )
        })?;
    }
    if let SessionEventKind::TurnContinuationCommitted { operation } = &event.kind {
        operation.validate().map_err(|_| {
            <serde_json::Error as serde::ser::Error>::custom(
                "invalid original-turn continuation envelope",
            )
        })?;
    }
    serde_json::to_string(&PersistedSessionEvent::from(event))
}

/// Encode canonical billing evidence alongside the public normalized event. Decoding the public
/// event intentionally omits evidence; maintenance reads it explicitly with `original_usage`.
///
/// # Errors
///
/// Returns an error for invalid evidence or serialization failure.
pub fn encode_session_event_with_original(
    event: &SessionEvent,
    original: Option<&bcode_session_models::OriginalUsage>,
) -> Result<String, String> {
    let Some(original) = original else {
        return encode_session_event(event).map_err(|_| "event encoding failed".into());
    };
    original.validate()?;
    let SessionEventKind::ModelUsage { usage, .. } = &event.kind else {
        return Err("original usage requires a usage event".into());
    };
    if usage
        .request
        .as_ref()
        .is_none_or(|request| request.provider_plugin_id != original.provider_id)
    {
        return Err("original usage provider mismatch".into());
    }
    let mut value = serde_json::to_value(PersistedSessionEvent::from(event))
        .map_err(|_| "event encoding failed")?;
    value["original_usage"] =
        serde_json::to_value(original).map_err(|_| "original usage encoding failed")?;
    serde_json::to_string(&value).map_err(|_| "event encoding failed".into())
}

/// Read private billing evidence without exposing it in ordinary history.
///
/// # Errors
///
/// Returns an error if evidence is malformed or exceeds the capture contract.
pub fn original_usage(
    payload: &str,
) -> Result<Option<bcode_session_models::OriginalUsage>, String> {
    let payload = crate::event_compression::decode_event_payload(payload)
        .map_err(|_| "invalid compressed canonical payload")?;
    let value: serde_json::Value =
        serde_json::from_str(&payload).map_err(|_| "invalid canonical payload")?;
    let Some(raw) = value.get("original_usage") else {
        return Ok(None);
    };
    let original: bcode_session_models::OriginalUsage =
        serde_json::from_value(raw.clone()).map_err(|_| "invalid original usage")?;
    original.validate()?;
    Ok(Some(original))
}

fn reject_unsupported_future_shape(
    value: &serde_json::Value,
) -> Result<(), PersistedSessionEventError> {
    if let Some(schema_version) = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
    {
        let schema_version = u16::try_from(schema_version).unwrap_or(u16::MAX);
        if schema_version != CURRENT_SESSION_EVENT_SCHEMA_VERSION {
            return Err(PersistedSessionEventError::UnsupportedSchemaVersion {
                actual: schema_version,
                current: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            });
        }
    }

    let Some(kind) = value.get("kind") else {
        return Ok(());
    };
    match serde_json::from_value::<PersistedSessionEventKind>(kind.clone()) {
        Err(error) if is_unknown_variant_error(&error) => {
            Err(PersistedSessionEventError::UnsupportedEventKind {
                kind: first_persisted_event_kind_name(kind),
            })
        }
        Ok(_) | Err(_) => Ok(()),
    }
}

fn is_unknown_variant_error(error: &serde_json::Error) -> bool {
    error.to_string().starts_with("unknown variant `")
}

fn first_persisted_event_kind_name(kind: &serde_json::Value) -> String {
    kind.as_object()
        .and_then(|object| object.keys().next().cloned())
        .unwrap_or_else(|| "<invalid>".to_string())
}

/// Errors returned when decoding persisted session events.
#[derive(Debug, Error)]
pub enum PersistedSessionEventError {
    /// Compressed storage envelope is corrupt, oversized or unsupported.
    #[error("invalid or unsupported compressed session payload")]
    Compression(#[from] std::io::Error),
    /// Submission execution context has an unsupported or invalid envelope.
    #[error("invalid or unsupported submission execution descriptor")]
    InvalidSubmissionDescriptor,
    /// Durable interaction envelope is malformed, oversized or unsupported.
    #[error("invalid or unsupported durable interaction envelope")]
    InvalidDurableInteraction,
    /// Typed managed external evidence is invalid, oversized or unsupported.
    #[error("invalid or unsupported canonical external session evidence")]
    InvalidExternalBackendRecord,
    /// Private original usage is malformed; ordinary reads must not conceal damaged evidence.
    #[error("invalid original billing usage in canonical event")]
    InvalidOriginalUsage,
    /// Persisted JSON was malformed or incompatible with known DTOs.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Persisted event uses an older or newer schema version than this build.
    #[error(
        "unsupported persisted session event schema version {actual}; current version is {current}"
    )]
    UnsupportedSchemaVersion { actual: u16, current: u16 },
    /// Persisted event uses an unknown future event kind not supported by this build.
    #[error("unsupported persisted session event kind {kind}")]
    UnsupportedEventKind { kind: String },
    /// Persisted event uses storage features this build cannot decode.
    #[error("session event uses storage features this build cannot read: {features}")]
    UnsupportedStorageFeature { features: String },
}

/// Persisted session event DTO.
#[derive(Debug, Serialize, Deserialize)]
struct PersistedSessionEvent {
    schema_version: u16,
    sequence: u64,
    #[serde(default = "current_unix_timestamp_ms")]
    timestamp_ms: u64,
    session_id: SessionId,
    #[serde(default)]
    provenance: Option<SessionEventProvenance>,
    /// Storage features the event uses; empty for base events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    storage_features: Vec<RecordedStorageFeature>,
    kind: PersistedSessionEventKind,
}

impl From<&SessionEvent> for PersistedSessionEvent {
    fn from(value: &SessionEvent) -> Self {
        Self {
            schema_version: value.schema_version,
            sequence: value.sequence,
            timestamp_ms: value.timestamp_ms,
            session_id: value.session_id,
            provenance: value.provenance.clone(),
            storage_features: bcode_session_models::event_storage_features(&value.kind)
                .into_iter()
                .map(|feature| RecordedStorageFeature {
                    id: feature.id.to_owned(),
                    class: feature.class.as_str().to_owned(),
                    first_event_seq: None,
                    introduced_by: None,
                })
                .collect(),
            kind: PersistedSessionEventKind::from(&value.kind),
        }
    }
}

impl PersistedSessionEvent {
    fn into_domain(self) -> Result<SessionEvent, PersistedSessionEventError> {
        if self.schema_version != CURRENT_SESSION_EVENT_SCHEMA_VERSION {
            return Err(PersistedSessionEventError::UnsupportedSchemaVersion {
                actual: self.schema_version,
                current: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            });
        }
        let kind = self.kind.into_domain();
        if let SessionEventKind::DurableInteractionCommitted { operation } = &kind {
            operation
                .validate()
                .map_err(|_| PersistedSessionEventError::InvalidDurableInteraction)?;
        }
        if let SessionEventKind::TurnContinuationCommitted { operation } = &kind {
            operation
                .validate()
                .map_err(|_| PersistedSessionEventError::InvalidDurableInteraction)?;
        }
        let descriptor = match &kind {
            SessionEventKind::SubmissionAccepted { submission } => {
                submission.execution_descriptor.as_deref()
            }
            SessionEventKind::SubmissionRecoveryAuthorized { descriptor, .. } => Some(descriptor),
            SessionEventKind::WorkSubmissionChanged { change, .. } => match change.as_ref() {
                bcode_session_models::WorkSubmissionChange::Accepted { submission } => {
                    submission.execution_descriptor.as_deref()
                }
                bcode_session_models::WorkSubmissionChange::RecoveryAuthorized {
                    descriptor,
                    ..
                } => Some(descriptor.as_ref()),
                _ => None,
            },
            _ => None,
        };
        crate::submission::validate_descriptor(descriptor)
            .map_err(|_| PersistedSessionEventError::InvalidSubmissionDescriptor)?;
        let event = SessionEvent {
            schema_version: self.schema_version,
            sequence: self.sequence,
            timestamp_ms: self.timestamp_ms,
            session_id: self.session_id,
            provenance: self.provenance,
            kind,
        };
        if let SessionEventKind::ChildSessionCreated {
            spawning: Some(spawn),
            ..
        } = &event.kind
        {
            spawn
                .validate_storage(
                    event.schema_version,
                    bcode_session_models::CURRENT_SESSION_STORAGE_WRITER_EPOCH,
                )
                .map_err(|_| PersistedSessionEventError::InvalidExternalBackendRecord)?;
        }
        if let SessionEventKind::ExternalHarnessOperation { operation } = &event.kind {
            operation
                .validate_event_schema(event.schema_version)
                .map_err(|_| PersistedSessionEventError::InvalidExternalBackendRecord)?;
            if operation.owner.session_id != event.session_id {
                return Err(PersistedSessionEventError::InvalidExternalBackendRecord);
            }
        }
        bcode_session_models::ExternalBackendEnvelope::from_event(&event)
            .map_err(|_| PersistedSessionEventError::InvalidExternalBackendRecord)?;
        Ok(event)
    }
}

/// Persisted session event kind DTO.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PersistedSessionEventKind {
    SessionCreated {
        name: Option<String>,
        #[serde(default)]
        working_directory: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<Box<bcode_session_models::SessionOrigin>>,
    },
    ClientAttached {
        client_id: ClientId,
    },
    ClientDetached {
        client_id: ClientId,
    },
    SubmissionRecoveryAuthorized {
        submission_id: bcode_session_models::SubmissionId,
        expected_accepted_sequence: u64,
        operation_id: String,
        descriptor: bcode_session_models::SubmissionExecutionDescriptor,
    },
    SubmissionPendingCancelled {
        submission_id: bcode_session_models::SubmissionId,
        expected_accepted_sequence: u64,
        operation_id: String,
    },
    SubmissionContextObserved {
        submission_id: bcode_session_models::SubmissionId,
        issue: bcode_session_models::SubmissionContextIssue,
    },
    SubmissionAccepted {
        submission: bcode_session_models::PromptSubmission,
    },
    SubmissionActivated {
        submission_id: bcode_session_models::SubmissionId,
        turn_id: bcode_session_models::TurnId,
        client_id: ClientId,
        text: String,
        admission: TurnAdmissionMetadata,
    },
    SubmissionCancelled {
        submission_id: bcode_session_models::SubmissionId,
    },
    UserMessage {
        client_id: ClientId,
        text: String,
        #[serde(default)]
        admission: TurnAdmissionMetadata,
    },
    AssistantDelta {
        text: String,
    },
    AssistantMessage {
        text: String,
    },
    ToolCallRequested {
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        producer_plugin_id: Option<String>,
        tool_name: String,
        arguments_json: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_directory: Option<std::path::PathBuf>,
    },
    PermissionRequested {
        permission_id: String,
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        producer_plugin_id: Option<String>,
        tool_name: String,
        arguments_json: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch: Option<bcode_session_models::PermissionBatchCorrelation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy_source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<bcode_session_models::PermissionOwner>,
    },
    PermissionResolved {
        permission_id: String,
        approved: bool,
    },
    PageResourcesResolved {
        page_id: String,
        source_digest: String,
        message_sequence: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<Box<bcode_page_models::PageRef>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pending: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        not_fetched: Vec<bcode_session_models::PageResourceIssue>,
    },
    DelegationQueueChanged {
        queue: Box<bcode_session_models::delegation_queue::DelegationQueue>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requests: Vec<bcode_session_models::delegation_queue::DelegationQueuedRequest>,
    },
    OutcomeLedgerChanged {
        ledger: Box<bcode_session_models::outcome_ledger::OutcomeLedger>,
    },
    WorkSubmissionChanged {
        submission_id: bcode_session_models::SubmissionId,
        change: Box<bcode_session_models::WorkSubmissionChange>,
    },
    TurnRoundChanged {
        turn_id: String,
        round: bcode_session_models::TurnRoundState,
    },
    ModelChanged {
        provider: String,
        model: String,
        #[serde(default)]
        selection_source: bcode_session_models::ModelSelectionSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_auth_binding: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_reference: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_fingerprint: Option<String>,
    },
    SystemMessage {
        text: String,
    },
    AgentChanged {
        agent_id: String,
    },
    ModelTurnStarted {
        turn_id: String,
    },
    ModelTurnFinished {
        turn_id: String,
        outcome: ModelTurnOutcome,
        #[serde(default)]
        message: Option<String>,
    },
    ModelUsage {
        turn_id: String,
        usage: SessionTokenUsage,
    },
    ContextCompacted {
        summary: String,
        compacted_through_sequence: u64,
    },
    MilestoneEvaluationRequested {
        request: bcode_session_models::SessionMilestoneEvaluationRequest,
    },
    MilestonePublicationRequested {
        request: bcode_session_models::SessionMilestonePublicationRequest,
    },
    MilestonePublished {
        milestone: bcode_session_models::SessionMilestone,
    },
    MilestoneEvaluationCompleted {
        completion: bcode_session_models::SessionMilestoneEvaluationCompletion,
    },
    AutomaticTitleUpdated {
        evaluation_id: String,
        title: String,
    },
    SessionRenamed {
        name: Option<String>,
    },
    TraceEvent {
        trace: Box<SessionTraceEvent>,
    },
    SkillInvoked {
        skill_id: SkillId,
        arguments: String,
        #[serde(default)]
        source: Option<SkillSource>,
        invoked_at_ms: u64,
    },
    SkillSuggested {
        skill_id: SkillId,
        #[serde(default)]
        reason: Option<String>,
        suggested_at_ms: u64,
    },
    SkillActivated {
        skill_id: SkillId,
        #[serde(default)]
        source: Option<SkillSource>,
        mode: SkillActivationMode,
        activated_at_ms: u64,
    },
    SkillDeactivated {
        skill_id: SkillId,
        deactivated_at_ms: u64,
    },
    SkillContextLoaded {
        skill_id: SkillId,
        bytes_loaded: usize,
        truncated: bool,
        loaded_at_ms: u64,
        #[serde(default)]
        source: Option<SkillSource>,
        #[serde(default)]
        preview: Option<String>,
    },
    SkillInvocationFailed {
        skill_id: SkillId,
        error: String,
        failed_at_ms: u64,
    },
    /// Provider-exposed reasoning text delta.
    AssistantReasoningDelta {
        text: String,
    },
    /// Completed provider-exposed reasoning text.
    AssistantReasoningMessage {
        text: String,
    },
    /// Durable runtime work start marker.
    RuntimeWorkStarted {
        work_id: WorkId,
        kind: RuntimeWorkKind,
        label: String,
        #[serde(default)]
        tool_call_id: Option<String>,
        #[serde(default)]
        plugin_id: Option<String>,
        #[serde(default)]
        service_interface: Option<String>,
        #[serde(default)]
        operation: Option<String>,
        #[serde(default)]
        parent_work_id: Option<WorkId>,
        #[serde(default)]
        started_at_ms: Option<u64>,
        #[serde(default)]
        cancellable: bool,
    },
    /// Durable runtime work cancellation request marker.
    RuntimeWorkCancelRequested {
        work_id: WorkId,
        #[serde(default)]
        requested_at_ms: Option<u64>,
        #[serde(default)]
        client_id: Option<ClientId>,
    },
    /// Durable runtime work finish marker.
    RuntimeWorkFinished {
        work_id: WorkId,
        status: RuntimeWorkStatus,
        #[serde(default)]
        finished_at_ms: Option<u64>,
        #[serde(default)]
        message: Option<String>,
    },
    /// Durable runtime work progress marker.
    RuntimeWorkProgress {
        work_id: WorkId,
        message: String,
        #[serde(default)]
        progress_at_ms: Option<u64>,
        #[serde(default)]
        completed_units: Option<u64>,
        #[serde(default)]
        total_units: Option<u64>,
    },
    /// Durable marker that a model turn cancellation was requested.
    ModelTurnCancelRequested {
        turn_id: String,
        #[serde(default)]
        requested_at_ms: Option<u64>,
        #[serde(default)]
        client_id: Option<ClientId>,
    },
    /// Durable marker that moves the session's canonical working directory.
    WorkingDirectoryChanged {
        old_working_directory: PathBuf,
        new_working_directory: PathBuf,
    },
    /// Durable provenance marker for sessions imported from external agents.
    SessionImported {
        source_id: String,
        source_display_name: String,
        external_session_id: String,
        imported_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_digest: Option<String>,
    },
    SessionDerived {
        source_session_id: SessionId,
        source_generation: u64,
        source_cutoff_sequence: u64,
        producer: String,
        operation_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_source_sequence: Option<u64>,
        derived_at_ms: u64,
    },
    /// Durable marker for Ralph loop lifecycle events relevant to this session.
    RalphLifecycle {
        loop_name: String,
        state_dir: PathBuf,
        kind: String,
        message: String,
        occurred_at_ms: u64,
    },
    /// Durable session-specific model reasoning selection.
    ReasoningChanged {
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_scope: Option<bcode_session_models::ModelScopeKey>,
    },
    ProviderContextCompacted {
        snapshot: ProviderContextSnapshot,
        compacted_through_sequence: u64,
    },
    RequestContextObserved {
        observation: RequestContextObservation,
    },
    PluginStatusNote {
        plugin_id: String,
        note_id: String,
        text: String,
        #[serde(default)]
        metadata: BTreeMap<String, serde_json::Value>,
    },
    InertHistory {
        event_type: String,
        payload: serde_json::Value,
    },
    ToolInvocationLifecycle {
        event: bcode_session_models::ToolInvocationLifecycleEvent,
    },
    ToolContribution {
        event: bcode_session_models::ToolContributionEvent,
    },
    ToolExchangeRequested {
        request: bcode_session_models::ToolExchangeRequest,
    },
    ToolExchangeResolved {
        event: bcode_session_models::ToolExchangeResolutionEvent,
    },
    ToolInvocationResultRecorded {
        record: bcode_session_models::ToolInvocationResultRecord,
    },
    ToolContributionPlaced {
        envelope: bcode_session_models::ToolContributionEnvelope,
    },
    ExecutionSessionCreated {
        provenance: Box<bcode_session_models::ExecutionSessionProvenance>,
        visibility: bcode_session_models::SessionVisibility,
    },
    AssistantReasoningActivity {
        turn_id: String,
        activity: bcode_session_models::ReasoningActivity,
    },
    AssistantResponseSegment {
        turn_id: String,
        segment_id: String,
        segment_order: u32,
        text: String,
    },
    PositionedAssistantResponseSegment {
        turn_id: String,
        output_position: bcode_session_models::TurnOutputPosition,
        segment_id: String,
        segment_order: u32,
        text: String,
    },
    PositionedAssistantReasoningActivity {
        turn_id: String,
        output_position: bcode_session_models::TurnOutputPosition,
        activity: bcode_session_models::ReasoningActivity,
    },
    PositionedToolCallRequested {
        turn_id: String,
        output_position: bcode_session_models::TurnOutputPosition,
        tool_call_id: String,
        producer_plugin_id: Option<String>,
        tool_name: String,
        arguments_json: String,
        working_directory: Option<PathBuf>,
    },
    ModelFeatureFidelityNegotiated {
        turn_id: String,
        feature: bcode_session_models::ModelFeatureFidelity,
    },
    ChildSessionCreated {
        request: Box<bcode_session_models::SessionChildCreateRequest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spawning: Option<Box<bcode_session_models::SessionSpawnRequest>>,
    },
    SessionChildLinked {
        child_id: SessionId,
    },
    SessionChildPublished {
        child_id: SessionId,
        title: Option<String>,
    },
    SessionChildrenReconciled {
        verified_children: u64,
    },
    DurableInteractionCommitted {
        operation: bcode_session_models::DurableInteractionOperation,
    },
    TurnContinuationCommitted {
        operation: Box<bcode_session_models::TurnContinuationOperation>,
    },
    ExternalHarnessOperation {
        operation: Box<bcode_session_models::ExternalHarnessOperation>,
    },
    /// Durable verified association with a managed native session, not diagnostic trace.
    ExternalBackendBound {
        version: u16,
        instance: Box<bcode_harness_models::HarnessInstance>,
        binding: Box<bcode_harness_models::HarnessSessionBinding>,
    },
    /// Retained managed input admission; does not itself deliver native input.
    ExternalSubmissionAccepted {
        version: u16,
        submission: Box<bcode_harness_models::HarnessSubmission>,
    },
    /// Correlated native delivery/execution/settlement evidence; never replay authority.
    ExternalDeliveryObserved {
        version: u16,
        receipt: Box<bcode_harness_models::HarnessReceipt>,
    },
    /// Normalized semantic native output. Observed tools never dispatch Bcode tools.
    ExternalObservationRecorded {
        version: u16,
        observation: Box<bcode_harness_models::HarnessObservation>,
    },
    /// Canonical resolution of an exact previously observed interaction.
    ExternalInteractionResponded {
        version: u16,
        interaction: Box<bcode_harness_models::HarnessInteraction>,
        response: Box<bcode_harness_models::HarnessResponse>,
    },
}

impl From<&SessionEventKind> for PersistedSessionEventKind {
    #[allow(clippy::too_many_lines)]
    fn from(value: &SessionEventKind) -> Self {
        match value {
            SessionEventKind::TurnContinuationCommitted { operation } => {
                Self::TurnContinuationCommitted {
                    operation: operation.clone(),
                }
            }
            SessionEventKind::DurableInteractionCommitted { operation } => {
                Self::DurableInteractionCommitted {
                    operation: operation.clone(),
                }
            }
            SessionEventKind::ExternalHarnessOperation { operation } => {
                Self::ExternalHarnessOperation {
                    operation: operation.clone(),
                }
            }
            SessionEventKind::ExternalBackendBound {
                version,
                instance,
                binding,
            } => Self::ExternalBackendBound {
                version: *version,
                instance: instance.clone(),
                binding: binding.clone(),
            },
            SessionEventKind::ExternalSubmissionAccepted {
                version,
                submission,
            } => Self::ExternalSubmissionAccepted {
                version: *version,
                submission: submission.clone(),
            },
            SessionEventKind::ExternalDeliveryObserved { version, receipt } => {
                Self::ExternalDeliveryObserved {
                    version: *version,
                    receipt: receipt.clone(),
                }
            }
            SessionEventKind::ExternalObservationRecorded {
                version,
                observation,
            } => Self::ExternalObservationRecorded {
                version: *version,
                observation: observation.clone(),
            },
            SessionEventKind::ExternalInteractionResponded {
                version,
                interaction,
                response,
            } => Self::ExternalInteractionResponded {
                version: *version,
                interaction: interaction.clone(),
                response: response.clone(),
            },

            SessionEventKind::MilestoneEvaluationRequested { request } => {
                Self::MilestoneEvaluationRequested {
                    request: request.clone(),
                }
            }
            SessionEventKind::MilestonePublicationRequested { request } => {
                Self::MilestonePublicationRequested {
                    request: request.clone(),
                }
            }
            SessionEventKind::MilestonePublished { milestone } => Self::MilestonePublished {
                milestone: milestone.clone(),
            },
            SessionEventKind::MilestoneEvaluationCompleted { completion } => {
                Self::MilestoneEvaluationCompleted {
                    completion: completion.clone(),
                }
            }
            SessionEventKind::AutomaticTitleUpdated {
                evaluation_id,
                title,
            } => Self::AutomaticTitleUpdated {
                evaluation_id: evaluation_id.clone(),
                title: title.clone(),
            },
            SessionEventKind::SessionChildrenReconciled { verified_children } => {
                Self::SessionChildrenReconciled {
                    verified_children: *verified_children,
                }
            }
            SessionEventKind::SessionChildLinked { child_id } => Self::SessionChildLinked {
                child_id: *child_id,
            },
            SessionEventKind::SessionChildPublished { child_id, title } => {
                Self::SessionChildPublished {
                    child_id: *child_id,
                    title: title.clone(),
                }
            }
            SessionEventKind::ChildSessionCreated { request, spawning } => {
                Self::ChildSessionCreated {
                    request: request.clone(),
                    spawning: spawning.clone(),
                }
            }
            SessionEventKind::SessionCreated {
                name,
                working_directory,
                origin,
            } => Self::SessionCreated {
                name: name.clone(),
                working_directory: working_directory.clone(),
                origin: origin.clone(),
            },
            SessionEventKind::ClientAttached { client_id } => Self::ClientAttached {
                client_id: *client_id,
            },
            SessionEventKind::ClientDetached { client_id } => Self::ClientDetached {
                client_id: *client_id,
            },
            SessionEventKind::SubmissionRecoveryAuthorized {
                submission_id,
                expected_accepted_sequence,
                operation_id,
                descriptor,
            } => Self::SubmissionRecoveryAuthorized {
                submission_id: submission_id.clone(),
                expected_accepted_sequence: *expected_accepted_sequence,
                operation_id: operation_id.clone(),
                descriptor: descriptor.clone(),
            },
            SessionEventKind::SubmissionPendingCancelled {
                submission_id,
                expected_accepted_sequence,
                operation_id,
            } => Self::SubmissionPendingCancelled {
                submission_id: submission_id.clone(),
                expected_accepted_sequence: *expected_accepted_sequence,
                operation_id: operation_id.clone(),
            },
            SessionEventKind::SubmissionContextObserved {
                submission_id,
                issue,
            } => Self::SubmissionContextObserved {
                submission_id: submission_id.clone(),
                issue: *issue,
            },
            SessionEventKind::SubmissionAccepted { submission } => Self::SubmissionAccepted {
                submission: submission.clone(),
            },
            SessionEventKind::SubmissionActivated {
                submission_id,
                turn_id,
                client_id,
                text,
                admission,
            } => Self::SubmissionActivated {
                submission_id: submission_id.clone(),
                turn_id: turn_id.clone(),
                client_id: *client_id,
                text: text.clone(),
                admission: admission.clone(),
            },
            SessionEventKind::SubmissionCancelled { submission_id } => Self::SubmissionCancelled {
                submission_id: submission_id.clone(),
            },
            SessionEventKind::UserMessage {
                client_id,
                text,
                admission,
            } => Self::UserMessage {
                client_id: *client_id,
                text: text.clone(),
                admission: admission.clone(),
            },
            SessionEventKind::AssistantDelta { text } => {
                Self::AssistantDelta { text: text.clone() }
            }
            SessionEventKind::AssistantMessage { text } => {
                Self::AssistantMessage { text: text.clone() }
            }
            SessionEventKind::ToolCallRequested {
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                working_directory,
            } => Self::ToolCallRequested {
                tool_call_id: tool_call_id.clone(),
                producer_plugin_id: producer_plugin_id.clone(),
                tool_name: tool_name.clone(),
                arguments_json: arguments_json.clone(),
                working_directory: working_directory.clone(),
            },
            SessionEventKind::PermissionRequested {
                permission_id,
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                batch,
                policy_source,
                policy_reason,
                owner,
            } => Self::PermissionRequested {
                permission_id: permission_id.clone(),
                tool_call_id: tool_call_id.clone(),
                producer_plugin_id: producer_plugin_id.clone(),
                tool_name: tool_name.clone(),
                arguments_json: arguments_json.clone(),
                batch: batch.clone(),
                policy_source: policy_source.clone(),
                policy_reason: policy_reason.clone(),
                owner: owner.clone(),
            },
            SessionEventKind::PageResourcesResolved {
                page_id,
                source_digest,
                message_sequence,
                page,
                pending,
                not_fetched,
            } => Self::PageResourcesResolved {
                page_id: page_id.clone(),
                source_digest: source_digest.clone(),
                message_sequence: *message_sequence,
                page: page.clone(),
                pending: pending.clone(),
                not_fetched: not_fetched.clone(),
            },
            SessionEventKind::DelegationQueueChanged { queue, requests } => {
                Self::DelegationQueueChanged {
                    queue: queue.clone(),
                    requests: requests.clone(),
                }
            }
            SessionEventKind::OutcomeLedgerChanged { ledger } => Self::OutcomeLedgerChanged {
                ledger: ledger.clone(),
            },
            SessionEventKind::WorkSubmissionChanged {
                submission_id,
                change,
            } => Self::WorkSubmissionChanged {
                submission_id: submission_id.clone(),
                change: change.clone(),
            },
            SessionEventKind::TurnRoundChanged { turn_id, round } => Self::TurnRoundChanged {
                turn_id: turn_id.clone(),
                round: round.clone(),
            },
            SessionEventKind::PermissionResolved {
                permission_id,
                approved,
            } => Self::PermissionResolved {
                permission_id: permission_id.clone(),
                approved: *approved,
            },
            SessionEventKind::ModelChanged {
                provider,
                model,
                selection_source,
                external_auth_binding,
                account_reference,
                execution_fingerprint,
            } => Self::ModelChanged {
                provider: provider.clone(),
                model: model.clone(),
                selection_source: *selection_source,
                external_auth_binding: external_auth_binding.clone(),
                account_reference: account_reference.clone(),
                execution_fingerprint: execution_fingerprint.clone(),
            },
            SessionEventKind::SystemMessage { text } => Self::SystemMessage { text: text.clone() },
            SessionEventKind::AgentChanged { agent_id } => Self::AgentChanged {
                agent_id: agent_id.clone(),
            },
            SessionEventKind::ModelTurnStarted { turn_id } => Self::ModelTurnStarted {
                turn_id: turn_id.clone(),
            },
            SessionEventKind::ModelFeatureFidelityNegotiated { turn_id, feature } => {
                Self::ModelFeatureFidelityNegotiated {
                    turn_id: turn_id.clone(),
                    feature: feature.clone(),
                }
            }
            SessionEventKind::ModelTurnFinished {
                turn_id,
                outcome,
                message,
            } => Self::ModelTurnFinished {
                turn_id: turn_id.clone(),
                outcome: *outcome,
                message: message.clone(),
            },
            SessionEventKind::ModelUsage { turn_id, usage } => Self::ModelUsage {
                turn_id: turn_id.clone(),
                usage: usage.clone(),
            },
            SessionEventKind::ContextCompacted {
                summary,
                compacted_through_sequence,
            } => Self::ContextCompacted {
                summary: summary.clone(),
                compacted_through_sequence: *compacted_through_sequence,
            },
            SessionEventKind::SessionRenamed { name } => {
                Self::SessionRenamed { name: name.clone() }
            }
            SessionEventKind::TraceEvent { trace } => Self::TraceEvent {
                trace: trace.clone(),
            },
            SessionEventKind::SkillInvoked {
                skill_id,
                arguments,
                source,
                invoked_at_ms,
            } => Self::SkillInvoked {
                skill_id: skill_id.clone(),
                arguments: arguments.clone(),
                source: source.clone(),
                invoked_at_ms: *invoked_at_ms,
            },
            SessionEventKind::SkillSuggested {
                skill_id,
                reason,
                suggested_at_ms,
            } => Self::SkillSuggested {
                skill_id: skill_id.clone(),
                reason: reason.clone(),
                suggested_at_ms: *suggested_at_ms,
            },
            SessionEventKind::SkillActivated {
                skill_id,
                source,
                mode,
                activated_at_ms,
            } => Self::SkillActivated {
                skill_id: skill_id.clone(),
                source: source.clone(),
                mode: *mode,
                activated_at_ms: *activated_at_ms,
            },
            SessionEventKind::SkillDeactivated {
                skill_id,
                deactivated_at_ms,
            } => Self::SkillDeactivated {
                skill_id: skill_id.clone(),
                deactivated_at_ms: *deactivated_at_ms,
            },
            SessionEventKind::SkillContextLoaded {
                skill_id,
                bytes_loaded,
                truncated,
                loaded_at_ms,
                source,
                preview,
            } => Self::SkillContextLoaded {
                skill_id: skill_id.clone(),
                bytes_loaded: *bytes_loaded,
                truncated: *truncated,
                loaded_at_ms: *loaded_at_ms,
                source: source.clone(),
                preview: preview.clone(),
            },
            SessionEventKind::SkillInvocationFailed {
                skill_id,
                error,
                failed_at_ms,
            } => Self::SkillInvocationFailed {
                skill_id: skill_id.clone(),
                error: error.clone(),
                failed_at_ms: *failed_at_ms,
            },
            SessionEventKind::AssistantReasoningDelta { text } => {
                Self::AssistantReasoningDelta { text: text.clone() }
            }
            SessionEventKind::AssistantReasoningMessage { text } => {
                Self::AssistantReasoningMessage { text: text.clone() }
            }
            SessionEventKind::RuntimeWorkStarted {
                work_id,
                kind,
                label,
                tool_call_id,
                plugin_id,
                service_interface,
                operation,
                parent_work_id,
                started_at_ms,
                cancellable,
            } => Self::RuntimeWorkStarted {
                work_id: work_id.clone(),
                kind: *kind,
                label: label.clone(),
                tool_call_id: tool_call_id.clone(),
                plugin_id: plugin_id.clone(),
                service_interface: service_interface.clone(),
                operation: operation.clone(),
                parent_work_id: parent_work_id.clone(),
                started_at_ms: *started_at_ms,
                cancellable: *cancellable,
            },
            SessionEventKind::RuntimeWorkCancelRequested {
                work_id,
                requested_at_ms,
                client_id,
            } => Self::RuntimeWorkCancelRequested {
                work_id: work_id.clone(),
                requested_at_ms: *requested_at_ms,
                client_id: *client_id,
            },
            SessionEventKind::RuntimeWorkFinished {
                work_id,
                status,
                finished_at_ms,
                message,
            } => Self::RuntimeWorkFinished {
                work_id: work_id.clone(),
                status: *status,
                finished_at_ms: *finished_at_ms,
                message: message.clone(),
            },
            SessionEventKind::RuntimeWorkProgress {
                work_id,
                message,
                progress_at_ms,
                completed_units,
                total_units,
            } => Self::RuntimeWorkProgress {
                work_id: work_id.clone(),
                message: message.clone(),
                progress_at_ms: *progress_at_ms,
                completed_units: *completed_units,
                total_units: *total_units,
            },
            SessionEventKind::ModelTurnCancelRequested {
                turn_id,
                requested_at_ms,
                client_id,
            } => Self::ModelTurnCancelRequested {
                turn_id: turn_id.clone(),
                requested_at_ms: *requested_at_ms,
                client_id: *client_id,
            },
            SessionEventKind::ToolInvocationLifecycle { event } => Self::ToolInvocationLifecycle {
                event: event.clone(),
            },
            SessionEventKind::ToolContribution { event } => Self::ToolContribution {
                event: event.clone(),
            },
            SessionEventKind::ToolExchangeRequested { request } => Self::ToolExchangeRequested {
                request: request.clone(),
            },
            SessionEventKind::ToolExchangeResolved { event } => Self::ToolExchangeResolved {
                event: event.clone(),
            },
            SessionEventKind::ToolInvocationResultRecorded { record } => {
                Self::ToolInvocationResultRecorded {
                    record: record.clone(),
                }
            }
            SessionEventKind::ToolContributionPlaced { envelope } => Self::ToolContributionPlaced {
                envelope: envelope.clone(),
            },
            SessionEventKind::ExecutionSessionCreated {
                provenance,
                visibility,
            } => Self::ExecutionSessionCreated {
                provenance: provenance.clone(),
                visibility: *visibility,
            },
            SessionEventKind::AssistantReasoningActivity { turn_id, activity } => {
                Self::AssistantReasoningActivity {
                    turn_id: turn_id.clone(),
                    activity: activity.clone(),
                }
            }
            SessionEventKind::AssistantResponseSegment {
                turn_id,
                segment_id,
                segment_order,
                text,
            } => Self::AssistantResponseSegment {
                turn_id: turn_id.clone(),
                segment_id: segment_id.clone(),
                segment_order: *segment_order,
                text: text.clone(),
            },
            SessionEventKind::PositionedAssistantResponseSegment {
                turn_id,
                output_position,
                segment_id,
                segment_order,
                text,
            } => Self::PositionedAssistantResponseSegment {
                turn_id: turn_id.clone(),
                output_position: *output_position,
                segment_id: segment_id.clone(),
                segment_order: *segment_order,
                text: text.clone(),
            },
            SessionEventKind::PositionedAssistantReasoningActivity {
                turn_id,
                output_position,
                activity,
            } => Self::PositionedAssistantReasoningActivity {
                turn_id: turn_id.clone(),
                output_position: *output_position,
                activity: activity.clone(),
            },
            SessionEventKind::PositionedToolCallRequested {
                turn_id,
                output_position,
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                working_directory,
            } => Self::PositionedToolCallRequested {
                turn_id: turn_id.clone(),
                output_position: *output_position,
                tool_call_id: tool_call_id.clone(),
                producer_plugin_id: producer_plugin_id.clone(),
                tool_name: tool_name.clone(),
                arguments_json: arguments_json.clone(),
                working_directory: working_directory.clone(),
            },
            SessionEventKind::WorkingDirectoryChanged {
                old_working_directory,
                new_working_directory,
            } => Self::WorkingDirectoryChanged {
                old_working_directory: old_working_directory.clone(),
                new_working_directory: new_working_directory.clone(),
            },
            SessionEventKind::SessionImported {
                source_id,
                source_display_name,
                external_session_id,
                imported_at_ms,
                content_digest,
            } => Self::SessionImported {
                source_id: source_id.clone(),
                source_display_name: source_display_name.clone(),
                external_session_id: external_session_id.clone(),
                imported_at_ms: *imported_at_ms,
                content_digest: content_digest.clone(),
            },
            SessionEventKind::SessionDerived {
                source_session_id,
                source_generation,
                source_cutoff_sequence,
                producer,
                operation_kind,
                selected_source_sequence,
                derived_at_ms,
            } => Self::SessionDerived {
                source_session_id: *source_session_id,
                source_generation: *source_generation,
                source_cutoff_sequence: *source_cutoff_sequence,
                producer: producer.clone(),
                operation_kind: operation_kind.clone(),
                selected_source_sequence: *selected_source_sequence,
                derived_at_ms: *derived_at_ms,
            },
            SessionEventKind::RalphLifecycle {
                loop_name,
                state_dir,
                kind,
                message,
                occurred_at_ms,
            } => Self::RalphLifecycle {
                loop_name: loop_name.clone(),
                state_dir: state_dir.clone(),
                kind: kind.clone(),
                message: message.clone(),
                occurred_at_ms: *occurred_at_ms,
            },
            SessionEventKind::ReasoningChanged {
                effort,
                summary,
                model_scope,
            } => Self::ReasoningChanged {
                effort: effort.clone(),
                summary: summary.clone(),
                model_scope: model_scope.clone(),
            },
            SessionEventKind::ProviderContextCompacted {
                snapshot,
                compacted_through_sequence,
            } => Self::ProviderContextCompacted {
                snapshot: snapshot.clone(),
                compacted_through_sequence: *compacted_through_sequence,
            },
            SessionEventKind::RequestContextObserved { observation } => {
                Self::RequestContextObserved {
                    observation: observation.clone(),
                }
            }
            SessionEventKind::PluginStatusNote {
                plugin_id,
                note_id,
                text,
                metadata,
            } => Self::PluginStatusNote {
                plugin_id: plugin_id.clone(),
                note_id: note_id.clone(),
                text: text.clone(),
                metadata: metadata.clone(),
            },
            SessionEventKind::InertHistory {
                event_type,
                payload,
            } => Self::InertHistory {
                event_type: event_type.clone(),
                payload: payload.clone(),
            },
        }
    }
}

impl PersistedSessionEventKind {
    #[allow(clippy::too_many_lines)]
    fn into_domain(self) -> SessionEventKind {
        match self {
            Self::TurnContinuationCommitted { operation } => {
                SessionEventKind::TurnContinuationCommitted { operation }
            }
            Self::DurableInteractionCommitted { operation } => {
                SessionEventKind::DurableInteractionCommitted { operation }
            }
            Self::ExternalHarnessOperation { operation } => {
                SessionEventKind::ExternalHarnessOperation { operation }
            }
            Self::ExternalBackendBound {
                version,
                instance,
                binding,
            } => SessionEventKind::ExternalBackendBound {
                version,
                instance,
                binding,
            },
            Self::ExternalSubmissionAccepted {
                version,
                submission,
            } => SessionEventKind::ExternalSubmissionAccepted {
                version,
                submission,
            },
            Self::ExternalDeliveryObserved { version, receipt } => {
                SessionEventKind::ExternalDeliveryObserved { version, receipt }
            }
            Self::ExternalObservationRecorded {
                version,
                observation,
            } => SessionEventKind::ExternalObservationRecorded {
                version,
                observation,
            },
            Self::ExternalInteractionResponded {
                version,
                interaction,
                response,
            } => SessionEventKind::ExternalInteractionResponded {
                version,
                interaction,
                response,
            },

            Self::SessionChildrenReconciled { verified_children } => {
                SessionEventKind::SessionChildrenReconciled { verified_children }
            }
            Self::SessionChildLinked { child_id } => {
                SessionEventKind::SessionChildLinked { child_id }
            }
            Self::SessionChildPublished { child_id, title } => {
                SessionEventKind::SessionChildPublished { child_id, title }
            }
            Self::ChildSessionCreated { request, spawning } => {
                SessionEventKind::ChildSessionCreated { request, spawning }
            }
            Self::SessionCreated {
                name,
                working_directory,
                origin,
            } => SessionEventKind::SessionCreated {
                name,
                working_directory,
                origin,
            },
            Self::ClientAttached { client_id } => SessionEventKind::ClientAttached { client_id },
            Self::ClientDetached { client_id } => SessionEventKind::ClientDetached { client_id },
            Self::SubmissionRecoveryAuthorized {
                submission_id,
                expected_accepted_sequence,
                operation_id,
                descriptor,
            } => SessionEventKind::SubmissionRecoveryAuthorized {
                submission_id,
                expected_accepted_sequence,
                operation_id,
                descriptor,
            },
            Self::SubmissionPendingCancelled {
                submission_id,
                expected_accepted_sequence,
                operation_id,
            } => SessionEventKind::SubmissionPendingCancelled {
                submission_id,
                expected_accepted_sequence,
                operation_id,
            },
            Self::SubmissionContextObserved {
                submission_id,
                issue,
            } => SessionEventKind::SubmissionContextObserved {
                submission_id,
                issue,
            },
            Self::SubmissionAccepted { submission } => {
                SessionEventKind::SubmissionAccepted { submission }
            }
            Self::SubmissionActivated {
                submission_id,
                turn_id,
                client_id,
                text,
                admission,
            } => SessionEventKind::SubmissionActivated {
                submission_id,
                turn_id,
                client_id,
                text,
                admission,
            },
            Self::SubmissionCancelled { submission_id } => {
                SessionEventKind::SubmissionCancelled { submission_id }
            }
            Self::UserMessage {
                client_id,
                text,
                admission,
            } => SessionEventKind::UserMessage {
                client_id,
                text,
                admission,
            },
            Self::AssistantDelta { text } => SessionEventKind::AssistantDelta { text },
            Self::AssistantMessage { text } => SessionEventKind::AssistantMessage { text },
            Self::ToolCallRequested {
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                working_directory,
            } => SessionEventKind::ToolCallRequested {
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                working_directory,
            },
            Self::PermissionRequested {
                permission_id,
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                batch,
                policy_source,
                policy_reason,
                owner,
            } => SessionEventKind::PermissionRequested {
                permission_id,
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                batch,
                policy_source,
                policy_reason,
                owner,
            },
            Self::PageResourcesResolved {
                page_id,
                source_digest,
                message_sequence,
                page,
                pending,
                not_fetched,
            } => SessionEventKind::PageResourcesResolved {
                page_id,
                source_digest,
                message_sequence,
                page,
                pending,
                not_fetched,
            },
            Self::DelegationQueueChanged { queue, requests } => {
                SessionEventKind::DelegationQueueChanged { queue, requests }
            }
            Self::OutcomeLedgerChanged { ledger } => {
                SessionEventKind::OutcomeLedgerChanged { ledger }
            }
            Self::WorkSubmissionChanged {
                submission_id,
                change,
            } => SessionEventKind::WorkSubmissionChanged {
                submission_id,
                change,
            },
            Self::TurnRoundChanged { turn_id, round } => {
                SessionEventKind::TurnRoundChanged { turn_id, round }
            }
            Self::PermissionResolved {
                permission_id,
                approved,
            } => SessionEventKind::PermissionResolved {
                permission_id,
                approved,
            },
            Self::ModelChanged {
                provider,
                model,
                selection_source,
                external_auth_binding,
                account_reference,
                execution_fingerprint,
            } => SessionEventKind::ModelChanged {
                provider,
                model,
                selection_source,
                external_auth_binding,
                account_reference,
                execution_fingerprint,
            },
            Self::SystemMessage { text } => SessionEventKind::SystemMessage { text },
            Self::AgentChanged { agent_id } => SessionEventKind::AgentChanged { agent_id },
            Self::ModelTurnStarted { turn_id } => SessionEventKind::ModelTurnStarted { turn_id },
            Self::ModelFeatureFidelityNegotiated { turn_id, feature } => {
                SessionEventKind::ModelFeatureFidelityNegotiated { turn_id, feature }
            }
            Self::ModelTurnFinished {
                turn_id,
                outcome,
                message,
            } => SessionEventKind::ModelTurnFinished {
                turn_id,
                outcome,
                message,
            },
            Self::ModelUsage { turn_id, usage } => SessionEventKind::ModelUsage { turn_id, usage },
            Self::ContextCompacted {
                summary,
                compacted_through_sequence,
            } => SessionEventKind::ContextCompacted {
                summary,
                compacted_through_sequence,
            },
            Self::MilestoneEvaluationRequested { request } => {
                SessionEventKind::MilestoneEvaluationRequested { request }
            }
            Self::MilestonePublicationRequested { request } => {
                SessionEventKind::MilestonePublicationRequested { request }
            }
            Self::MilestonePublished { milestone } => {
                SessionEventKind::MilestonePublished { milestone }
            }
            Self::MilestoneEvaluationCompleted { completion } => {
                SessionEventKind::MilestoneEvaluationCompleted { completion }
            }
            Self::AutomaticTitleUpdated {
                evaluation_id,
                title,
            } => SessionEventKind::AutomaticTitleUpdated {
                evaluation_id,
                title,
            },
            Self::SessionRenamed { name } => SessionEventKind::SessionRenamed { name },
            Self::TraceEvent { trace } => SessionEventKind::TraceEvent { trace },
            Self::SkillInvoked {
                skill_id,
                arguments,
                source,
                invoked_at_ms,
            } => SessionEventKind::SkillInvoked {
                skill_id,
                arguments,
                source,
                invoked_at_ms,
            },
            Self::SkillSuggested {
                skill_id,
                reason,
                suggested_at_ms,
            } => SessionEventKind::SkillSuggested {
                skill_id,
                reason,
                suggested_at_ms,
            },
            Self::SkillActivated {
                skill_id,
                source,
                mode,
                activated_at_ms,
            } => SessionEventKind::SkillActivated {
                skill_id,
                source,
                mode,
                activated_at_ms,
            },
            Self::SkillDeactivated {
                skill_id,
                deactivated_at_ms,
            } => SessionEventKind::SkillDeactivated {
                skill_id,
                deactivated_at_ms,
            },
            Self::SkillContextLoaded {
                skill_id,
                bytes_loaded,
                truncated,
                loaded_at_ms,
                source,
                preview,
            } => SessionEventKind::SkillContextLoaded {
                skill_id,
                bytes_loaded,
                truncated,
                loaded_at_ms,
                source,
                preview,
            },
            Self::SkillInvocationFailed {
                skill_id,
                error,
                failed_at_ms,
            } => SessionEventKind::SkillInvocationFailed {
                skill_id,
                error,
                failed_at_ms,
            },
            Self::AssistantReasoningDelta { text } => {
                SessionEventKind::AssistantReasoningDelta { text }
            }
            Self::AssistantReasoningMessage { text } => {
                SessionEventKind::AssistantReasoningMessage { text }
            }
            Self::RuntimeWorkStarted {
                work_id,
                kind,
                label,
                tool_call_id,
                plugin_id,
                service_interface,
                operation,
                parent_work_id,
                started_at_ms,
                cancellable,
            } => SessionEventKind::RuntimeWorkStarted {
                work_id,
                kind,
                label,
                tool_call_id,
                plugin_id,
                service_interface,
                operation,
                parent_work_id,
                started_at_ms,
                cancellable,
            },
            Self::RuntimeWorkCancelRequested {
                work_id,
                requested_at_ms,
                client_id,
            } => SessionEventKind::RuntimeWorkCancelRequested {
                work_id,
                requested_at_ms,
                client_id,
            },
            Self::RuntimeWorkFinished {
                work_id,
                status,
                finished_at_ms,
                message,
            } => SessionEventKind::RuntimeWorkFinished {
                work_id,
                status,
                finished_at_ms,
                message,
            },
            Self::RuntimeWorkProgress {
                work_id,
                message,
                progress_at_ms,
                completed_units,
                total_units,
            } => SessionEventKind::RuntimeWorkProgress {
                work_id,
                message,
                progress_at_ms,
                completed_units,
                total_units,
            },
            Self::ModelTurnCancelRequested {
                turn_id,
                requested_at_ms,
                client_id,
            } => SessionEventKind::ModelTurnCancelRequested {
                turn_id,
                requested_at_ms,
                client_id,
            },
            Self::ToolInvocationLifecycle { event } => {
                SessionEventKind::ToolInvocationLifecycle { event }
            }
            Self::ToolContribution { event } => SessionEventKind::ToolContribution { event },
            Self::ToolExchangeRequested { request } => {
                SessionEventKind::ToolExchangeRequested { request }
            }
            Self::ToolExchangeResolved { event } => {
                SessionEventKind::ToolExchangeResolved { event }
            }
            Self::ToolInvocationResultRecorded { record } => {
                SessionEventKind::ToolInvocationResultRecorded { record }
            }
            Self::ToolContributionPlaced { envelope } => {
                SessionEventKind::ToolContributionPlaced { envelope }
            }
            Self::WorkingDirectoryChanged {
                old_working_directory,
                new_working_directory,
            } => SessionEventKind::WorkingDirectoryChanged {
                old_working_directory,
                new_working_directory,
            },
            Self::SessionImported {
                source_id,
                source_display_name,
                external_session_id,
                imported_at_ms,
                content_digest,
            } => SessionEventKind::SessionImported {
                source_id,
                source_display_name,
                external_session_id,
                imported_at_ms,
                content_digest,
            },
            Self::SessionDerived {
                source_session_id,
                source_generation,
                source_cutoff_sequence,
                producer,
                operation_kind,
                selected_source_sequence,
                derived_at_ms,
            } => SessionEventKind::SessionDerived {
                source_session_id,
                source_generation,
                source_cutoff_sequence,
                producer,
                operation_kind,
                selected_source_sequence,
                derived_at_ms,
            },
            Self::RalphLifecycle {
                loop_name,
                state_dir,
                kind,
                message,
                occurred_at_ms,
            } => SessionEventKind::RalphLifecycle {
                loop_name,
                state_dir,
                kind,
                message,
                occurred_at_ms,
            },
            Self::ReasoningChanged {
                effort,
                summary,
                model_scope,
            } => SessionEventKind::ReasoningChanged {
                effort,
                summary,
                model_scope,
            },
            Self::ProviderContextCompacted {
                snapshot,
                compacted_through_sequence,
            } => SessionEventKind::ProviderContextCompacted {
                snapshot,
                compacted_through_sequence,
            },
            Self::RequestContextObserved { observation } => {
                SessionEventKind::RequestContextObserved { observation }
            }
            Self::PluginStatusNote {
                plugin_id,
                note_id,
                text,
                metadata,
            } => SessionEventKind::PluginStatusNote {
                plugin_id,
                note_id,
                text,
                metadata,
            },
            Self::InertHistory {
                event_type,
                payload,
            } => SessionEventKind::InertHistory {
                event_type,
                payload,
            },
            Self::ExecutionSessionCreated {
                provenance,
                visibility,
            } => SessionEventKind::ExecutionSessionCreated {
                provenance,
                visibility,
            },
            Self::AssistantReasoningActivity { turn_id, activity } => {
                SessionEventKind::AssistantReasoningActivity { turn_id, activity }
            }
            Self::AssistantResponseSegment {
                turn_id,
                segment_id,
                segment_order,
                text,
            } => SessionEventKind::AssistantResponseSegment {
                turn_id,
                segment_id,
                segment_order,
                text,
            },
            Self::PositionedAssistantResponseSegment {
                turn_id,
                output_position,
                segment_id,
                segment_order,
                text,
            } => SessionEventKind::PositionedAssistantResponseSegment {
                turn_id,
                output_position,
                segment_id,
                segment_order,
                text,
            },
            Self::PositionedAssistantReasoningActivity {
                turn_id,
                output_position,
                activity,
            } => SessionEventKind::PositionedAssistantReasoningActivity {
                turn_id,
                output_position,
                activity,
            },
            Self::PositionedToolCallRequested {
                turn_id,
                output_position,
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                working_directory,
            } => SessionEventKind::PositionedToolCallRequested {
                turn_id,
                output_position,
                tool_call_id,
                producer_plugin_id,
                tool_name,
                arguments_json,
                working_directory,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::ToolInvocationResult;

    #[test]
    fn permission_batch_retains_legacy_canonical_encoding_and_future_rejection() {
        let session_id = SessionId::new();
        for approved in [false, true] {
            // Persistence JSON is the product input/output in this compatibility test.
            let legacy = serde_json::json!({
                "schema_version": CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                "sequence": 7, "timestamp_ms": 13, "session_id": session_id,
                "kind": {"permission_resolved": {"permission_id": "legacy-checkpoint", "approved": approved}}
            });
            let decoded = decode_session_event(&legacy.to_string()).unwrap();
            assert!(
                matches!(&decoded.kind, SessionEventKind::PermissionResolved {
                permission_id, approved: decision,
            } if permission_id == "legacy-checkpoint" && *decision == approved)
            );
            let encoded = encode_session_event(&decoded).unwrap();
            let encoded: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            assert_eq!(encoded["kind"], legacy["kind"]);
            assert_eq!(decode_session_event(&encoded.to_string()).unwrap(), decoded);
            let mut future = legacy.clone();
            future["schema_version"] = serde_json::json!(CURRENT_SESSION_EVENT_SCHEMA_VERSION + 1);
            assert!(matches!(
                decode_session_event(&future.to_string()),
                Err(PersistedSessionEventError::UnsupportedSchemaVersion { .. })
            ));
            let mut unknown = legacy;
            unknown["kind"] = serde_json::json!({"FuturePermissionBatch": {"approved": approved}});
            assert!(matches!(
                decode_session_event(&unknown.to_string()),
                Err(PersistedSessionEventError::UnsupportedEventKind { .. })
            ));
        }
    }

    #[test]
    fn fence_owned_requests_and_page_resources_persist_with_their_storage_features() {
        let session_id = SessionId::new();
        let event = |sequence, kind| SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind,
        };
        let requested = event(
            3,
            SessionEventKind::PermissionRequested {
                permission_id: "p".into(),
                tool_call_id: String::new(),
                producer_plugin_id: Some("bcode.page".into()),
                tool_name: "page".into(),
                arguments_json: "{}".into(),
                batch: None,
                policy_source: None,
                policy_reason: None,
                owner: Some(bcode_session_models::PermissionOwner::Page {
                    page_id: "chart".into(),
                    source_digest: "d".repeat(64),
                    message_sequence: 2,
                }),
            },
        );
        let resolved = event(
            4,
            SessionEventKind::PageResourcesResolved {
                page_id: "chart".into(),
                source_digest: "d".repeat(64),
                message_sequence: 2,
                page: None,
                pending: vec!["https://cdn.example/a.js".into()],
                not_fetched: Vec::new(),
            },
        );
        for (event, feature, class) in [
            (&requested, "permission_request_owner", "write_incompat"),
            (&resolved, "page_resources_resolved", "compat"),
        ] {
            let encoded = encode_session_event(event).unwrap();
            let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            assert_eq!(value["storage_features"][0]["id"], feature);
            assert_eq!(value["storage_features"][0]["class"], class);
            assert_eq!(&decode_session_event(&encoded).unwrap(), event);
        }
        // A request a tool call owns stays a base event.
        let mut tool = requested;
        if let SessionEventKind::PermissionRequested {
            owner,
            tool_call_id,
            ..
        } = &mut tool.kind
        {
            *owner = None;
            *tool_call_id = "call".into();
        }
        let value: serde_json::Value =
            serde_json::from_str(&encode_session_event(&tool).unwrap()).unwrap();
        assert!(value.get("storage_features").is_none());
    }

    #[test]
    fn delegation_queue_changes_persist_with_the_compatible_queue_feature() {
        use bcode_session_models::delegation::{
            NativeDelegateRequest, NativeDelegationLimits, SessionDelegationPermissions,
        };
        use bcode_session_models::delegation_queue::{
            DelegationQueue, DelegationQueueTask, DelegationQueuedRequest, DelegationTaskState,
        };
        let session_id = SessionId::new();
        let task_id = SessionId::new();
        let mut queue = DelegationQueue::new(3);
        queue.tasks.push(DelegationQueueTask {
            task_id,
            key: Some("lane-a".into()),
            title: Some("Lane A".into()),
            priority: 2,
            order: 0,
            depends_on: Vec::new(),
            ledger_refs: vec!["outcome-1".into()],
            producer_plugin_id: "bcode.harness".into(),
            state: DelegationTaskState::Queued,
            reason: None,
            attempt: 0,
            request_sequence: None,
        });
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 4,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind: SessionEventKind::DelegationQueueChanged {
                queue: Box::new(queue),
                requests: vec![DelegationQueuedRequest {
                    task_id,
                    request: NativeDelegateRequest {
                        child_id: task_id,
                        title: Some("Lane A".into()),
                        prompt: "do lane a".into(),
                        agent: None,
                        model: None,
                        working_directory: None,
                        worktree: false,
                        create_worktree: None,
                        permissions: SessionDelegationPermissions::Inherit,
                        cancel_with_turn: false,
                        notify_parent: true,
                        limits: NativeDelegationLimits::default(),
                    },
                }],
            },
        };
        let encoded = encode_session_event(&event).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["storage_features"][0]["id"], "delegation_queue");
        assert_eq!(value["storage_features"][0]["class"], "compat");
        assert_eq!(decode_session_event(&encoded).unwrap(), event);
    }

    #[test]
    fn outcome_ledger_changes_persist_with_the_compatible_ledger_feature() {
        use bcode_session_models::outcome_ledger::{LedgerItem, OutcomeLedger, OutcomeState};
        let session_id = SessionId::new();
        let mut ledger = OutcomeLedger::new();
        ledger.items.push(LedgerItem {
            id: "login".into(),
            text: "Users can log in".into(),
            state: OutcomeState::Delivered,
            reason: None,
            evidence: vec!["login tests pass".into()],
            children: vec![SessionId::new()],
            order: 0,
        });
        ledger.next_order = 1;
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 5,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind: SessionEventKind::OutcomeLedgerChanged {
                ledger: Box::new(ledger),
            },
        };
        let encoded = encode_session_event(&event).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["storage_features"][0]["id"], "outcome_ledger");
        assert_eq!(value["storage_features"][0]["class"], "compat");
        assert_eq!(decode_session_event(&encoded).unwrap(), event);
    }

    fn child_creation_event(spawned: bool) -> SessionEvent {
        let child_id = SessionId::new();
        let request = bcode_session_models::SessionChildCreateRequest {
            child_id,
            parent_id: SessionId::new(),
            name: Some("child".to_owned()),
            working_directory: "/tmp".into(),
        };
        let spawning = spawned.then(|| {
            Box::new(bcode_session_models::SessionSpawnRequest {
                delegation: None,
                version: 1,
                creation: request.clone(),
                worktree_directory: Some("/tmp".into()),
                input: "immutable input".to_owned(),
                admission: TurnAdmissionMetadata::default(),
                auth_profile: Some("configured-profile".to_owned()),
                managed: None,
            })
        });
        SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 13,
            session_id: child_id,
            provenance: None,
            kind: SessionEventKind::ChildSessionCreated {
                request: Box::new(request),
                spawning,
            },
        }
    }

    #[test]
    fn child_creation_codec_preserves_composed_request_and_ordinary_absence() {
        for spawned in [false, true] {
            let event = child_creation_event(spawned);
            let encoded = encode_session_event(&event).expect("encode child creation");
            let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            assert_eq!(
                value["kind"]["child_session_created"]
                    .get("spawning")
                    .is_some(),
                spawned
            );
            assert_eq!(
                decode_session_event(&encoded).expect("decode child creation"),
                event
            );
        }
    }

    #[test]
    fn child_creation_codec_rejects_old_and_future_schemas_before_dropping_composition() {
        for spawned in [false, true] {
            let encoded = encode_session_event(&child_creation_event(spawned)).unwrap();
            let mut value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            for schema in [51, CURRENT_SESSION_EVENT_SCHEMA_VERSION + 1] {
                value["schema_version"] = schema.into();
                assert!(matches!(decode_session_event(&value.to_string()),
                    Err(PersistedSessionEventError::UnsupportedSchemaVersion { actual, current })
                    if actual == schema && current == CURRENT_SESSION_EVENT_SCHEMA_VERSION));
            }
        }
    }

    #[test]
    fn model_usage_round_trips_applied_rates_without_catalog_lookup() {
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 9,
            timestamp_ms: 13,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::ModelUsage {
                turn_id: "turn-1".to_owned(),
                usage: SessionTokenUsage {
                    request_id: Some("request-1".to_owned()),
                    observation_id: Some("request-1:usage".to_owned()),
                    terminal: true,
                    cost: Some(bcode_session_models::SessionCostEstimate::Estimated {
                        currency: "USD".to_owned(),
                        total_micros: 15,
                        components: vec![bcode_session_models::SessionCostComponent {
                            bucket: "input".to_owned(),
                            modality: Some("text".to_owned()),
                            tokens: 5,
                            price_micros: 3_000_000,
                            cost_micros: 15,
                        }],
                        source: "remote_catalog".to_owned(),
                        revision: Some("catalog-v1".to_owned()),
                    }),
                    ..SessionTokenUsage::default()
                },
            },
        };

        let encoded = encode_session_event(&event).expect("encode model usage");
        let decoded = decode_session_event(&encoded).expect("decode model usage");

        assert_eq!(decoded, event);
    }

    #[test]
    fn model_usage_round_trips_exact_identity_and_unavailable_outcome() {
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 8,
            timestamp_ms: 12,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::ModelUsage {
                turn_id: "turn-1".to_owned(),
                usage: SessionTokenUsage {
                    request_id: Some("request-1".to_owned()),
                    observation_id: Some("request-1:usage".to_owned()),
                    terminal: true,
                    catalog_provider_id: Some("bedrock".to_owned()),
                    catalog_entry_id: Some("anthropic.claude".to_owned()),
                    cost: Some(bcode_session_models::SessionCostEstimate::Unavailable {
                        reason: bcode_session_models::SessionCostUnavailableReason::RequiredPricingContextUnavailable,
                    }),
                    ..SessionTokenUsage::default()
                },
            },
        };

        let encoded = encode_session_event(&event).expect("encode model usage");
        let decoded = decode_session_event(&encoded).expect("decode model usage");

        assert_eq!(decoded, event);
    }

    #[test]
    fn completed_assistant_segment_round_trips_through_persistence() {
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 7,
            timestamp_ms: 11,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::AssistantResponseSegment {
                turn_id: "turn-1".to_owned(),
                segment_id: "segment-2".to_owned(),
                segment_order: 2,
                text: "complete answer".to_owned(),
            },
        };

        let encoded = encode_session_event(&event).expect("encode assistant segment");
        let decoded = decode_session_event(&encoded).expect("decode assistant segment");

        assert_eq!(decoded, event);
    }

    #[test]
    fn positioned_turn_outputs_round_trip_through_persistence() {
        let position = bcode_session_models::TurnOutputPosition::new(3);
        let variants = [
            SessionEventKind::PositionedAssistantResponseSegment {
                turn_id: "turn-1".to_owned(),
                output_position: position,
                segment_id: "segment-0".to_owned(),
                segment_order: 0,
                text: "answer".to_owned(),
            },
            SessionEventKind::PositionedAssistantReasoningActivity {
                turn_id: "turn-1".to_owned(),
                output_position: position,
                activity: bcode_session_models::ReasoningActivity {
                    activity_id: "reasoning-1".to_owned(),
                    order: 0,
                    status: bcode_session_models::ReasoningActivityStatus::Completed,
                    parts: Vec::new(),
                    opaque: true,
                },
            },
            SessionEventKind::PositionedToolCallRequested {
                turn_id: "turn-1".to_owned(),
                output_position: position,
                tool_call_id: "call-1".to_owned(),
                producer_plugin_id: Some("bcode.filesystem".to_owned()),
                tool_name: "filesystem.read".to_owned(),
                arguments_json: r#"{"path":"src/lib.rs"}"#.to_owned(),
                working_directory: Some(PathBuf::from("/tmp/project")),
            },
        ];
        for (sequence, kind) in variants.into_iter().enumerate() {
            let event = SessionEvent {
                schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: u64::try_from(sequence).unwrap_or(u64::MAX),
                timestamp_ms: 11,
                session_id: SessionId::new(),
                provenance: None,
                kind,
            };
            let encoded = encode_session_event(&event).expect("encode positioned output");
            let decoded = decode_session_event(&encoded).expect("decode positioned output");
            assert_eq!(decoded, event);
        }
    }

    #[test]
    fn structured_reasoning_activity_round_trips_through_persistence() {
        let kind = SessionEventKind::AssistantReasoningActivity {
            turn_id: "turn-1".to_owned(),
            activity: bcode_session_models::ReasoningActivity {
                activity_id: "reasoning-1".to_owned(),
                order: 0,
                status: bcode_session_models::ReasoningActivityStatus::Completed,
                parts: vec![bcode_session_models::ReasoningPart {
                    part_id: "raw-0".to_owned(),
                    kind: bcode_session_models::ReasoningContentKind::Raw,
                    role: bcode_session_models::ReasoningContentRole::Detail,
                    order: 0,
                    text: "raw detail".to_owned(),
                }],
                opaque: true,
            },
        };

        let persisted = PersistedSessionEventKind::from(&kind);
        let decoded = persisted.into_domain();

        assert_eq!(decoded, kind);
        assert!(
            !serde_json::to_string(&decoded)
                .expect("reasoning event should encode")
                .contains("encrypted_content")
        );
    }

    #[test]
    fn generic_invocation_result_record_round_trips_through_persistence() {
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 7,
            timestamp_ms: 9,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call-1".to_owned(),
                    model_output: "done".to_owned(),
                    is_error: false,
                    presentation: None,
                    result: Some(ToolInvocationResult::Json {
                        value: r#"{"ok":true}"#.to_owned(),
                    }),
                    content: Vec::new(),
                },
            },
        };
        let encoded = encode_session_event(&event).expect("encode generic result record");
        let decoded = decode_session_event(&encoded).expect("decode generic result record");

        assert_eq!(decoded, event);
    }

    #[test]
    fn user_message_turn_origin_round_trips_through_persistence() {
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 1,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "background prompt".to_string(),
                admission: TurnAdmissionMetadata {
                    origin: Some(bcode_session_models::TurnOrigin {
                        producer: "test.producer".to_string(),
                        correlation_id: Some("operation-1".to_string()),
                        display_label: Some("Background pass 1".to_string()),
                    }),
                    ..TurnAdmissionMetadata::default()
                },
            },
        };

        let encoded = encode_session_event(&event).expect("event should encode");
        let decoded = decode_session_event(&encoded).expect("event should decode");
        assert_eq!(decoded, event);
    }

    #[test]
    fn rejects_corrupt_current_result_payload() {
        let payload = serde_json::json!({
            "schema_version": CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            "sequence": 1,
            "session_id": SessionId::new(),
            "kind": {
                "tool_invocation_result_recorded": {
                    "record": { "model_output": "missing invocation id" }
                }
            }
        })
        .to_string();

        let error = decode_session_event(&payload).expect_err("corrupt event should fail");

        assert!(matches!(error, PersistedSessionEventError::Json(_)));
    }
}
