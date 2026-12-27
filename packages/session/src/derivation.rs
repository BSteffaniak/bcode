//! Generic bounded session derivation mechanics.

use crate::{
    ExecutionSessionProvenance, SessionError, SessionManager, db,
    validate_execution_session_provenance,
};
use bcode_session_models::{
    CURRENT_SESSION_EVENT_SCHEMA_VERSION, SESSION_DERIVATION_CONTRACT_VERSION,
    SessionDerivationOperationId, SessionDerivationOperationSnapshot, SessionDerivationPhase,
    SessionDerivationProgress, SessionDerivationRequest, SessionDerivationSourcePolicy,
    SessionDerivationTerminalOutcome, SessionEvent, SessionEventKind, SessionEventProvenance,
    SessionHistoryCursor, SessionHistoryDirection, SessionHistoryQuery, SessionId, SessionSummary,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
#[cfg(test)]
use std::sync::{Mutex as StdMutex, OnceLock};
use tokio::sync::watch;

pub mod prompt_fork;

const DERIVATION_EVENT_PAGE_SIZE: usize = 256;
const STAGING_DIRECTORY: &str = ".derivation-staging";
const OPERATION_DIRECTORY: &str = ".derivation-operations";
const OPERATION_RECEIPT_FILE: &str = "operation.json";

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivationTestCancellationPoint {
    BeforeRead,
    AfterBatchWrite,
    BeforeFinalization,
    BeforePublication,
}

#[cfg(test)]
fn test_cancellation_point() -> &'static StdMutex<
    Option<(
        DerivationTestCancellationPoint,
        SessionDerivationOperationId,
    )>,
> {
    static POINT: OnceLock<
        StdMutex<
            Option<(
                DerivationTestCancellationPoint,
                SessionDerivationOperationId,
            )>,
        >,
    > = OnceLock::new();
    POINT.get_or_init(|| StdMutex::new(None))
}

#[cfg(test)]
pub fn set_derivation_test_cancellation_point(
    point: Option<(
        DerivationTestCancellationPoint,
        SessionDerivationOperationId,
    )>,
) {
    *test_cancellation_point()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = point;
}

#[cfg(test)]
fn trigger_test_cancellation(
    point: DerivationTestCancellationPoint,
    operation_id: SessionDerivationOperationId,
    cancellation: &AtomicBool,
) {
    if *test_cancellation_point()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        == Some((point, operation_id))
    {
        cancellation.store(true, Ordering::Release);
    }
}

/// How a request relates to earlier deliveries of the same operation.
enum OperationClaim {
    /// This call runs the operation. Dropping `running` without an outcome abandons it.
    Started {
        destination_id: SessionId,
        cancellation: Arc<AtomicBool>,
        running: watch::Sender<()>,
    },
    /// Another call is running it.
    Running(watch::Receiver<()>),
    /// It already ended.
    Ended(SessionDerivationTerminalOutcome),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DurableDerivationOperation {
    schema_version: u32,
    request_fingerprint: String,
    request: SessionDerivationRequest,
    destination_id: SessionId,
    snapshot: SessionDerivationOperationSnapshot,
}

impl SessionManager {
    /// Derive a new session from one exact bounded source prefix.
    ///
    /// The destination is built under a non-canonical staging root. It becomes visible only after
    /// all event pages, generic lineage, and the authoritative composer draft validate, the
    /// database closes, and the complete session directory is atomically renamed into its one
    /// canonical path.
    ///
    /// Repeating an operation joins it while it runs. A finished operation returns its recorded
    /// outcome, even a failure, and ignores `provenance`.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid requests, source-generation changes, incompatible source
    /// history, persistence failures, validation failures, or publication conflicts.
    pub async fn derive_execution_session(
        &self,
        request: SessionDerivationRequest,
        provenance: ExecutionSessionProvenance,
    ) -> Result<SessionDerivationTerminalOutcome, SessionError> {
        validate_execution_session_provenance(Some(&provenance))?;
        self.derive_session_with_execution(request, Some(provenance), None)
            .await
    }

    /// Derive a new session from one exact bounded source prefix.
    ///
    /// Repeating an operation joins it while it runs and then, as for a finished operation,
    /// returns its recorded outcome, even a failure.
    ///
    /// # Errors
    ///
    /// Returns an error when derivation validation or persistence fails.
    pub async fn derive_session(
        &self,
        request: SessionDerivationRequest,
    ) -> Result<SessionDerivationTerminalOutcome, SessionError> {
        self.derive_session_with_execution(request, None, None)
            .await
    }

    fn validate_derivation_request(
        &self,
        request: &SessionDerivationRequest,
        execution: Option<&ExecutionSessionProvenance>,
        child: Option<&bcode_session_models::SessionChildCreateRequest>,
    ) -> Result<String, SessionError> {
        request.validate().map_err(|error| {
            self.metrics
                .increment_counter("session.derivation.validation_failed_total");
            SessionError::InvalidDerivationRequest(error.to_string())
        })?;
        if child.is_some() {
            let bytes = serde_json::to_vec(&(request, execution, child))
                .map_err(|error| SessionError::DerivationSerialization(error.to_string()))?;
            Ok(hex::encode(Sha256::digest(bytes)))
        } else {
            derivation_request_fingerprint(request)
        }
    }

    pub(super) async fn derive_session_with_execution(
        &self,
        request: SessionDerivationRequest,
        execution: Option<ExecutionSessionProvenance>,
        child: Option<bcode_session_models::SessionChildCreateRequest>,
    ) -> Result<SessionDerivationTerminalOutcome, SessionError> {
        let fingerprint =
            self.validate_derivation_request(&request, execution.as_ref(), child.as_ref())?;
        let (destination_id, cancellation, _running) = loop {
            match self
                .claim_derivation_operation(&request, &fingerprint, child.as_ref())
                .await?
            {
                OperationClaim::Started {
                    destination_id,
                    cancellation,
                    running,
                } => break (destination_id, cancellation, running),
                // The sender never sends: the channel closes when the running call ends.
                OperationClaim::Running(mut running) => while running.changed().await.is_ok() {},
                OperationClaim::Ended(outcome) => {
                    self.metrics
                        .increment_counter("session.derivation.retry_total");
                    return Ok(outcome);
                }
            }
        };
        self.persist_derivation_operation(request.operation_id)
            .await?;
        self.metrics
            .increment_counter("session.derivation.started_total");
        let derivation_started_at = std::time::Instant::now();
        let result = self
            .derive_session_inner(
                &request,
                destination_id,
                &cancellation,
                execution.as_ref(),
                child.as_ref(),
            )
            .await;
        let outcome = match result {
            Ok(summary) => SessionDerivationTerminalOutcome::Succeeded {
                session: Box::new(summary),
            },
            Err(SessionError::DerivationCancelled(_)) => {
                self.metrics
                    .increment_counter("session.derivation.cancelled_total");
                SessionDerivationTerminalOutcome::Cancelled
            }
            Err(error) => {
                self.metrics
                    .increment_counter("session.derivation.failed_total");
                self.finish_derivation_operation(
                    request.operation_id,
                    SessionDerivationTerminalOutcome::Failed {
                        code: derivation_error_code(&error).to_owned(),
                        message: error.to_string(),
                    },
                )
                .await?;
                return Err(error);
            }
        };
        self.finish_derivation_operation(request.operation_id, outcome.clone())
            .await?;
        self.metrics.record_histogram(
            "session.derivation.duration_ms",
            crate::elapsed_ms(derivation_started_at),
        );
        Ok(outcome)
    }

    /// Decide what one delivery of an operation does, before touching anything it stores.
    ///
    /// The operation map stays locked throughout, so only one delivery can start an operation,
    /// and leftovers are cleaned up only when no call in this process is running it.
    async fn claim_derivation_operation(
        &self,
        request: &SessionDerivationRequest,
        fingerprint: &str,
        child: Option<&bcode_session_models::SessionChildCreateRequest>,
    ) -> Result<OperationClaim, SessionError> {
        let operation_id = request.operation_id;
        let conflict = || SessionError::DerivationOperationConflict(operation_id);
        let root = self
            .session_store_root()
            .ok_or(SessionError::DerivationRequiresPersistentStore)?;
        let mut operations = self.derivation_operations.lock().await;
        if let Some(existing) = operations.get(&operation_id) {
            if existing.request_fingerprint != fingerprint {
                return Err(conflict());
            }
            if let Some(outcome) = &existing.snapshot.outcome {
                return Ok(OperationClaim::Ended(outcome.clone()));
            }
            if existing.running.has_changed().is_ok() {
                return Ok(OperationClaim::Running(existing.running.clone()));
            }
            // The call running it was dropped, for example with its connection.
        }
        let receipt_path = derivation_receipt_path(&root, operation_id);
        if receipt_path.exists() {
            let durable = read_derivation_receipt(&receipt_path)?;
            if durable.request_fingerprint != fingerprint {
                return Err(conflict());
            }
            if let Some(outcome) = durable.snapshot.outcome {
                return Ok(OperationClaim::Ended(outcome));
            }
            cleanup_interrupted_derivation(&root, &durable)?;
        }
        let destination_id = child.map_or_else(SessionId::new, |request| request.child_id);
        let cancellation = Arc::new(AtomicBool::new(false));
        let (running, observed) = watch::channel(());
        operations.insert(
            operation_id,
            crate::DerivationOperationState {
                request_fingerprint: fingerprint.to_owned(),
                request: request.clone(),
                destination_id,
                snapshot: initial_operation_snapshot(request),
                cancellation: Arc::clone(&cancellation),
                running: observed,
            },
        );
        drop(operations);
        Ok(OperationClaim::Started {
            destination_id,
            cancellation,
            running,
        })
    }

    async fn derive_session_inner(
        &self,
        request: &SessionDerivationRequest,
        destination_id: SessionId,
        cancellation: &AtomicBool,
        execution: Option<&ExecutionSessionProvenance>,
        child: Option<&bcode_session_models::SessionChildCreateRequest>,
    ) -> Result<SessionSummary, SessionError> {
        ensure_not_cancelled(request.operation_id, cancellation)?;
        self.update_derivation_progress(
            request.operation_id,
            SessionDerivationPhase::Validating,
            0,
            0,
        )
        .await;
        let source_generation = self
            .current_session_generation(request.source.session_id)
            .await?;
        if request.source_policy == SessionDerivationSourcePolicy::ExactGeneration
            && source_generation != request.source.generation
        {
            return Err(SessionError::DerivationGenerationChanged {
                session_id: request.source.session_id,
                expected: request.source.generation,
                current: source_generation,
            });
        }
        let root = self
            .session_store_root()
            .ok_or(SessionError::DerivationRequiresPersistentStore)?;
        let staging_root = root
            .join(STAGING_DIRECTORY)
            .join(request.operation_id.to_string());
        if staging_root.exists() {
            std::fs::remove_dir_all(&staging_root)?;
        }
        let result = self
            .build_staged_derivation(
                request,
                destination_id,
                &staging_root,
                cancellation,
                execution,
                child,
            )
            .await;
        if result.is_err() {
            let _cleanup = std::fs::remove_dir_all(&staging_root);
        }
        let summary = result?;
        #[cfg(test)]
        trigger_test_cancellation(
            DerivationTestCancellationPoint::BeforePublication,
            request.operation_id,
            cancellation,
        );
        if let Err(error) = ensure_not_cancelled(request.operation_id, cancellation) {
            let _cleanup = fs::remove_dir_all(&staging_root);
            return Err(error);
        }
        if let Err(error) =
            sync_staged_session(&staged_session_paths(&staging_root, destination_id))
        {
            let _cleanup = fs::remove_dir_all(&staging_root);
            return Err(error);
        }
        self.update_derivation_progress(
            request.operation_id,
            SessionDerivationPhase::Publishing,
            0,
            0,
        )
        .await;
        let staged_dir = db::session_dir_path(&staging_root, destination_id);
        let canonical_dir = db::session_dir_path(&root, destination_id);
        if canonical_dir.exists() {
            let _cleanup = std::fs::remove_dir_all(&staging_root);
            return Err(SessionError::DerivationPublicationConflict(destination_id));
        }
        if let Err(error) =
            crate::db_close::require_empty_log(&db::session_db_path(&staging_root, destination_id))
        {
            let _cleanup = fs::remove_dir_all(&staging_root);
            return Err(error.into());
        }
        fs::rename(&staged_dir, &canonical_dir)?;
        bcode_confined_fs::sync_directory_path(&root)?;
        let _cleanup = fs::remove_dir_all(&staging_root);
        self.adopt_derived_session(summary.clone()).await?;
        Ok(summary)
    }

    /// Explicitly clean a bounded number of interrupted nonterminal derivation staging roots.
    ///
    /// Terminal receipts and canonical destination directories are never removed. Missing,
    /// malformed, future-version, or ambiguous receipts fail closed.
    ///
    /// `max_operations` limits the receipts inspected, in name order and including terminal ones.
    /// Any nonterminal operation counts as interrupted, so do not call this while one is running.
    ///
    /// # Errors
    ///
    /// Returns an error when the operation ledger cannot be read safely or cleanup fails.
    pub fn cleanup_interrupted_session_derivations(
        &self,
        max_operations: usize,
    ) -> Result<usize, SessionError> {
        let root = self
            .session_store_root()
            .ok_or(SessionError::DerivationRequiresPersistentStore)?;
        let operation_root = root.join(OPERATION_DIRECTORY);
        if !operation_root.exists() || max_operations == 0 {
            return Ok(0);
        }
        let mut entries = fs::read_dir(&operation_root)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        let mut cleaned = 0;
        for entry in entries.into_iter().take(max_operations) {
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let receipt = entry.path().join(OPERATION_RECEIPT_FILE);
            let operation = read_derivation_receipt(&receipt)?;
            if operation.snapshot.outcome.is_some() {
                continue;
            }
            let canonical = db::session_dir_path(&root, operation.destination_id);
            if canonical.exists() {
                return Err(SessionError::DerivationPublicationConflict(
                    operation.destination_id,
                ));
            }
            let staging = root
                .join(STAGING_DIRECTORY)
                .join(operation.request.operation_id.to_string());
            if staging.exists() {
                fs::remove_dir_all(staging)?;
                self.metrics
                    .increment_counter("session.derivation.cleanup_total");
                cleaned += 1;
            }
        }
        Ok(cleaned)
    }

    /// Return the latest immutable-aware status snapshot for one derivation operation.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::DerivationOperationNotFound`] when the operation is unknown.
    pub async fn session_derivation_status(
        &self,
        operation_id: SessionDerivationOperationId,
    ) -> Result<SessionDerivationOperationSnapshot, SessionError> {
        let live_snapshot = {
            self.derivation_operations
                .lock()
                .await
                .get(&operation_id)
                .map(|state| state.snapshot.clone())
        };
        if let Some(snapshot) = live_snapshot {
            return Ok(snapshot);
        }
        let root = self
            .session_store_root()
            .ok_or(SessionError::DerivationRequiresPersistentStore)?;
        let path = derivation_receipt_path(&root, operation_id);
        if path.exists() {
            return Ok(read_derivation_receipt(&path)?.snapshot);
        }
        Err(SessionError::DerivationOperationNotFound(operation_id))
    }

    /// Request cancellation for a running derivation operation.
    ///
    /// Returns `false` for an unknown or already-terminal operation. Once terminal, operation
    /// state remains immutable.
    pub async fn cancel_session_derivation(
        &self,
        operation_id: SessionDerivationOperationId,
    ) -> bool {
        let operations = self.derivation_operations.lock().await;
        let Some(state) = operations.get(&operation_id) else {
            return false;
        };
        if state.snapshot.outcome.is_some() {
            return false;
        }
        state.cancellation.store(true, Ordering::Release);
        true
    }

    async fn persist_derivation_operation(
        &self,
        operation_id: SessionDerivationOperationId,
    ) -> Result<(), SessionError> {
        let operations = self.derivation_operations.lock().await;
        let state = operations
            .get(&operation_id)
            .ok_or(SessionError::DerivationOperationNotFound(operation_id))?;
        let durable = DurableDerivationOperation {
            schema_version: SESSION_DERIVATION_CONTRACT_VERSION,
            request_fingerprint: state.request_fingerprint.clone(),
            request: state.request.clone(),
            destination_id: state.destination_id,
            snapshot: state.snapshot.clone(),
        };
        let root = self
            .session_store_root()
            .ok_or(SessionError::DerivationRequiresPersistentStore)?;
        write_derivation_receipt(&derivation_receipt_path(&root, operation_id), &durable)
    }

    async fn update_derivation_progress(
        &self,
        operation_id: SessionDerivationOperationId,
        phase: SessionDerivationPhase,
        copied_events: u64,
        copied_bytes: u64,
    ) {
        if let Some(state) = self
            .derivation_operations
            .lock()
            .await
            .get_mut(&operation_id)
            && state.snapshot.outcome.is_none()
        {
            state.snapshot.revision = state.snapshot.revision.saturating_add(1);
            state.snapshot.progress.phase = phase;
            state.snapshot.progress.copied_events = copied_events;
            state.snapshot.progress.copied_bytes = copied_bytes;
        }
        let _persisted = self.persist_derivation_operation(operation_id).await;
    }

    async fn finish_derivation_operation(
        &self,
        operation_id: SessionDerivationOperationId,
        outcome: SessionDerivationTerminalOutcome,
    ) -> Result<(), SessionError> {
        if let Some(state) = self
            .derivation_operations
            .lock()
            .await
            .get_mut(&operation_id)
            && state.snapshot.outcome.is_none()
        {
            state.snapshot.revision = state.snapshot.revision.saturating_add(1);
            state.snapshot.outcome = Some(outcome);
        }
        self.persist_derivation_operation(operation_id).await
    }

    pub(crate) fn execution_derivation_request(
        name: Option<String>,
        provenance: &ExecutionSessionProvenance,
        source: &SessionSummary,
        generation: u64,
    ) -> bcode_session_models::SessionDerivationRequest {
        let operation_id = bcode_session_models::SessionDerivationOperationId::new();
        bcode_session_models::SessionDerivationRequest {
            version: bcode_session_models::SESSION_DERIVATION_CONTRACT_VERSION,
            operation_id,
            idempotency_key: format!(
                "execution:{}:{}:{}:{}:{}",
                provenance.owner,
                provenance.run_id,
                provenance.node_id,
                provenance.activation_id.as_deref().unwrap_or("none"),
                provenance.attempt
            ),
            source: bcode_session_models::SessionDerivationSourceSnapshot {
                version: bcode_session_models::SESSION_DERIVATION_CONTRACT_VERSION,
                session_id: provenance.parent_session_id,
                generation,
                latest_sequence: generation,
                title: Some(source.display_title().to_owned()),
                working_directory: source.working_directory.clone(),
            },
            source_policy: bcode_session_models::SessionDerivationSourcePolicy::ExactGeneration,
            cutoff_sequence: generation,
            destination_working_directory: None,
            destination_name: name,
            initial_draft: None,
            lineage: bcode_session_models::SessionDerivationLineage {
                producer: provenance.owner.clone(),
                operation_kind: "bcode.execution/fixed-generation".to_owned(),
                selected_source_sequence: None,
            },
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn build_staged_derivation(
        &self,
        request: &SessionDerivationRequest,
        destination_id: SessionId,
        staging_root: &Path,
        cancellation: &AtomicBool,
        execution: Option<&ExecutionSessionProvenance>,
        child: Option<&bcode_session_models::SessionChildCreateRequest>,
    ) -> Result<SessionSummary, SessionError> {
        let db = db::SessionDb::initialize_turso_in_root(destination_id, staging_root).await?;
        let created_at_ms = self.next_activity_timestamp_ms();
        let mut destination_sequence = 0_u64;
        let created = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: destination_sequence,
            timestamp_ms: created_at_ms,
            session_id: destination_id,
            provenance: None,
            kind: SessionEventKind::SessionCreated {
                origin: None,
                name: request.destination_name.clone(),
                working_directory: request
                    .destination_working_directory
                    .clone()
                    .unwrap_or_else(|| request.source.working_directory.clone()),
            },
        };
        db.append_event_batch(&[(created, Some(created_at_ms))])
            .await?;
        destination_sequence += 1;
        if let Some(request) = child {
            let event = SessionEvent {
                schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: destination_sequence,
                timestamp_ms: created_at_ms,
                session_id: destination_id,
                provenance: None,
                kind: SessionEventKind::ChildSessionCreated {
                    request: Box::new(request.clone()),
                    spawning: None,
                },
            };
            db.append_event_batch(&[(event, Some(created_at_ms))])
                .await?;
            destination_sequence += 1;
        }
        if let Some(provenance) = execution {
            let execution_event = SessionEvent {
                schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: destination_sequence,
                timestamp_ms: created_at_ms,
                session_id: destination_id,
                provenance: None,
                kind: SessionEventKind::ExecutionSessionCreated {
                    provenance: Box::new(provenance.clone()),
                    visibility: bcode_session_models::SessionVisibility::Background,
                },
            };
            db.append_event_batch(&[(execution_event, Some(created_at_ms))])
                .await?;
            destination_sequence += 1;
        }

        let mut fork = prompt_fork::PromptFork::new(request);
        let mut sequence_map = BTreeMap::new();
        let mut cursor = None;
        let mut copied_events = 0_u64;
        let mut copied_bytes = 0_u64;
        loop {
            #[cfg(test)]
            trigger_test_cancellation(
                DerivationTestCancellationPoint::BeforeRead,
                request.operation_id,
                cancellation,
            );
            ensure_not_cancelled(request.operation_id, cancellation)?;
            let page = self
                .session_history_page(
                    request.source.session_id,
                    SessionHistoryQuery {
                        cursor,
                        limit: DERIVATION_EVENT_PAGE_SIZE,
                        direction: SessionHistoryDirection::Forward,
                    },
                )
                .await?;
            let mut batch = Vec::with_capacity(page.events.len());
            let mut page_bytes = 0_u64;
            let mut reached_cutoff = false;
            for source_event in page.events {
                if source_event.sequence > request.cutoff_sequence {
                    reached_cutoff = true;
                    break;
                }
                cursor = Some(SessionHistoryCursor {
                    sequence: source_event.sequence.saturating_add(1),
                });
                if !is_copyable_derivation_event(&source_event.kind) {
                    continue;
                }
                let kinds = fork.adapt(self, &source_event).await?;
                if kinds.is_empty() {
                    continue;
                }
                let event_bytes = u64::try_from(
                    serde_json::to_vec(&source_event)
                        .map_err(|error| SessionError::DerivationSerialization(error.to_string()))?
                        .len(),
                )
                .unwrap_or(u64::MAX);
                copied_bytes = copied_bytes.saturating_add(event_bytes);
                page_bytes = page_bytes.saturating_add(event_bytes);
                copied_events = copied_events.saturating_add(1);
                for kind in kinds {
                    let kind = rewrite_derived_event_kind(kind, &sequence_map);
                    sequence_map.insert(source_event.sequence, destination_sequence);
                    batch.push((
                        SessionEvent {
                            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                            sequence: destination_sequence,
                            timestamp_ms: source_event.timestamp_ms,
                            session_id: destination_id,
                            provenance: Some(copy_event_provenance(&source_event)),
                            kind,
                        },
                        Some(source_event.timestamp_ms),
                    ));
                    destination_sequence += 1;
                }
            }
            db.append_event_batch(&batch).await?;
            self.metrics
                .increment_counter("session.derivation.batch_total");
            self.metrics
                .increment_counter("session.derivation.page_total");
            self.metrics.add_counter(
                "session.derivation.copied_events_total",
                u64::try_from(batch.len()).unwrap_or(u64::MAX),
            );
            self.metrics
                .add_counter("session.derivation.copied_bytes_total", page_bytes);
            #[cfg(test)]
            trigger_test_cancellation(
                DerivationTestCancellationPoint::AfterBatchWrite,
                request.operation_id,
                cancellation,
            );
            ensure_not_cancelled(request.operation_id, cancellation)?;
            self.update_derivation_progress(
                request.operation_id,
                SessionDerivationPhase::Copying,
                copied_events,
                copied_bytes,
            )
            .await;
            if reached_cutoff || !page.has_more || cursor.is_none() {
                break;
            }
        }
        #[cfg(test)]
        trigger_test_cancellation(
            DerivationTestCancellationPoint::BeforeFinalization,
            request.operation_id,
            cancellation,
        );
        ensure_not_cancelled(request.operation_id, cancellation)?;
        self.update_derivation_progress(
            request.operation_id,
            SessionDerivationPhase::Finalizing,
            copied_events,
            copied_bytes,
        )
        .await;
        let current_generation = self
            .current_session_generation(request.source.session_id)
            .await?;
        if request.source_policy == SessionDerivationSourcePolicy::ExactGeneration
            && current_generation != request.source.generation
        {
            db.close().await?;
            return Err(SessionError::DerivationGenerationChanged {
                session_id: request.source.session_id,
                expected: request.source.generation,
                current: current_generation,
            });
        }
        let derived_at_ms = self.next_activity_timestamp_ms();
        let settled = fork
            .settle(&db, derived_at_ms)
            .await?
            .into_iter()
            .map(|kind| {
                let event = SessionEvent {
                    schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                    sequence: destination_sequence,
                    timestamp_ms: derived_at_ms,
                    session_id: destination_id,
                    provenance: None,
                    kind,
                };
                destination_sequence += 1;
                (event, Some(derived_at_ms))
            })
            .collect::<Vec<_>>();
        db.append_event_batch(&settled).await?;
        let lineage = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: destination_sequence,
            timestamp_ms: derived_at_ms,
            session_id: destination_id,
            provenance: None,
            kind: SessionEventKind::SessionDerived {
                source_session_id: request.source.session_id,
                source_generation: request.source.generation,
                source_cutoff_sequence: request.cutoff_sequence,
                producer: request.lineage.producer.clone(),
                operation_kind: request.lineage.operation_kind.clone(),
                selected_source_sequence: request.lineage.selected_source_sequence,
                derived_at_ms,
            },
        };
        db.append_event_batch(&[(lineage, Some(derived_at_ms))])
            .await?;
        if let Some(draft) = &request.initial_draft {
            db.set_session_composer_draft(draft, derived_at_ms).await?;
        }
        db.validate_write_readiness().await?;
        let state = self.load_db_session_state(destination_id, &db).await?;
        let summary = state.summary();
        // The staged directory is moved next, so every commit must be in the database file.
        db.close_with_empty_log().await?;
        write_staged_manifest(staging_root, &summary)?;
        Ok(summary)
    }

    async fn adopt_derived_session(&self, summary: SessionSummary) -> Result<(), SessionError> {
        let Some(store) = &self.store else {
            return Err(SessionError::DerivationRequiresPersistentStore);
        };
        store.write_session_manifest(summary.clone()).await?;
        store.schedule_catalog_summary(summary.clone()).await;
        // The local handle is dropped when this function returns, releasing the connection without
        // the WAL checkpoint that an explicit close would perform.
        let state = self
            .load_db_session_state(
                summary.id,
                &db::SessionDb::open_existing_turso_in_root(summary.id, &store.root_path()).await?,
            )
            .await?;
        let handle = crate::actor::SessionHandle::new(state, Some(store.clone()), None)
            .with_activity_notifications(self.activity_tx.clone());
        self.inner.lock().await.sessions.insert(summary.id, handle);
        Ok(())
    }
}

fn staged_session_paths(staging_root: &Path, destination_id: SessionId) -> Vec<PathBuf> {
    let directory = db::session_dir_path(staging_root, destination_id);
    vec![
        directory.join("session.db"),
        directory.join("manifest.json"),
    ]
}

fn sync_staged_session(paths: &[PathBuf]) -> Result<(), SessionError> {
    for path in paths {
        File::open(path)?.sync_all()?;
    }
    if let Some(directory) = paths.first().and_then(|path| path.parent()) {
        bcode_confined_fs::sync_directory_path(directory)?;
    }
    Ok(())
}

fn derivation_receipt_path(root: &Path, operation_id: SessionDerivationOperationId) -> PathBuf {
    root.join(OPERATION_DIRECTORY)
        .join(operation_id.to_string())
        .join(OPERATION_RECEIPT_FILE)
}

fn write_derivation_receipt(
    path: &Path,
    operation: &DurableDerivationOperation,
) -> Result<(), SessionError> {
    let parent = path.parent().ok_or_else(|| {
        SessionError::DerivationIo(std::io::Error::other("derivation receipt has no parent"))
    })?;
    fs::create_dir_all(parent)?;
    let temp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(operation)
        .map_err(|error| SessionError::DerivationSerialization(error.to_string()))?;
    let mut file = File::create(&temp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    bcode_confined_fs::sync_directory_path(parent)?;
    Ok(())
}

fn read_derivation_receipt(path: &Path) -> Result<DurableDerivationOperation, SessionError> {
    let bytes = fs::read(path)?;
    let operation: DurableDerivationOperation = serde_json::from_slice(&bytes)
        .map_err(|error| SessionError::DerivationSerialization(error.to_string()))?;
    if operation.schema_version != SESSION_DERIVATION_CONTRACT_VERSION {
        return Err(SessionError::InvalidDerivationRequest(format!(
            "unsupported durable derivation operation version {}",
            operation.schema_version
        )));
    }
    Ok(operation)
}

fn cleanup_interrupted_derivation(
    root: &Path,
    operation: &DurableDerivationOperation,
) -> Result<(), SessionError> {
    let staging = root
        .join(STAGING_DIRECTORY)
        .join(operation.request.operation_id.to_string());
    if staging.exists() {
        fs::remove_dir_all(staging)?;
    }
    let canonical = db::session_dir_path(root, operation.destination_id);
    if canonical.exists() {
        return Err(SessionError::DerivationPublicationConflict(
            operation.destination_id,
        ));
    }
    fs::remove_file(derivation_receipt_path(
        root,
        operation.request.operation_id,
    ))?;
    Ok(())
}

fn derivation_request_fingerprint(
    request: &SessionDerivationRequest,
) -> Result<String, SessionError> {
    let encoded = serde_json::to_vec(request)
        .map_err(|error| SessionError::DerivationSerialization(error.to_string()))?;
    Ok(hex::encode(Sha256::digest(encoded)))
}

const fn initial_operation_snapshot(
    request: &SessionDerivationRequest,
) -> SessionDerivationOperationSnapshot {
    SessionDerivationOperationSnapshot {
        version: SESSION_DERIVATION_CONTRACT_VERSION,
        operation_id: request.operation_id,
        revision: 0,
        progress: SessionDerivationProgress {
            phase: SessionDerivationPhase::Validating,
            copied_events: 0,
            copied_bytes: 0,
            source_cutoff_sequence: request.cutoff_sequence,
        },
        outcome: None,
    }
}

fn ensure_not_cancelled(
    operation_id: SessionDerivationOperationId,
    cancellation: &AtomicBool,
) -> Result<(), SessionError> {
    if cancellation.load(Ordering::Acquire) {
        Err(SessionError::DerivationCancelled(operation_id))
    } else {
        Ok(())
    }
}

const fn derivation_error_code(error: &SessionError) -> &'static str {
    match error {
        SessionError::DerivationCancelled(_) => "cancelled",
        SessionError::DerivationGenerationChanged { .. } => "source_generation_changed",
        SessionError::InvalidDerivationRequest(_) => "invalid_request",
        SessionError::DerivationPublicationConflict(_) => "publication_conflict",
        _ => "derivation_failed",
    }
}

pub fn write_staged_manifest(root: &Path, summary: &SessionSummary) -> Result<(), SessionError> {
    let store = crate::store::SessionStore::new(root.to_path_buf());
    store.write_session_manifest(summary)?;
    Ok(())
}

pub fn rewrite_derived_event_kind(
    kind: SessionEventKind,
    sequence_map: &BTreeMap<u64, u64>,
) -> SessionEventKind {
    match kind {
        SessionEventKind::ContextCompacted {
            summary,
            compacted_through_sequence,
        } => SessionEventKind::ContextCompacted {
            summary,
            compacted_through_sequence: derived_boundary(compacted_through_sequence, sequence_map),
        },
        SessionEventKind::ProviderContextCompacted {
            snapshot,
            compacted_through_sequence,
        } => SessionEventKind::ProviderContextCompacted {
            snapshot,
            compacted_through_sequence: derived_boundary(compacted_through_sequence, sequence_map),
        },
        SessionEventKind::SubmissionRecoveryAuthorized {
            submission_id,
            expected_accepted_sequence,
            operation_id,
            descriptor,
        } => SessionEventKind::SubmissionRecoveryAuthorized {
            submission_id,
            expected_accepted_sequence: derived_boundary(expected_accepted_sequence, sequence_map),
            operation_id,
            descriptor,
        },
        SessionEventKind::SubmissionPendingCancelled {
            submission_id,
            expected_accepted_sequence,
            operation_id,
        } => SessionEventKind::SubmissionPendingCancelled {
            submission_id,
            expected_accepted_sequence: derived_boundary(expected_accepted_sequence, sequence_map),
            operation_id,
        },
        other => other,
    }
}

/// The destination sequence of `source`, or of the last copied event before it.
fn derived_boundary(source: u64, sequence_map: &BTreeMap<u64, u64>) -> u64 {
    sequence_map
        .range(..=source)
        .next_back()
        .map_or(source, |(_, destination)| *destination)
}

fn copy_event_provenance(event: &SessionEvent) -> SessionEventProvenance {
    SessionEventProvenance {
        source_event_id: Some(event.sequence.to_string()),
        source_timestamp_ms: Some(event.timestamp_ms),
        source_locator: Some(format!(
            "bcode://session/{}/event/{}",
            event.session_id, event.sequence
        )),
    }
}

const fn is_copyable_derivation_event(kind: &SessionEventKind) -> bool {
    !matches!(
        kind,
        SessionEventKind::SessionCreated { .. }
            | SessionEventKind::ClientAttached { .. }
            | SessionEventKind::ClientDetached { .. }
            | SessionEventKind::SessionDerived { .. }
            | SessionEventKind::SessionChildrenReconciled { .. }
            | SessionEventKind::SessionChildLinked { .. }
            | SessionEventKind::SessionChildPublished { .. }
            | SessionEventKind::ChildSessionCreated { .. }
            | SessionEventKind::ExecutionSessionCreated { .. }
    )
}
