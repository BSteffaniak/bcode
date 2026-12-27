//! The typed events one `invoke_tool` call streams to its host.
//!
//! Events flow under the consumer's credit window: sending waits until the consumer holds credit
//! for the next one, so a slow consumer suspends the producer instead of queueing without a bound,
//! and nothing is dropped. A producer that owns a thread waits there with
//! [`on_this_thread`](crate::on_this_thread).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_tool::{ToolEvent, TypedToolEvent};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use serde::{Deserialize, Serialize};

use crate::ServiceCancellation;

/// The event sink a generated `tool/v2` provider receives with a call.
pub type ToolEventSink = TypedServiceEventSink<ToolEvent>;

/// Send `event` once the consumer holds credit for it.
///
/// # Errors
/// Returns an error when the event cannot be encoded, when the stream ended while waiting, or when
/// the consumer rejects the event.
pub async fn send(events: &ToolEventSink, event: &TypedToolEvent) -> Result<(), String> {
    let event = event.to_event().map_err(|error| error.to_string())?;
    deliver(events, event).await
}

async fn deliver(events: &ToolEventSink, event: ToolEvent) -> Result<(), String> {
    events
        .emit(event)
        .await
        .map_err(|_| "invocation event was rejected".to_owned())
}

/// What a [`recording`] sink was sent, for a plugin's tests.
#[derive(Debug, Clone, Default)]
pub struct RecordedEvents(Arc<Mutex<Vec<TypedToolEvent>>>);

impl RecordedEvents {
    /// Every event, in the order it was sent.
    #[must_use]
    pub fn all(&self) -> Vec<TypedToolEvent> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The presentation revisions, in the order they were sent.
    #[must_use]
    pub fn presentations(&self) -> Vec<bcode_tool::ToolPresentationUpdate> {
        self.all()
            .into_iter()
            .filter_map(|event| match event {
                TypedToolEvent::Presentation(update) => Some(update),
                _ => None,
            })
            .collect()
    }
}

/// A sink for a plugin's tests that takes every event at once and records it.
///
/// It refuses an event whose value is not its case's model.
#[must_use]
pub fn recording() -> (ToolEventSink, RecordedEvents) {
    let recorded = RecordedEvents::default();
    let events = recorded.clone();
    let sink = ToolEventSink::new(move |event| {
        let event = TypedToolEvent::from_event(event).map_err(|error| {
            bmux_plugin_sdk::PluginError::ServiceProtocol {
                details: error.to_string(),
            }
        })?;
        events
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        Ok(())
    });
    (sink, recorded)
}

/// The length of `event`'s frame, which the host's limit bounds.
fn encoded_len(event: &ToolEvent) -> Result<usize, serde_json::Error> {
    bmux_plugin_sdk::encode_service_message::<ToolEvent>(event)
        .map(|frame| frame.len())
        .map_err(<serde_json::Error as serde::ser::Error>::custom)
}

/// Default maximum encoded transient progress envelope accepted by the host.
pub const DEFAULT_TRANSIENT_PROGRESS_MAX_ENCODED_BYTES: usize = 256 * 1024;
/// Default producer cadence for replaceable transient progress snapshots.
pub const DEFAULT_TRANSIENT_PROGRESS_MIN_INTERVAL_MS: u64 = 50;

/// Host-advertised bounds for transient plugin progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransientProgressLimits {
    /// Maximum encoded contribution envelope size.
    pub max_encoded_bytes: usize,
    /// Minimum interval between non-terminal producer updates.
    pub min_interval_ms: u64,
}

impl Default for TransientProgressLimits {
    fn default() -> Self {
        Self {
            max_encoded_bytes: DEFAULT_TRANSIENT_PROGRESS_MAX_ENCODED_BYTES,
            min_interval_ms: DEFAULT_TRANSIENT_PROGRESS_MIN_INTERVAL_MS,
        }
    }
}

/// Failure returned while publishing an invocation-owned presentation update.
#[derive(Debug)]
pub enum PresentationUpdateError {
    /// The host rejected the event; no presentation revision was committed.
    EventRejected(String),
    /// The invocation was cancelled before publication.
    Cancelled,
    /// No later monotonic revision can be represented.
    RevisionExhausted,
    /// Typed payload or update serialization failed.
    Encode(serde_json::Error),
    /// The encoded update exceeded the host-advertised bound.
    TooLarge { actual: usize, maximum: usize },
}

impl std::fmt::Display for PresentationUpdateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventRejected(message) => formatter.write_str(message),
            Self::Cancelled => formatter.write_str("presentation update was cancelled"),
            Self::RevisionExhausted => formatter.write_str("presentation revision exhausted"),
            Self::Encode(error) => {
                write!(formatter, "presentation update encoding failed: {error}")
            }
            Self::TooLarge { actual, maximum } => write!(
                formatter,
                "encoded presentation update contains {actual} bytes but maximum is {maximum}"
            ),
        }
    }
}

impl std::error::Error for PresentationUpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(error) => Some(error),
            Self::EventRejected(_)
            | Self::Cancelled
            | Self::RevisionExhausted
            | Self::TooLarge { .. } => None,
        }
    }
}

impl From<serde_json::Error> for PresentationUpdateError {
    fn from(error: serde_json::Error) -> Self {
        Self::Encode(error)
    }
}

/// Small replace-oriented publisher for one invocation-owned primary presentation.
///
/// Every successful call emits one monotonic replacement. Invocation lifecycle closure is owned
/// by the host; plugin code does not remove or promote this presentation at completion.
///
/// Keep one publisher per invocation: another starts again at the first revision, and the host
/// silently discards its updates until they pass the last revision it accepted.
#[derive(Clone)]
pub struct PrimaryPresentationPublisher {
    events: ToolEventSink,
    invocation_id: String,
    producer_id: String,
    generation: u64,
    revision: u64,
    schema: String,
    schema_version: u32,
    retention: bcode_tool::ToolPresentationRetention,
    limits: TransientProgressLimits,
    cancellation: ServiceCancellation,
    last_emitted_at: Option<Instant>,
}

impl std::fmt::Debug for PrimaryPresentationPublisher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PrimaryPresentationPublisher")
            .field("invocation_id", &self.invocation_id)
            .field("producer_id", &self.producer_id)
            .field("schema", &self.schema)
            .field("schema_version", &self.schema_version)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

impl PrimaryPresentationPublisher {
    /// Create a primary presentation publisher using host limits and cancellation.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Identity, schema, and host policy are explicit.
    pub fn with_limits_and_cancellation(
        events: ToolEventSink,
        invocation_id: impl Into<String>,
        producer_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
        retention: bcode_tool::ToolPresentationRetention,
        limits: TransientProgressLimits,
        cancellation: ServiceCancellation,
    ) -> Self {
        Self {
            events,
            invocation_id: invocation_id.into(),
            producer_id: producer_id.into(),
            generation: 0,
            revision: 0,
            schema: schema.into(),
            schema_version,
            retention,
            limits,
            cancellation,
            last_emitted_at: None,
        }
    }

    /// Return whether the producer cadence permits another replacement now.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.cancellation.is_cancelled()
            && self.last_emitted_at.is_none_or(|emitted_at| {
                emitted_at.elapsed() >= Duration::from_millis(self.limits.min_interval_ms)
            })
    }

    /// Replace the current primary payload while changing its producer-owned visual schema.
    ///
    /// This keeps primary identity and revision continuity while allowing one invocation to move
    /// from a compact request visual to a richer result visual.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are cancelled, oversized, exhausted, rejected by
    /// the host, or cannot be encoded.
    pub async fn replace_as<T: Serialize + Sync + ?Sized>(
        &mut self,
        schema: impl Into<String>,
        schema_version: u32,
        payload: &T,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value_as(
            serde_json::to_value(payload)?,
            None,
            schema.into(),
            schema_version,
        )
        .await
    }

    /// Replace the current primary payload and artifact while changing its visual schema.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are cancelled, oversized, exhausted, rejected by
    /// the host, or cannot be encoded.
    pub async fn replace_with_artifact_as<T: Serialize + Sync + ?Sized>(
        &mut self,
        schema: impl Into<String>,
        schema_version: u32,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value_as(
            serde_json::to_value(payload)?,
            Some(artifact),
            schema.into(),
            schema_version,
        )
        .await
    }

    /// Replace the current primary payload and artifact under another schema when cadence permits.
    /// Finalized artifacts bypass cadence.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are cancelled, oversized, exhausted, rejected by
    /// the host, or cannot be encoded.
    pub async fn replace_with_artifact_as_if_ready<T: Serialize + Sync + ?Sized>(
        &mut self,
        schema: impl Into<String>,
        schema_version: u32,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<Option<u64>, PresentationUpdateError> {
        let schema = schema.into();
        if artifact.finalized {
            return self
                .replace_with_artifact_as(schema, schema_version, payload, artifact)
                .await
                .map(Some);
        }
        if !self.is_ready() {
            if self.cancellation.is_cancelled() {
                return Err(PresentationUpdateError::Cancelled);
            }
            return Ok(None);
        }
        self.replace_with_artifact_as(schema, schema_version, payload, artifact)
            .await
            .map(Some)
    }

    /// Replace the current primary payload and return its revision.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are cancelled, oversized, exhausted, rejected by
    /// the host, or cannot be encoded.
    pub async fn replace<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value(serde_json::to_value(payload)?, None)
            .await
    }

    /// Replace the current primary payload with an artifact revision.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are cancelled, oversized, exhausted, rejected by
    /// the host, or cannot be encoded.
    pub async fn replace_with_artifact<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value(serde_json::to_value(payload)?, Some(artifact))
            .await
    }

    /// Replace the current primary payload only when the cadence permits it.
    ///
    /// Returns `Ok(None)` without serializing when an update is intentionally coalesced.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are cancelled, oversized, exhausted, rejected by
    /// the host, or cannot be encoded.
    pub async fn replace_if_ready<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<Option<u64>, PresentationUpdateError> {
        if !self.is_ready() {
            if self.cancellation.is_cancelled() {
                return Err(PresentationUpdateError::Cancelled);
            }
            return Ok(None);
        }
        self.replace(payload).await.map(Some)
    }

    /// Replace the current primary payload and artifact only when cadence permits it.
    ///
    /// Finalized artifacts bypass cadence so the last complete checkpoint is emitted before the
    /// invocation returns. Returns `Ok(None)` without serializing other coalesced updates.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are cancelled, oversized, exhausted, rejected by
    /// the host, or cannot be encoded.
    pub async fn replace_with_artifact_if_ready<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<Option<u64>, PresentationUpdateError> {
        if artifact.finalized {
            return self
                .replace_with_artifact(payload, artifact)
                .await
                .map(Some);
        }
        if !self.is_ready() {
            if self.cancellation.is_cancelled() {
                return Err(PresentationUpdateError::Cancelled);
            }
            return Ok(None);
        }
        self.replace_with_artifact(payload, artifact)
            .await
            .map(Some)
    }

    /// Return the last successfully emitted revision.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    async fn replace_value(
        &mut self,
        payload: serde_json::Value,
        artifact: Option<bcode_tool::ToolContributionArtifact>,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value_as(payload, artifact, self.schema.clone(), self.schema_version)
            .await
    }

    async fn replace_value_as(
        &mut self,
        payload: serde_json::Value,
        artifact: Option<bcode_tool::ToolContributionArtifact>,
        schema: String,
        schema_version: u32,
    ) -> Result<u64, PresentationUpdateError> {
        if self.cancellation.is_cancelled() {
            return Err(PresentationUpdateError::Cancelled);
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(PresentationUpdateError::RevisionExhausted)?;
        let update = bcode_tool::ToolPresentationUpdate {
            invocation_id: self.invocation_id.clone(),
            producer_id: self.producer_id.clone(),
            generation: self.generation,
            revision,
            identity: bcode_tool::ToolPresentationIdentity::Primary,
            retention: self.retention,
            schema: schema.clone(),
            schema_version,
            artifact,
            payload,
        };
        let event = bcode_tool::TypedToolEvent::Presentation(update).to_event()?;
        let encoded = encoded_len(&event)?;
        if encoded > self.limits.max_encoded_bytes {
            return Err(PresentationUpdateError::TooLarge {
                actual: encoded,
                maximum: self.limits.max_encoded_bytes,
            });
        }
        deliver(&self.events, event)
            .await
            .map_err(PresentationUpdateError::EventRejected)?;
        self.schema = schema;
        self.schema_version = schema_version;
        self.revision = revision;
        self.last_emitted_at = Some(Instant::now());
        Ok(revision)
    }
}

/// Failure returned while publishing transient plugin progress.
#[derive(Debug)]
pub enum TransientProgressError {
    /// The host rejected the event; no progress sequence was committed.
    EventRejected(String),
    /// The invocation was cancelled before publication.
    Cancelled,
    /// The progress scope has already emitted terminal cleanup.
    Finished,
    /// No later monotonic sequence can be represented.
    SequenceExhausted,
    /// Typed payload or envelope serialization failed.
    Encode(serde_json::Error),
    /// The encoded envelope exceeded the host-advertised bound.
    TooLarge { actual: usize, maximum: usize },
}

impl std::fmt::Display for TransientProgressError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventRejected(message) => formatter.write_str(message),
            Self::Cancelled => formatter.write_str("transient progress invocation was cancelled"),
            Self::Finished => formatter.write_str("transient progress scope is already finished"),
            Self::SequenceExhausted => {
                formatter.write_str("transient progress sequence is exhausted")
            }
            Self::Encode(error) => write!(formatter, "transient progress encoding failed: {error}"),
            Self::TooLarge { actual, maximum } => write!(
                formatter,
                "transient progress envelope contains {actual} bytes but maximum is {maximum}"
            ),
        }
    }
}

impl std::error::Error for TransientProgressError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(error) => Some(error),
            Self::EventRejected(_)
            | Self::Cancelled
            | Self::Finished
            | Self::SequenceExhausted
            | Self::TooLarge { .. } => None,
        }
    }
}

impl From<serde_json::Error> for TransientProgressError {
    fn from(error: serde_json::Error) -> Self {
        Self::Encode(error)
    }
}

/// Scoped producer for one replaceable live tool progress contribution.
///
/// The publisher fixes progress placement and transient persistence so plugin authors cannot
/// accidentally make intermediate state durable. Each successful mutation receives the next
/// monotonic sequence number. The host-advertised byte limit is enforced before the payload
/// crosses the plugin ABI; the cadence limit applies only through the `*_if_ready` methods and
/// [`Self::is_ready`]. Call [`Self::finish`] at every terminal boundary; the host also clears
/// remaining transient state when the invocation terminates unexpectedly.
///
/// Give each publisher of an invocation its own contribution ID, also after [`Self::finish`]:
/// one that reuses an ID starts again at the first sequence, and the host silently discards its
/// updates until they pass the last sequence it accepted.
#[derive(Clone)]
pub struct TransientProgressPublisher {
    events: ToolEventSink,
    invocation_id: String,
    contribution_id: String,
    producer_id: String,
    schema: String,
    schema_version: u32,
    sequence: u64,
    finished: bool,
    limits: TransientProgressLimits,
    cancellation: ServiceCancellation,
    last_emitted_at: Option<Instant>,
}

impl std::fmt::Debug for TransientProgressPublisher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TransientProgressPublisher")
            .field("invocation_id", &self.invocation_id)
            .field("contribution_id", &self.contribution_id)
            .field("producer_id", &self.producer_id)
            .field("schema", &self.schema)
            .field("schema_version", &self.schema_version)
            .field("sequence", &self.sequence)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl TransientProgressPublisher {
    /// Create a scoped transient progress publisher.
    #[must_use]
    pub fn new(
        events: ToolEventSink,
        invocation_id: impl Into<String>,
        contribution_id: impl Into<String>,
        producer_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
    ) -> Self {
        Self {
            events,
            invocation_id: invocation_id.into(),
            contribution_id: contribution_id.into(),
            producer_id: producer_id.into(),
            schema: schema.into(),
            schema_version,
            sequence: 0,
            finished: false,
            limits: TransientProgressLimits::default(),
            cancellation: ServiceCancellation::default(),
            last_emitted_at: None,
        }
    }

    /// Create a scoped publisher using host-advertised progress limits.
    #[must_use]
    pub fn with_limits(
        events: ToolEventSink,
        invocation_id: impl Into<String>,
        contribution_id: impl Into<String>,
        producer_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
        limits: TransientProgressLimits,
    ) -> Self {
        Self::with_limits_and_cancellation(
            events,
            invocation_id,
            contribution_id,
            producer_id,
            schema,
            schema_version,
            limits,
            ServiceCancellation::default(),
        )
    }

    /// Create a scoped publisher using host limits and invocation cancellation.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Identity and host policy remain explicit at construction.
    pub fn with_limits_and_cancellation(
        events: ToolEventSink,
        invocation_id: impl Into<String>,
        contribution_id: impl Into<String>,
        producer_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
        limits: TransientProgressLimits,
        cancellation: ServiceCancellation,
    ) -> Self {
        Self {
            events,
            invocation_id: invocation_id.into(),
            contribution_id: contribution_id.into(),
            producer_id: producer_id.into(),
            schema: schema.into(),
            schema_version,
            sequence: 0,
            finished: false,
            limits,
            cancellation,
            last_emitted_at: None,
        }
    }

    /// Return the host-advertised bounds applied by this publisher.
    #[must_use]
    pub const fn limits(&self) -> TransientProgressLimits {
        self.limits
    }

    /// Return whether a non-terminal snapshot can be emitted at the configured cadence.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.finished
            && !self.cancellation.is_cancelled()
            && self.last_emitted_at.is_none_or(|emitted_at| {
                emitted_at.elapsed() >= Duration::from_millis(self.limits.min_interval_ms)
            })
    }

    /// Publish a replacement snapshot and return its sequence.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is cancelled, finished, oversized, exhausted,
    /// rejected by the host, or cannot be encoded.
    pub async fn upsert<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<u64, TransientProgressError> {
        let payload = serde_json::to_value(payload)?;
        self.emit(bcode_tool::ToolContributionOperation::Upsert, payload, None)
            .await
    }

    /// Publish a replacement snapshot carrying one host-readable live artifact reference.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is cancelled, finished, oversized, exhausted,
    /// rejected by the host, or cannot be encoded.
    pub async fn upsert_with_artifact<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<u64, TransientProgressError> {
        let payload = serde_json::to_value(payload)?;
        self.emit(
            bcode_tool::ToolContributionOperation::Upsert,
            payload,
            Some(artifact),
        )
        .await
    }

    /// Append one producer-defined bounded payload batch and return its sequence.
    ///
    /// High-rate append schemas must remain latest-state materializable by the host; this API does
    /// not make append history durable.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is cancelled, finished, oversized, exhausted,
    /// rejected by the host, or cannot be encoded.
    pub async fn append<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<u64, TransientProgressError> {
        let payload = serde_json::to_value(payload)?;
        self.emit(bcode_tool::ToolContributionOperation::Append, payload, None)
            .await
    }

    /// Publish a replacement snapshot only when the configured producer cadence permits it.
    ///
    /// Returns `Ok(None)` when an update is intentionally skipped before serialization.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is cancelled, finished, oversized, exhausted,
    /// rejected by the host, or cannot be encoded.
    pub async fn upsert_if_ready<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<Option<u64>, TransientProgressError> {
        if !self.is_ready() {
            if self.finished {
                return Err(TransientProgressError::Finished);
            }
            if self.cancellation.is_cancelled() {
                return Err(TransientProgressError::Cancelled);
            }
            return Ok(None);
        }
        self.upsert(payload).await.map(Some)
    }

    /// Publish a live artifact snapshot only when the configured producer cadence permits it.
    ///
    /// Finalized artifacts bypass cadence.
    ///
    /// Returns `Ok(None)` when an update is intentionally skipped before serialization.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is cancelled, finished, oversized, exhausted,
    /// rejected by the host, or cannot be encoded.
    pub async fn upsert_with_artifact_if_ready<T: Serialize + Sync + ?Sized>(
        &mut self,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<Option<u64>, TransientProgressError> {
        if artifact.finalized {
            return self.upsert_with_artifact(payload, artifact).await.map(Some);
        }
        if !self.is_ready() {
            if self.finished {
                return Err(TransientProgressError::Finished);
            }
            if self.cancellation.is_cancelled() {
                return Err(TransientProgressError::Cancelled);
            }
            return Ok(None);
        }
        self.upsert_with_artifact(payload, artifact).await.map(Some)
    }

    /// Remove the active progress contribution and return its terminal sequence.
    ///
    /// Repeated calls are idempotent and return the last emitted sequence.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is oversized, exhausted, rejected by the host,
    /// or the removal envelope cannot be encoded.
    pub async fn finish(&mut self) -> Result<u64, TransientProgressError> {
        if self.finished {
            return Ok(self.sequence);
        }
        let sequence = self
            .emit(
                bcode_tool::ToolContributionOperation::Remove,
                serde_json::Value::Null,
                None,
            )
            .await?;
        self.finished = true;
        Ok(sequence)
    }

    /// Return the last successfully emitted sequence.
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    async fn emit(
        &mut self,
        operation: bcode_tool::ToolContributionOperation,
        payload: serde_json::Value,
        artifact: Option<bcode_tool::ToolContributionArtifact>,
    ) -> Result<u64, TransientProgressError> {
        if self.finished {
            return Err(TransientProgressError::Finished);
        }
        if self.cancellation.is_cancelled()
            && operation != bcode_tool::ToolContributionOperation::Remove
        {
            return Err(TransientProgressError::Cancelled);
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or(TransientProgressError::SequenceExhausted)?;
        let event = bcode_tool::ToolContributionEvent {
            invocation_id: self.invocation_id.clone(),
            contribution_id: self.contribution_id.clone(),
            sequence,
            producer_id: self.producer_id.clone(),
            schema: self.schema.clone(),
            schema_version: self.schema_version,
            operation,
            persistence: bcode_tool::ToolContributionPersistence::Transient,
            artifact,
            payload,
        };
        let envelope = bcode_tool::ToolContributionEnvelope::new(
            bcode_tool::ToolContributionPlacement::Progress,
            event,
        );
        let event = bcode_tool::TypedToolEvent::ContributionEnvelope(envelope).to_event()?;
        let encoded = encoded_len(&event)?;
        if encoded > self.limits.max_encoded_bytes {
            return Err(TransientProgressError::TooLarge {
                actual: encoded,
                maximum: self.limits.max_encoded_bytes,
            });
        }
        deliver(&self.events, event)
            .await
            .map_err(TransientProgressError::EventRejected)?;
        self.sequence = sequence;
        self.last_emitted_at = Some(Instant::now());
        Ok(sequence)
    }
}

#[cfg(test)]
mod tests;
