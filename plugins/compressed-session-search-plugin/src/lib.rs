#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Provider-owned compressed deep search for normalized shell and tool output and, unless the
//! `index_milestones` setting is off, session milestones.
//!
//! The provider accepts only portable projected records. It never opens canonical session storage.
//!
//! Purge and rebuild delete the whole `storage_root` directory. This includes files the provider did
//! not write.

mod cursor;
#[cfg(feature = "testing")]
pub mod testing;

use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::{ServiceCancellation, prelude::*};
use bcode_session_models::SessionId;
use bcode_session_search::contract::v1::SessionSearch;
use bcode_session_search::{
    ApplyBatchOutcome, ApplySearchRecordsRequest, ApplySearchRecordsResponse,
    BatchDeliveryClassification, CURRENT_NORMALIZATION_VERSION, CURRENT_SEARCH_POLICY_VERSION,
    CURRENT_SEARCH_RECORD_VERSION, ProviderSearchOutcome, PurgeSessionSearchRequest,
    RebuildSessionSearchRequest, RebuildSessionSearchResponse, RemoveSessionSearchRequest,
    SearchContentKind, SearchExecutionKind, SearchFeature, SearchField, SearchOmission,
    SearchOmissionReason, SearchProgress, SearchProviderState, SessionSearchCapabilities,
    SessionSearchCoverage, SessionSearchHit, SessionSearchQuery, SessionSearchRecord,
    SessionSearchRequest, SessionSearchResponse, SessionSearchSort, SessionSearchStatus,
    TextMatchMode, classify_batch_delivery, contract,
};
use bmux_plugin_sdk::OperationId;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use cursor::{NextRecord, ScanPosition, sorts_by_session};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const PLUGIN_ID: &str = "bcode.compressed-session-search";
const FORMAT_VERSION: u16 = 1;
const DEFAULT_QUOTA_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const DEFAULT_SESSION_QUOTA_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 256 * 1024;
const MAX_CHUNK_RECORDS: usize = 64;
/// Chunks that one step reads at most. The step then returns a cursor for the next one.
const MAX_SCAN_CHUNKS: usize = 128;
const MAX_HITS: usize = 200;
const MAX_PREVIEW_BYTES: usize = 4 * 1024;
const MAX_DECOMPRESSION_RATIO: usize = 1_024;
const MAX_CONCURRENT_SCANS: usize = 2;
const PURGE_CONFIRMATION: &str = "purge-bcode.compressed-session-search";
const REBUILD_CONFIRMATION: &str = "rebuild-bcode.compressed-session-search";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProviderConfig {
    storage_root: Option<PathBuf>,
    quota_bytes: u64,
    session_quota_bytes: u64,
    cache_bytes: usize,
    compression_level: i32,
    index_milestones: bool,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            storage_root: None,
            quota_bytes: DEFAULT_QUOTA_BYTES,
            session_quota_bytes: DEFAULT_SESSION_QUOTA_BYTES,
            cache_bytes: DEFAULT_CACHE_BYTES,
            compression_level: 3,
            index_milestones: true,
        }
    }
}

impl ProviderConfig {
    fn allowed_content(&self) -> BTreeSet<SearchContentKind> {
        let mut content = large_content_kinds();
        if self.index_milestones {
            content.insert(SearchContentKind::Milestone);
        }
        content
    }

    fn validate(&self) -> Result<(), ProviderError> {
        if self.quota_bytes == 0 || self.session_quota_bytes == 0 {
            return Err(ProviderError::new(
                "invalid_configuration",
                "quotas must be non-zero",
            ));
        }
        if self.cache_bytes < MAX_CHUNK_BYTES || self.cache_bytes > DEFAULT_CACHE_BYTES {
            return Err(ProviderError::new(
                "invalid_configuration",
                "cache_bytes must be between 256 KiB and 64 MiB",
            ));
        }
        if !(-7..=22).contains(&self.compression_level) {
            return Err(ProviderError::new(
                "invalid_configuration",
                "compression_level must be between -7 and 22",
            ));
        }
        if let Some(root) = &self.storage_root {
            validate_root(root)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    format_version: u16,
    /// Identity of this index, which cursors name. Empty in manifests of earlier releases.
    #[serde(default)]
    index_id: String,
    record_schema_version: u16,
    normalization_version: u16,
    policy_version: u16,
    quota_bytes: u64,
    session_quota_bytes: u64,
    #[serde(default)]
    content_kinds: BTreeSet<SearchContentKind>,
    next_chunk_id: u64,
    chunks: Vec<ChunkMetadata>,
    sessions: BTreeMap<SessionId, SessionState>,
    batch_digests: BTreeMap<String, String>,
}

impl Manifest {
    fn empty(config: &ProviderConfig) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            index_id: new_index_id(),
            record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
            quota_bytes: config.quota_bytes,
            session_quota_bytes: config.session_quota_bytes,
            content_kinds: config.allowed_content(),
            next_chunk_id: 0,
            chunks: Vec::new(),
            sessions: BTreeMap::new(),
            batch_digests: BTreeMap::new(),
        }
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), ProviderError> {
        if self.format_version != FORMAT_VERSION
            || self.record_schema_version != CURRENT_SEARCH_RECORD_VERSION
            || self.normalization_version != CURRENT_NORMALIZATION_VERSION
            || self.policy_version != CURRENT_SEARCH_POLICY_VERSION
        {
            return Err(ProviderError::new(
                "incompatible_index",
                "unsupported retained format",
            ));
        }
        if self.content_kinds != config.allowed_content() {
            return Err(ProviderError::new(
                "incompatible_index",
                "configured content policy differs from retained state; rebuild is required",
            ));
        }
        if self.quota_bytes != config.quota_bytes
            || self.session_quota_bytes != config.session_quota_bytes
        {
            return Err(ProviderError::new(
                "incompatible_index",
                "configured quotas differ from retained state; rebuild is required",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionState {
    generation_fingerprint: String,
    canonical_tail_sequence: Option<u64>,
    indexed_through_sequence: u64,
    indexed_text_bytes: u64,
    record_count: u64,
    truncated_records: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChunkMetadata {
    id: u64,
    file_name: String,
    session_id: SessionId,
    generation_fingerprint: String,
    first_sequence: u64,
    last_sequence: u64,
    record_count: u32,
    normalized_bytes: u64,
    compressed_bytes: u64,
    normalized_sha256: String,
    compressed_sha256: String,
    content_kinds: BTreeSet<SearchContentKind>,
}

struct ProviderState {
    root: PathBuf,
    manifest: Manifest,
    cache: Arc<Mutex<ChunkCache>>,
    chunks_by_content: BTreeMap<(SearchContentKind, Option<SessionId>), BTreeSet<usize>>,
}

/// The chunks that one step may read, and where it starts.
#[derive(Clone)]
struct ScanSnapshot {
    root: PathBuf,
    index_id: String,
    position: ScanPosition,
    /// The next chunks in reading order: at most one step, and the first chunk after it.
    chunks: Vec<ScanChunk>,
    /// All chunks that are left to read, including those beyond this step.
    remaining_chunks: u64,
    /// Whether a session in scope has events that its records do not cover yet.
    behind: bool,
    cache: Arc<Mutex<ChunkCache>>,
}

/// One chunk to read, with the bounds of the pass that reads it.
#[derive(Clone)]
struct ScanChunk {
    floor: u64,
    high: u64,
    metadata: ChunkMetadata,
}

impl ScanSnapshot {
    /// The position in front of record `record` of `chunk`.
    const fn position_at(&self, chunk: &ScanChunk, record: usize) -> ScanPosition {
        ScanPosition {
            floor: chunk.floor,
            high: chunk.high,
            next: Some(NextRecord {
                session_id: chunk.metadata.session_id,
                chunk_id: chunk.metadata.id,
                record,
            }),
            counts: self.position.counts,
        }
    }
}

impl ProviderState {
    fn index_chunks(&mut self, start: usize) {
        for (index, chunk) in self.manifest.chunks.iter().enumerate().skip(start) {
            for kind in &chunk.content_kinds {
                for session in [None, Some(chunk.session_id)] {
                    self.chunks_by_content
                        .entry((*kind, session))
                        .or_default()
                        .insert(index);
                }
            }
        }
    }

    /// Select what the next step of `request` reads.
    ///
    /// # Errors
    ///
    /// Returns `invalid_cursor` when the request's cursor does not fit the search or the index.
    fn scan_snapshot_for(
        &self,
        request: &SessionSearchRequest,
    ) -> Result<ScanSnapshot, ProviderError> {
        let next_chunk_id = self.manifest.next_chunk_id;
        let position = request.cursor.as_ref().map_or_else(
            || Ok(ScanPosition::start(next_chunk_id)),
            |cursor| {
                ScanPosition::from_cursor(cursor, &self.manifest.index_id, next_chunk_id, request)
            },
        )?;
        let mut candidates = BTreeSet::<usize>::new();
        for kind in requested_content(&request.filters.content_kinds, &self.manifest.content_kinds)
        {
            if request.filters.session_ids.is_empty() {
                candidates.extend(
                    self.chunks_by_content
                        .get(&(kind, None))
                        .into_iter()
                        .flatten(),
                );
            } else {
                for session_id in &request.filters.session_ids {
                    let chunks = self.chunks_by_content.get(&(kind, Some(*session_id)));
                    candidates.extend(chunks.into_iter().flatten());
                }
            }
        }
        // The current pass first, then the chunks that were added since it began.
        let added = ScanPosition {
            floor: position.high,
            ..ScanPosition::start(next_chunk_id)
        };
        let mut chunks = Vec::new();
        let mut remaining_chunks = 0;
        for pass in [&position, &added] {
            let mut selected = candidates
                .iter()
                .map(|index| &self.manifest.chunks[*index])
                .filter(|chunk: &&ChunkMetadata| {
                    pass.reads(request.sort, chunk.session_id, chunk.id)
                })
                .collect::<Vec<_>>();
            if sorts_by_session(request.sort) {
                selected.sort_unstable_by_key(|chunk| (chunk.session_id, chunk.id));
            } else {
                selected.sort_unstable_by_key(|chunk| std::cmp::Reverse(chunk.id));
            }
            remaining_chunks += selected.len() as u64;
            chunks.extend(
                selected
                    .into_iter()
                    .take(MAX_SCAN_CHUNKS + 1 - chunks.len())
                    .map(|metadata| ScanChunk {
                        floor: pass.floor,
                        high: pass.high,
                        metadata: metadata.clone(),
                    }),
            );
        }
        let behind = self.manifest.sessions.iter().any(|(session_id, session)| {
            (request.filters.session_ids.is_empty()
                || request.filters.session_ids.contains(session_id))
                && session
                    .canonical_tail_sequence
                    .is_some_and(|tail| tail > session.indexed_through_sequence)
        });
        Ok(ScanSnapshot {
            root: self.root.clone(),
            index_id: self.manifest.index_id.clone(),
            position,
            chunks,
            remaining_chunks,
            behind,
            cache: Arc::clone(&self.cache),
        })
    }
}

#[derive(Default)]
struct ChunkCache {
    entries: BTreeMap<u64, Arc<Vec<SessionSearchRecord>>>,
    order: Vec<u64>,
    bytes: usize,
    limit: usize,
}

impl ChunkCache {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    fn get(&self, id: u64) -> Option<Arc<Vec<SessionSearchRecord>>> {
        self.entries.get(&id).cloned()
    }

    fn insert(&mut self, id: u64, records: Arc<Vec<SessionSearchRecord>>, bytes: usize) {
        while self.bytes.saturating_add(bytes) > self.limit && !self.order.is_empty() {
            let oldest = self.order.remove(0);
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self
                    .bytes
                    .saturating_sub(serialized_records_bytes(&removed));
            }
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.order.push(id);
        self.entries.insert(id, records);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

#[derive(Default)]
struct ScanLimiter {
    active: Mutex<usize>,
    wakeup: std::sync::Condvar,
}

struct ScanPermit<'a> {
    limiter: &'a ScanLimiter,
}

impl ScanLimiter {
    fn acquire(
        &self,
        cancellation: &ServiceCancellation,
        deadline: Option<Duration>,
    ) -> Result<ScanPermit<'_>, ProviderSearchOutcome> {
        let started = Instant::now();
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if cancellation.is_cancelled() {
                return Err(ProviderSearchOutcome::Cancelled);
            }
            if deadline.is_some_and(|limit| started.elapsed() >= limit) {
                return Err(ProviderSearchOutcome::TimedOut);
            }
            if *active < MAX_CONCURRENT_SCANS {
                *active += 1;
                return Ok(ScanPermit { limiter: self });
            }
            let remaining = deadline
                .map_or(Duration::from_millis(25), |limit| {
                    limit.saturating_sub(started.elapsed())
                })
                .min(Duration::from_millis(25));
            let (next, _) = self
                .wakeup
                .wait_timeout(active, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active = next;
        }
    }
}

impl Drop for ScanPermit<'_> {
    fn drop(&mut self) {
        let mut active = self
            .limiter
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = active.saturating_sub(1);
        drop(active);
        self.limiter.wakeup.notify_one();
    }
}

#[derive(Default)]
struct CompressedSearch {
    lifecycle: RwLock<()>,
    state: Mutex<Option<ProviderState>>,
    scans: ScanLimiter,
}

/// The provider: its index work reads and writes files, so it runs on its own runtime.
#[derive(Default)]
pub struct CompressedSessionSearchPlugin {
    provider: Arc<CompressedSearch>,
    runtime: RetainedRuntime,
}

impl Plugin for CompressedSessionSearchPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn SessionSearch>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))?;
        self.provider.close()
    }
}

impl CompressedSessionSearchPlugin {
    /// Run `work` with the call's validated settings.
    async fn run<T: Send + 'static>(
        &self,
        cx: &Call,
        operation: OperationId,
        work: impl FnOnce(&CompressedSearch, &ProviderConfig, &ServiceCancellation) -> author::Result<T>
        + Send
        + 'static,
    ) -> author::Result<T> {
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            PLUGIN_ID,
            contract::INTERFACE_ID_STR,
            operation.as_str(),
            ServiceEventEmitter::default(),
        )?;
        let config = provider_config(&context)?;
        let provider = Arc::clone(&self.provider);
        self.runtime
            .run_blocking(move || work(&provider, &config, &context.cancellation))
            .await
            .map_err(|_| author::Error::service("unavailable", "session search unavailable"))?
    }
}

/// The settings of one call; the host's managed state root stores an index configured nowhere.
fn provider_config(context: &NativeServiceContext) -> author::Result<ProviderConfig> {
    let mut config = context
        .config_or_default::<ProviderConfig>()
        .map_err(|error| author::Error::service("invalid_configuration", error.to_string()))?;
    if config.storage_root.is_none() {
        config.storage_root.clone_from(&context.config.state_root);
    }
    config.validate()?;
    Ok(config)
}

impl SessionSearch for CompressedSessionSearchPlugin {
    async fn capabilities(&self, cx: &Call) -> author::Result<contract::SessionSearchCapabilities> {
        self.run(cx, contract::OP_CAPABILITIES, |_, config, _| {
            Ok(capabilities(config).into())
        })
        .await
    }

    async fn status(&self, cx: &Call) -> author::Result<contract::SessionSearchStatus> {
        self.run(cx, contract::OP_STATUS, |provider, config, _| {
            Ok(provider.status(config).into())
        })
        .await
    }

    async fn search(
        &self,
        cx: &Call,
        request: contract::SessionSearchRequest,
    ) -> author::Result<contract::SessionSearchResponse> {
        self.run(cx, contract::OP_SEARCH, |provider, config, cancellation| {
            let request = SessionSearchRequest::try_from(request)
                .map_err(|error| author::Error::service("invalid_request", error.to_string()))?;
            provider
                .search(config, &request, cancellation)
                .map(Into::into)
        })
        .await
    }

    async fn apply_batch(
        &self,
        cx: &Call,
        request: contract::ApplySearchRecordsRequest,
    ) -> author::Result<contract::ApplySearchRecordsResponse> {
        self.run(
            cx,
            contract::OP_APPLY_BATCH,
            |provider, config, cancellation| {
                provider
                    .apply_batch(config, &request.into(), cancellation)
                    .map(Into::into)
            },
        )
        .await
    }

    async fn remove_session(
        &self,
        cx: &Call,
        request: contract::RemoveSessionSearchRequest,
    ) -> author::Result<()> {
        self.run(cx, contract::OP_REMOVE_SESSION, |provider, config, _| {
            provider.remove_session(config, &request.into())
        })
        .await
    }

    async fn purge(
        &self,
        cx: &Call,
        request: contract::PurgeSessionSearchRequest,
    ) -> author::Result<()> {
        self.run(cx, contract::OP_PURGE, |provider, config, _| {
            provider.purge(config, &request.into())
        })
        .await
    }

    async fn rebuild(
        &self,
        cx: &Call,
        request: contract::RebuildSessionSearchRequest,
    ) -> author::Result<contract::RebuildSessionSearchResponse> {
        self.run(cx, contract::OP_REBUILD, |provider, config, _| {
            provider.rebuild(config, &request.into()).map(Into::into)
        })
        .await
    }
}

impl From<ProviderError> for author::Error {
    fn from(error: ProviderError) -> Self {
        Self::service(error.code, bounded_message(&error.message))
    }
}

impl CompressedSearch {
    /// Release the open index; what is stored stays.
    fn close(&self) -> author::Result<()> {
        let _lifecycle = self
            .lifecycle
            .write()
            .map_err(|_| author::Error::failed("search lifecycle lock unavailable"))?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| author::Error::failed("search state lock unavailable"))?;
        // Release only this instance's derived cache; retained chunks and checkpoints
        // remain unchanged across activation and packaging changes.
        *state = None;
        drop(state);
        Ok(())
    }

    /// The provider state mutex intentionally remains held while `operation` runs so manifest,
    /// chunks, and checkpoints mutate as one in-process critical section. Scans run outside it and
    /// fill the shared chunk cache under the cache's own lock.
    #[allow(clippy::significant_drop_tightening)]
    fn with_state<T>(
        &self,
        config: &ProviderConfig,
        operation: impl FnOnce(&mut ProviderState) -> Result<T, ProviderError>,
    ) -> Result<T, ProviderError> {
        let root = config.storage_root.as_ref().ok_or_else(|| {
            ProviderError::new("provider_disabled", "storage_root is not configured")
        })?;
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.as_ref().is_none_or(|state| state.root != *root) {
            *guard = Some(open_state(root, config)?);
        }
        let state = guard.as_mut().expect("state initialized");
        state.manifest.validate(config)?;
        operation(state)
    }

    fn status(&self, config: &ProviderConfig) -> SessionSearchStatus {
        let mut status = SessionSearchStatus {
            provider_id: PLUGIN_ID.to_owned(),
            state: SearchProviderState::Disabled,
            record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
            index_bytes: 0,
            quota_bytes: config.quota_bytes,
            document_count: 0,
            pending_sessions: 0,
            coverage: Vec::new(),
            degraded_reason: None,
        };
        if config.storage_root.is_none() {
            return status;
        }
        match self.with_state(config, |state| {
            let index_bytes = state
                .manifest
                .chunks
                .iter()
                .map(|chunk| chunk.compressed_bytes)
                .sum();
            let coverage = state
                .manifest
                .sessions
                .iter()
                .map(|(session_id, session)| SessionSearchCoverage {
                    generation: bcode_session_search::SearchCanonicalGeneration {
                        session_id: *session_id,
                        fingerprint: session.generation_fingerprint.clone(),
                        last_sequence: session.canonical_tail_sequence,
                    },
                    content_kinds: config.allowed_content(),
                    indexed_through_sequence: Some(session.indexed_through_sequence),
                    complete: session.canonical_tail_sequence
                        == Some(session.indexed_through_sequence),
                    indexed_text_bytes: session.indexed_text_bytes,
                    skipped_records: 0,
                    truncated_records: session.truncated_records,
                    exclusions: Vec::new(),
                })
                .collect::<Vec<_>>();
            Ok((
                index_bytes,
                coverage,
                state
                    .manifest
                    .chunks
                    .iter()
                    .map(|c| u64::from(c.record_count))
                    .sum(),
            ))
        }) {
            Ok((index_bytes, coverage, documents)) => {
                status.state = SearchProviderState::Ready;
                status.index_bytes = index_bytes;
                status.coverage = coverage;
                status.document_count = documents;
            }
            Err(error) => {
                status.state = if error.code == "corrupt_index" {
                    SearchProviderState::Corrupt
                } else {
                    SearchProviderState::Degraded
                };
                status.degraded_reason = Some(bounded_message(&error.message));
            }
        }
        status
    }

    fn apply_batch(
        &self,
        config: &ProviderConfig,
        request: &ApplySearchRecordsRequest,
        cancellation: &ServiceCancellation,
    ) -> author::Result<ApplySearchRecordsResponse> {
        if request.provider_id != PLUGIN_ID {
            return Err(author::Error::service(
                "invalid_request",
                "provider identity mismatch",
            ));
        }
        if let Err(error) = request.validate() {
            return Err(author::Error::service("invalid_request", error.to_string()));
        }
        if request
            .records
            .iter()
            .any(|record| !config.allowed_content().contains(&record.content_kind))
        {
            return Err(author::Error::service(
                "unsupported_content",
                "provider accepts only shell_output and tool_output",
            ));
        }
        let _lifecycle = self
            .lifecycle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(self.with_state(config, |state| {
            apply_batch(state, config, request, cancellation)
        })?)
    }

    fn search(
        &self,
        config: &ProviderConfig,
        request: &SessionSearchRequest,
        cancellation: &ServiceCancellation,
    ) -> author::Result<SessionSearchResponse> {
        if let Err(error) = request.validate() {
            return Err(author::Error::service("invalid_request", error.to_string()));
        }
        if !matches!(
            request.sort,
            SessionSearchSort::ProviderRelevance | SessionSearchSort::SessionThenSequence
        ) {
            return Err(author::Error::service(
                "unsupported_query",
                "requested sort is not supported",
            ));
        }
        if !request.filters.roles.is_empty() || !request.filters.inspection_categories.is_empty() {
            return Err(author::Error::service(
                "unsupported_query",
                "compressed provider does not support role or inspection-category filters",
            ));
        }
        let matcher = CompiledQuery::compile(&request.query)?;
        let started = Instant::now();
        let lifecycle = self
            .lifecycle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.with_state(config, |state| state.scan_snapshot_for(request))?;
        drop(lifecycle);
        let content = requested_content(&request.filters.content_kinds, &config.allowed_content());
        let _permit = match self
            .scans
            .acquire(cancellation, request.deadline_ms.map(Duration::from_millis))
        {
            Ok(permit) => permit,
            Err(outcome) => {
                let message = match outcome {
                    ProviderSearchOutcome::Cancelled => "scan cancelled while waiting for capacity",
                    ProviderSearchOutcome::TimedOut => {
                        "scan deadline reached while waiting for capacity"
                    }
                    _ => "scan capacity unavailable",
                };
                return Ok(ScanStep::new(&snapshot).stopped(
                    request,
                    &content,
                    outcome,
                    &snapshot.position,
                    message,
                ));
            }
        };
        Ok(scan(
            &snapshot,
            request,
            &content,
            &matcher,
            cancellation,
            started,
            |chunk| {
                // A session that was removed during the scan takes its chunks along. That is no damage.
                self.with_state(config, |state| {
                    Ok(state
                        .manifest
                        .chunks
                        .iter()
                        .any(|indexed| indexed.id == chunk.id))
                })
                .unwrap_or(true)
            },
        ))
    }

    fn remove_session(
        &self,
        config: &ProviderConfig,
        request: &RemoveSessionSearchRequest,
    ) -> author::Result<()> {
        let _lifecycle = self
            .lifecycle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.with_state(config, |state| {
            if let Some(expected) = &request.expected_generation_fingerprint
                && state
                    .manifest
                    .sessions
                    .get(&request.session_id)
                    .is_some_and(|session| &session.generation_fingerprint != expected)
            {
                return Err(ProviderError::new(
                    "stale_generation",
                    "session generation mismatch",
                ));
            }
            let removed = state
                .manifest
                .chunks
                .iter()
                .filter(|chunk| chunk.session_id == request.session_id)
                .cloned()
                .collect::<Vec<_>>();
            state
                .manifest
                .chunks
                .retain(|chunk| chunk.session_id != request.session_id);
            state.manifest.sessions.remove(&request.session_id);
            publish_manifest(&state.root, &state.manifest)?;
            state.chunks_by_content.clear();
            state.index_chunks(0);
            for chunk in removed {
                let _ = fs::remove_file(state.root.join("chunks").join(chunk.file_name));
            }
            state
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            Ok(())
        })?;
        Ok(())
    }

    fn purge(
        &self,
        config: &ProviderConfig,
        request: &PurgeSessionSearchRequest,
    ) -> author::Result<()> {
        if request.provider_id != PLUGIN_ID || request.confirmation != PURGE_CONFIRMATION {
            return Err(author::Error::service(
                "confirmation_required",
                PURGE_CONFIRMATION,
            ));
        }
        let _lifecycle = self
            .lifecycle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(root) = &config.storage_root else {
            return Err(author::Error::service(
                "provider_disabled",
                "storage_root is not configured",
            ));
        };
        validate_root(root)?;
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
        drop(guard);
        match fs::remove_dir_all(root) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(ProviderError::io(&error).into()),
        }
    }

    fn rebuild(
        &self,
        config: &ProviderConfig,
        request: &RebuildSessionSearchRequest,
    ) -> author::Result<RebuildSessionSearchResponse> {
        if request.provider_id != PLUGIN_ID || request.confirmation != REBUILD_CONFIRMATION {
            return Err(author::Error::service(
                "confirmation_required",
                REBUILD_CONFIRMATION,
            ));
        }
        let _lifecycle = self
            .lifecycle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(root) = &config.storage_root else {
            return Err(author::Error::service(
                "provider_disabled",
                "storage_root is not configured",
            ));
        };
        validate_root(root)?;
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
        drop(guard);
        if let Err(error) = fs::remove_dir_all(root)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(ProviderError::io(&error).into());
        }
        match open_state(root, config) {
            Ok(state) => {
                let mut guard = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = Some(state);
                drop(guard);
                Ok(RebuildSessionSearchResponse {
                    provider_id: PLUGIN_ID.to_owned(),
                    record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                    normalization_version: CURRENT_NORMALIZATION_VERSION,
                    policy_version: CURRENT_SEARCH_POLICY_VERSION,
                })
            }
            Err(error) => Err(error.into()),
        }
    }
}

fn capabilities(config: &ProviderConfig) -> SessionSearchCapabilities {
    SessionSearchCapabilities {
        provider_id: PLUGIN_ID.to_owned(),
        execution: SearchExecutionKind::Scan,
        content_kinds: config.allowed_content(),
        features: BTreeSet::from([
            SearchFeature::Terms,
            SearchFeature::Phrase,
            SearchFeature::Regex,
            SearchFeature::StructuredFilters,
            SearchFeature::RelevanceSort,
            SearchFeature::IncrementalIngestion,
            SearchFeature::HistoricalBackfill,
            SearchFeature::RemoveSession,
            SearchFeature::Rebuild,
            SearchFeature::Purge,
        ]),
        max_hits: MAX_HITS,
        max_batch_records: bcode_session_search::MAX_INGEST_RECORDS,
        max_batch_text_bytes: bcode_session_search::MAX_INGEST_TEXT_BYTES,
    }
}

fn large_content_kinds() -> BTreeSet<SearchContentKind> {
    BTreeSet::from([
        SearchContentKind::ShellOutput,
        SearchContentKind::ToolOutput,
    ])
}

fn new_index_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The part of `requested` that the index holds; everything it holds when nothing is named.
fn requested_content(
    requested: &BTreeSet<SearchContentKind>,
    indexed: &BTreeSet<SearchContentKind>,
) -> BTreeSet<SearchContentKind> {
    if requested.is_empty() {
        indexed.clone()
    } else {
        requested.intersection(indexed).copied().collect()
    }
}

fn open_state(root: &Path, config: &ProviderConfig) -> Result<ProviderState, ProviderError> {
    validate_root(root)?;
    fs::create_dir_all(root.join("chunks")).map_err(|error| ProviderError::io(&error))?;
    let manifest_path = root.join("manifest.json");
    let manifest = if manifest_path.exists() {
        let bytes = fs::read(&manifest_path).map_err(|error| ProviderError::io(&error))?;
        let mut manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|error| ProviderError::new("corrupt_index", error.to_string()))?;
        manifest.validate(config)?;
        if manifest.index_id.is_empty() {
            // An index of an earlier release only lacks its identity. No chunk is read for it.
            manifest.index_id = new_index_id();
            publish_manifest(root, &manifest)?;
        }
        manifest
    } else {
        let manifest = Manifest::empty(config);
        publish_manifest(root, &manifest)?;
        manifest
    };
    let mut state = ProviderState {
        root: root.to_path_buf(),
        manifest,
        cache: Arc::new(Mutex::new(ChunkCache::new(config.cache_bytes))),
        chunks_by_content: BTreeMap::new(),
    };
    state.index_chunks(0);
    Ok(state)
}

#[allow(clippy::too_many_lines)]
fn apply_batch(
    state: &mut ProviderState,
    config: &ProviderConfig,
    request: &ApplySearchRecordsRequest,
    cancellation: &ServiceCancellation,
) -> Result<ApplySearchRecordsResponse, ProviderError> {
    let operation_digest = request.operation_digest_sha256();
    match classify_batch_delivery(
        request,
        state
            .manifest
            .batch_digests
            .get(&request.batch_id)
            .map(String::as_str),
    ) {
        BatchDeliveryClassification::Duplicate { .. } => {
            let session = state
                .manifest
                .sessions
                .get(&request.generation.session_id)
                .ok_or_else(|| {
                    ProviderError::new("corrupt_index", "duplicate batch has no session state")
                })?;
            return Ok(ApplySearchRecordsResponse {
                batch_id: request.batch_id.clone(),
                outcome: ApplyBatchOutcome::Duplicate,
                applied_records: 0,
                indexed_through_sequence: session.indexed_through_sequence,
            });
        }
        BatchDeliveryClassification::ConflictingDuplicate { .. } => {
            return Ok(ApplySearchRecordsResponse {
                batch_id: request.batch_id.clone(),
                outcome: ApplyBatchOutcome::ConflictingDuplicate,
                applied_records: 0,
                indexed_through_sequence: state
                    .manifest
                    .sessions
                    .get(&request.generation.session_id)
                    .map_or(0, |session| session.indexed_through_sequence),
            });
        }
        BatchDeliveryClassification::New { .. } => {}
    }
    if cancellation.is_cancelled() {
        return Err(ProviderError::new("cancelled", "ingestion cancelled"));
    }
    let prior = state
        .manifest
        .sessions
        .get(&request.generation.session_id)
        .cloned();
    if let Some(prior) = &prior {
        if prior.generation_fingerprint != request.generation.fingerprint {
            return Err(ProviderError::new(
                "stale_generation",
                "canonical generation changed; rebuild session state",
            ));
        }
        if request.expected_previous_sequence != Some(prior.indexed_through_sequence)
            || request.expected_previous_session_text_bytes != prior.indexed_text_bytes
        {
            return Err(ProviderError::new(
                "stale_checkpoint",
                "provider checkpoint differs from request",
            ));
        }
    } else if request.expected_previous_sequence.is_some()
        || request.expected_previous_session_text_bytes != 0
    {
        return Err(ProviderError::new(
            "stale_checkpoint",
            "request expects missing provider state",
        ));
    }
    let added_text = request
        .records
        .iter()
        .map(|record| record.text.as_ref().map_or(0_u64, |text| text.len() as u64))
        .sum::<u64>();
    let prior_text = prior
        .as_ref()
        .map_or(0, |session| session.indexed_text_bytes);
    if prior_text.saturating_add(added_text) > config.session_quota_bytes {
        return Err(ProviderError::new(
            "quota_exceeded",
            "session normalized-text quota exceeded",
        ));
    }
    let original_manifest = state.manifest.clone();
    let mut chunks = Vec::new();
    let chunk_groups = partition_records(&request.records)?;
    for records in chunk_groups {
        if cancellation.is_cancelled() {
            state.manifest = original_manifest;
            cleanup_chunks(&state.root, &chunks);
            return Err(ProviderError::new("cancelled", "ingestion cancelled"));
        }
        match write_chunk(state, request, &records, config.compression_level) {
            Ok(chunk) => chunks.push(chunk),
            Err(error) => {
                state.manifest = original_manifest;
                cleanup_chunks(&state.root, &chunks);
                return Err(error);
            }
        }
    }
    let retained_bytes = state
        .manifest
        .chunks
        .iter()
        .map(|chunk| chunk.compressed_bytes)
        .sum::<u64>();
    let added_bytes = chunks
        .iter()
        .map(|chunk| chunk.compressed_bytes)
        .sum::<u64>();
    if retained_bytes.saturating_add(added_bytes) > config.quota_bytes {
        state.manifest = original_manifest;
        cleanup_chunks(&state.root, &chunks);
        return Err(ProviderError::new(
            "quota_exceeded",
            "provider compressed quota exceeded",
        ));
    }
    let indexed_through = request
        .indexed_through_sequence
        .or_else(|| request.records.last().map(|record| record.locator.sequence))
        .ok_or_else(|| ProviderError::new("invalid_request", "batch has no checkpoint"))?;
    let session = SessionState {
        generation_fingerprint: request.generation.fingerprint.clone(),
        canonical_tail_sequence: request.generation.last_sequence,
        indexed_through_sequence: indexed_through,
        indexed_text_bytes: prior_text.saturating_add(added_text),
        record_count: prior
            .as_ref()
            .map_or(0, |session| session.record_count)
            .saturating_add(request.records.len() as u64),
        truncated_records: prior
            .as_ref()
            .map_or(0, |session| session.truncated_records)
            .saturating_add(
                request
                    .records
                    .iter()
                    .filter(|record| record.truncated)
                    .count() as u64,
            ),
    };
    state.manifest.chunks.extend(chunks.clone());
    state
        .manifest
        .sessions
        .insert(request.generation.session_id, session);
    state
        .manifest
        .batch_digests
        .insert(request.batch_id.clone(), operation_digest);
    if let Err(error) = publish_manifest(&state.root, &state.manifest) {
        state.manifest = original_manifest;
        cleanup_chunks(&state.root, &chunks);
        return Err(error);
    }
    state.index_chunks(original_manifest.chunks.len());
    Ok(ApplySearchRecordsResponse {
        batch_id: request.batch_id.clone(),
        outcome: ApplyBatchOutcome::Applied,
        applied_records: request.records.len(),
        indexed_through_sequence: indexed_through,
    })
}

fn partition_records(
    records: &[SessionSearchRecord],
) -> Result<Vec<Vec<SessionSearchRecord>>, ProviderError> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    for record in records {
        let single_size = serde_json::to_vec(std::slice::from_ref(record))
            .map_err(|error| ProviderError::new("encode_failed", error.to_string()))?
            .len();
        if single_size > MAX_CHUNK_BYTES {
            return Err(ProviderError::new(
                "record_too_large",
                "serialized record exceeds 256 KiB",
            ));
        }
        current.push(record.clone());
        let current_size = serde_json::to_vec(&current)
            .map_err(|error| ProviderError::new("encode_failed", error.to_string()))?
            .len();
        if current.len() > MAX_CHUNK_RECORDS || current_size > MAX_CHUNK_BYTES {
            let overflow = current.pop().expect("current contains inserted record");
            chunks.push(std::mem::take(&mut current));
            current.push(overflow);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

fn write_chunk(
    state: &mut ProviderState,
    request: &ApplySearchRecordsRequest,
    records: &[SessionSearchRecord],
    compression_level: i32,
) -> Result<ChunkMetadata, ProviderError> {
    let normalized = serde_json::to_vec(records)
        .map_err(|error| ProviderError::new("encode_failed", error.to_string()))?;
    if normalized.len() > MAX_CHUNK_BYTES {
        return Err(ProviderError::new(
            "record_too_large",
            "serialized chunk exceeds 256 KiB",
        ));
    }
    let compressed = zstd::stream::encode_all(normalized.as_slice(), compression_level)
        .map_err(|error| ProviderError::io(&error))?;
    let id = state.manifest.next_chunk_id;
    state.manifest.next_chunk_id = state.manifest.next_chunk_id.saturating_add(1);
    let file_name = format!("chunk-{id:020}.zst");
    atomic_write(&state.root.join("chunks").join(&file_name), &compressed)?;
    Ok(ChunkMetadata {
        id,
        file_name,
        session_id: request.generation.session_id,
        generation_fingerprint: request.generation.fingerprint.clone(),
        first_sequence: records.first().map_or(0, |record| record.locator.sequence),
        last_sequence: records.last().map_or(0, |record| record.locator.sequence),
        record_count: u32::try_from(records.len())
            .map_err(|_| ProviderError::new("encode_failed", "record count overflow"))?,
        normalized_bytes: normalized.len() as u64,
        compressed_bytes: compressed.len() as u64,
        normalized_sha256: digest(&normalized),
        compressed_sha256: digest(&compressed),
        content_kinds: records.iter().map(|record| record.content_kind).collect(),
    })
}

/// What one step has found so far.
struct ScanStep<'a> {
    snapshot: &'a ScanSnapshot,
    position: ScanPosition,
    hits: Vec<SessionSearchHit>,
    read_content: BTreeSet<SearchContentKind>,
    read_chunks: usize,
}

impl<'a> ScanStep<'a> {
    fn new(snapshot: &'a ScanSnapshot) -> Self {
        Self {
            snapshot,
            position: snapshot.position.clone(),
            hits: Vec::new(),
            read_content: BTreeSet::new(),
            read_chunks: 0,
        }
    }

    /// End the step in front of `next`, where the returned cursor goes on.
    fn stopped(
        self,
        request: &SessionSearchRequest,
        content: &BTreeSet<SearchContentKind>,
        outcome: ProviderSearchOutcome,
        next: &ScanPosition,
        message: &str,
    ) -> SessionSearchResponse {
        let next = ScanPosition {
            floor: next.floor,
            high: next.high,
            next: next.next,
            counts: self.position.counts,
        };
        let cursor = next.cursor(&self.snapshot.index_id, request);
        let searched = self.read_content.intersection(content).copied().collect();
        let response = self.response(content, outcome, searched);
        SessionSearchResponse {
            hits: self.hits,
            next_cursor: Some(cursor),
            query_complete: false,
            coverage_complete: false,
            message: Some(message.to_owned()),
            ..response
        }
    }

    /// End the scan: no chunk is left.
    fn finished(self, content: &BTreeSet<SearchContentKind>) -> SessionSearchResponse {
        let response = self.response(content, ProviderSearchOutcome::Complete, content.clone());
        SessionSearchResponse {
            coverage_complete: response.omissions.is_empty() && !self.snapshot.behind,
            hits: self.hits,
            ..response
        }
    }

    fn response(
        &self,
        content: &BTreeSet<SearchContentKind>,
        outcome: ProviderSearchOutcome,
        searched: BTreeSet<SearchContentKind>,
    ) -> SessionSearchResponse {
        let counts = self.position.counts;
        let omissions = [
            (
                SearchOmissionReason::TruncatedText,
                counts.truncated_records,
            ),
            (
                SearchOmissionReason::UnreadableIndex,
                counts.unreadable_chunks,
            ),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(reason, count)| SearchOmission { reason, count })
        .collect();
        SessionSearchResponse {
            provider_id: PLUGIN_ID.to_owned(),
            outcome,
            hits: Vec::new(),
            next_cursor: None,
            query_complete: true,
            coverage_complete: true,
            excluded_content: content.difference(&searched).copied().collect(),
            searched_content: searched.into_iter().collect(),
            message: None,
            progress: Some(SearchProgress {
                searched_parts: counts.searched_chunks,
                total_parts: self
                    .snapshot
                    .position
                    .counts
                    .searched_chunks
                    .saturating_add(self.snapshot.remaining_chunks),
            }),
            omissions,
        }
    }
}

/// Read at most [`MAX_SCAN_CHUNKS`] chunks from where the request's cursor points.
///
/// A step that stops early for any reason returns a cursor in front of the first unread record.
/// Unless it is cancelled or had no time at all, it reads at least one chunk, so repeated steps
/// always come to the end. `still_indexed` tells whether a chunk that cannot be read should be there.
fn scan(
    snapshot: &ScanSnapshot,
    request: &SessionSearchRequest,
    content: &BTreeSet<SearchContentKind>,
    matcher: &CompiledQuery,
    cancellation: &ServiceCancellation,
    started: Instant,
    still_indexed: impl Fn(&ChunkMetadata) -> bool,
) -> SessionSearchResponse {
    let deadline = request.deadline_ms.map(Duration::from_millis);
    let limit = request.limit.min(MAX_HITS);
    let mut step = ScanStep::new(snapshot);
    for chunk in &snapshot.chunks {
        let resumed_record = snapshot
            .position
            .next
            .filter(|next| next.chunk_id == chunk.metadata.id)
            .map_or(0, |next| next.record);
        let interruption = if cancellation.is_cancelled() {
            Some((ProviderSearchOutcome::Cancelled, "scan cancelled"))
        } else if deadline.is_some_and(|deadline| {
            started.elapsed() >= deadline && (step.read_chunks > 0 || deadline.is_zero())
        }) {
            Some((ProviderSearchOutcome::TimedOut, "scan deadline reached"))
        } else if step.hits.len() >= limit {
            Some((ProviderSearchOutcome::Partial, "hit limit reached"))
        } else if step.read_chunks >= MAX_SCAN_CHUNKS {
            Some((ProviderSearchOutcome::Partial, "scan chunk limit reached"))
        } else {
            None
        };
        if let Some((outcome, message)) = interruption {
            let next = snapshot.position_at(chunk, resumed_record);
            return step.stopped(request, content, outcome, &next, message);
        }
        step.read_chunks += 1;
        let Ok(records) = load_chunk(snapshot, &chunk.metadata) else {
            step.position.counts.searched_chunks += 1;
            if still_indexed(&chunk.metadata) {
                step.position.counts.unreadable_chunks += 1;
            }
            continue;
        };
        for (index, record) in records.iter().enumerate().skip(resumed_record) {
            let interruption = if cancellation.is_cancelled() {
                Some((ProviderSearchOutcome::Cancelled, "scan cancelled"))
            } else if step.hits.len() >= limit {
                Some((ProviderSearchOutcome::Partial, "hit limit reached"))
            } else {
                None
            };
            if let Some((outcome, message)) = interruption {
                let next = snapshot.position_at(chunk, index);
                return step.stopped(request, content, outcome, &next, message);
            }
            step.read_content.insert(record.content_kind);
            if !record_selected(record, request) {
                continue;
            }
            step.position.counts.truncated_records += u64::from(record.truncated);
            if matcher.matches(record) {
                let hit = hit(record, step.hits.len() + 1);
                step.hits.push(hit);
            }
        }
        step.position.counts.searched_chunks += 1;
    }
    step.finished(content)
}

fn hit(record: &SessionSearchRecord, rank: usize) -> SessionSearchHit {
    let (preview, truncated) = bounded_preview(record.text.as_deref().unwrap_or_default());
    SessionSearchHit {
        locator: record.locator.clone(),
        content_kind: record.content_kind,
        matched_field: record.field.unwrap_or(SearchField::Text),
        provider_id: PLUGIN_ID.to_owned(),
        provider_rank: u32::try_from(rank).unwrap_or(u32::MAX),
        provider_score: None,
        preview: Some(preview),
        preview_truncated: truncated,
    }
}

fn load_chunk(
    state: &ScanSnapshot,
    chunk: &ChunkMetadata,
) -> Result<Arc<Vec<SessionSearchRecord>>, ProviderError> {
    let cached = state
        .cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(chunk.id);
    if let Some(records) = cached {
        return Ok(records);
    }
    if chunk.normalized_bytes > MAX_CHUNK_BYTES as u64
        || chunk.record_count as usize > MAX_CHUNK_RECORDS
    {
        return Err(ProviderError::new(
            "corrupt_index",
            "chunk declares out-of-bounds size",
        ));
    }
    let compressed =
        fs::read(state.root.join("chunks").join(&chunk.file_name)).map_err(|error| {
            ProviderError::new(
                "corrupt_index",
                format!("missing chunk {}: {error}", chunk.id),
            )
        })?;
    if compressed.len() as u64 != chunk.compressed_bytes
        || digest(&compressed) != chunk.compressed_sha256
    {
        return Err(ProviderError::new(
            "corrupt_index",
            "compressed chunk checksum mismatch",
        ));
    }
    let normalized_bytes = usize::try_from(chunk.normalized_bytes)
        .map_err(|_| ProviderError::new("corrupt_index", "chunk size cannot fit in memory"))?;
    if compressed.is_empty() || normalized_bytes / compressed.len().max(1) > MAX_DECOMPRESSION_RATIO
    {
        return Err(ProviderError::new(
            "corrupt_index",
            "chunk compression ratio exceeds safety bound",
        ));
    }
    let mut decoder = zstd::stream::read::Decoder::new(compressed.as_slice())
        .map_err(|error| ProviderError::io(&error))?;
    let mut normalized = Vec::with_capacity(normalized_bytes);
    decoder
        .by_ref()
        .take((MAX_CHUNK_BYTES + 1) as u64)
        .read_to_end(&mut normalized)
        .map_err(|error| ProviderError::io(&error))?;
    if normalized.len() as u64 != chunk.normalized_bytes
        || digest(&normalized) != chunk.normalized_sha256
    {
        return Err(ProviderError::new(
            "corrupt_index",
            "normalized chunk checksum mismatch",
        ));
    }
    let records: Vec<SessionSearchRecord> = serde_json::from_slice(&normalized)
        .map_err(|error| ProviderError::new("corrupt_index", error.to_string()))?;
    if records.len() != chunk.record_count as usize {
        return Err(ProviderError::new(
            "corrupt_index",
            "chunk record count mismatch",
        ));
    }
    let records = Arc::new(records);
    state
        .cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(chunk.id, Arc::clone(&records), normalized.len());
    Ok(records)
}

#[derive(Debug)]
enum CompiledQuery {
    Text {
        needle: String,
        mode: TextMatchMode,
        fields: BTreeSet<SearchField>,
        regex: Option<Regex>,
    },
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
}

impl CompiledQuery {
    fn compile(query: &SessionSearchQuery) -> Result<Self, ProviderError> {
        match query {
            SessionSearchQuery::Text { text, mode, fields } => {
                if !matches!(
                    mode,
                    TextMatchMode::Terms | TextMatchMode::Phrase | TextMatchMode::Regex
                ) {
                    return Err(ProviderError::new(
                        "unsupported_query",
                        "scan provider supports terms, phrase, and regex",
                    ));
                }
                let regex = if *mode == TextMatchMode::Regex {
                    if text.len() > 1024 || text.contains("(?") {
                        return Err(ProviderError::new(
                            "unsupported_query",
                            "regex exceeds bounded Rust-regex policy",
                        ));
                    }
                    Some(Regex::new(text).map_err(|error| {
                        ProviderError::new("unsupported_query", error.to_string())
                    })?)
                } else {
                    None
                };
                Ok(Self::Text {
                    needle: text.clone(),
                    mode: *mode,
                    fields: fields.clone(),
                    regex,
                })
            }
            SessionSearchQuery::And { clauses } => Ok(Self::And(
                clauses
                    .iter()
                    .map(Self::compile)
                    .collect::<Result<_, _>>()?,
            )),
            SessionSearchQuery::Or { clauses } => Ok(Self::Or(
                clauses
                    .iter()
                    .map(Self::compile)
                    .collect::<Result<_, _>>()?,
            )),
            SessionSearchQuery::Not { clause } => Ok(Self::Not(Box::new(Self::compile(clause)?))),
        }
    }

    fn matches(&self, record: &SessionSearchRecord) -> bool {
        match self {
            Self::Text {
                needle,
                mode,
                fields,
                regex,
            } => {
                if !fields.is_empty() && record.field.is_none_or(|field| !fields.contains(&field)) {
                    return false;
                }
                let text = record.text.as_deref().unwrap_or_default();
                match mode {
                    TextMatchMode::Terms => needle
                        .split_whitespace()
                        .all(|term| text.to_lowercase().contains(&term.to_lowercase())),
                    TextMatchMode::Phrase => text.to_lowercase().contains(&needle.to_lowercase()),
                    TextMatchMode::Regex => {
                        regex.as_ref().is_some_and(|regex| regex.is_match(text))
                    }
                    TextMatchMode::Prefix | TextMatchMode::Fuzzy => false,
                }
            }
            Self::And(clauses) => clauses.iter().all(|clause| clause.matches(record)),
            Self::Or(clauses) => clauses.iter().any(|clause| clause.matches(record)),
            Self::Not(clause) => !clause.matches(record),
        }
    }
}

fn record_selected(record: &SessionSearchRecord, request: &SessionSearchRequest) -> bool {
    let filters = &request.filters;
    (filters.session_ids.is_empty() || filters.session_ids.contains(&record.locator.session_id))
        && (filters.content_kinds.is_empty()
            || filters.content_kinds.contains(&record.content_kind))
        && filters
            .after_timestamp_ms
            .is_none_or(|after| record.timestamp_ms >= after)
        && filters
            .before_timestamp_ms
            .is_none_or(|before| record.timestamp_ms <= before)
        && filters.working_directory.as_ref().is_none_or(|directory| {
            record
                .attributes
                .get("working_directory")
                .is_some_and(|value| Path::new(value) == directory)
        })
        && string_filter(&filters.tool_names, record.attributes.get("tool_name"))
        && string_filter(&filters.tool_statuses, record.attributes.get("tool_status"))
        && string_filter(&filters.providers, record.attributes.get("provider"))
        && string_filter(&filters.models, record.attributes.get("model"))
        && string_filter(&filters.agents, record.attributes.get("agent"))
        && string_filter(&filters.sources, record.attributes.get("source"))
}

fn string_filter(filters: &BTreeSet<String>, value: Option<&String>) -> bool {
    filters.is_empty() || value.is_some_and(|value| filters.contains(value))
}

fn bounded_preview(text: &str) -> (String, bool) {
    if text.len() <= MAX_PREVIEW_BYTES {
        return (text.to_owned(), false);
    }
    let mut end = MAX_PREVIEW_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

fn publish_manifest(root: &Path, manifest: &Manifest) -> Result<(), ProviderError> {
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|error| ProviderError::new("encode_failed", error.to_string()))?;
    atomic_write(&root.join("manifest.json"), &bytes)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), ProviderError> {
    let parent = path
        .parent()
        .ok_or_else(|| ProviderError::new("path_confinement", "path has no parent"))?;
    fs::create_dir_all(parent).map_err(|error| ProviderError::io(&error))?;
    let temporary = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("state"),
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)
        .map_err(|error| ProviderError::io(&error))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(ProviderError::io(&error));
    }
    fs::rename(&temporary, path).map_err(|error| ProviderError::io(&error))?;
    bcode_confined_fs::sync_directory_path(parent).map_err(|error| ProviderError::io(&error))
}

fn validate_root(root: &Path) -> Result<(), ProviderError> {
    if !root.is_absolute()
        || root.parent().is_none()
        || root == Path::new("/")
        || root
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(ProviderError::new(
            "path_confinement",
            "storage_root must be absolute, confined, and non-root",
        ));
    }
    for ancestor in root.ancestors().take(2) {
        if fs::symlink_metadata(ancestor).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(ProviderError::new(
                "path_confinement",
                "storage_root or its parent is a symlink",
            ));
        }
    }
    Ok(())
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn serialized_records_bytes(records: &[SessionSearchRecord]) -> usize {
    serde_json::to_vec(records).map_or(0, |bytes| bytes.len())
}
fn cleanup_chunks(root: &Path, chunks: &[ChunkMetadata]) {
    for chunk in chunks {
        let _ = fs::remove_file(root.join("chunks").join(&chunk.file_name));
    }
}
fn bounded_message(message: &str) -> String {
    message.chars().take(512).collect()
}

#[derive(Debug)]
struct ProviderError {
    code: &'static str,
    message: String,
}
impl ProviderError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    fn io(error: &std::io::Error) -> Self {
        Self::new("storage_error", error.to_string())
    }
}
// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    CompressedSessionSearchPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        contract::SERVICE_DESCRIPTOR,
        bcode_session_search::bpdl::SERVICE_PACKAGES
    )],
);

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_search::{
        SearchCanonicalGeneration, SessionSearchFilters, SessionSearchLocator,
    };

    /// One step of `request` on an open index.
    fn step(
        state: &ProviderState,
        request: &SessionSearchRequest,
        cancellation: &ServiceCancellation,
    ) -> Result<SessionSearchResponse, ProviderError> {
        step_noticing_damage(state, request, cancellation, || {})
    }

    fn step_noticing_damage(
        state: &ProviderState,
        request: &SessionSearchRequest,
        cancellation: &ServiceCancellation,
        on_damage: impl Fn(),
    ) -> Result<SessionSearchResponse, ProviderError> {
        Ok(scan(
            &state.scan_snapshot_for(request)?,
            request,
            &requested_content(
                &request.filters.content_kinds,
                &state.manifest.content_kinds,
            ),
            &CompiledQuery::compile(&request.query)?,
            cancellation,
            Instant::now(),
            |_| {
                on_damage();
                true
            },
        ))
    }

    /// Every step of `request` from its cursor on, with a bound on their number.
    fn steps(state: &ProviderState, request: &SessionSearchRequest) -> Vec<SessionSearchResponse> {
        let mut request = request.clone();
        let mut responses = Vec::new();
        while responses.len() < 64 {
            let response = step(state, &request, &ServiceCancellation::default()).expect("step");
            request.cursor.clone_from(&response.next_cursor);
            responses.push(response);
            if request.cursor.is_none() {
                return responses;
            }
        }
        panic!("the search does not come to an end");
    }

    fn sequences(responses: &[SessionSearchResponse]) -> Vec<u64> {
        responses
            .iter()
            .flat_map(|response| response.hits.iter().map(|hit| hit.locator.sequence))
            .collect()
    }

    /// Records that fill one chunk each. The first one, the oldest, has `text` in it.
    fn chunk_records(session: SessionId, count: usize, text: &str) -> Vec<SessionSearchRecord> {
        let filler = "x".repeat(MAX_CHUNK_BYTES / 2);
        (1..=count as u64)
            .map(|sequence| {
                let text = if sequence == 1 { text } else { "" };
                record(session, sequence, &format!("{text} {filler}"))
            })
            .collect()
    }

    fn index(
        directory: &Path,
        records: &BTreeMap<SessionId, Vec<SessionSearchRecord>>,
    ) -> (ProviderState, ProviderConfig) {
        let config = ProviderConfig {
            session_quota_bytes: 256 * 1024 * 1024,
            ..config(directory)
        };
        let mut state = open_state(directory, &config).expect("open");
        for (session, records) in records {
            let request = ApplySearchRecordsRequest {
                batch_id: format!("batch-{session}"),
                ..batch(*session, records.clone())
            };
            apply_batch(
                &mut state,
                &config,
                &request,
                &ServiceCancellation::default(),
            )
            .expect("index");
        }
        (state, config)
    }

    #[test]
    fn a_history_larger_than_one_step_is_read_to_its_oldest_chunk() {
        let directory = tempfile::tempdir().expect("storage");
        let session = SessionId::new();
        let count = MAX_SCAN_CHUNKS * 2 + 10;
        let records = chunk_records(session, count, "needle");
        let (state, _) = index(directory.path(), &BTreeMap::from([(session, records)]));
        assert_eq!(state.manifest.chunks.len(), count);

        for sort in [
            SessionSearchSort::ProviderRelevance,
            SessionSearchSort::SessionThenSequence,
        ] {
            let request = SessionSearchRequest {
                sort,
                ..query("needle", TextMatchMode::Terms)
            };
            let responses = steps(&state, &request);
            assert_eq!(responses.len(), 3);
            assert_eq!(sequences(&responses), [1]);
            for (index, response) in responses.iter().enumerate() {
                let last = index == 2;
                assert_eq!(
                    response.progress,
                    Some(SearchProgress {
                        searched_parts: ((index + 1) * MAX_SCAN_CHUNKS).min(count) as u64,
                        total_parts: count as u64,
                    })
                );
                assert_eq!(response.query_complete, last);
                assert_eq!(response.coverage_complete, last);
                assert_eq!(
                    response.outcome,
                    if last {
                        ProviderSearchOutcome::Complete
                    } else {
                        ProviderSearchOutcome::Partial
                    }
                );
            }
        }
    }

    #[test]
    fn a_cancelled_step_goes_on_where_it_stopped() {
        let directory = tempfile::tempdir().expect("storage");
        let session = SessionId::new();
        let records = chunk_records(session, 6, "needle");
        let (state, _) = index(directory.path(), &BTreeMap::from([(session, records)]));
        // The third chunk to be read is damaged, and the search is cancelled at that moment.
        let damaged = &state.manifest.chunks[3];
        fs::write(
            directory.path().join("chunks").join(&damaged.file_name),
            b"damaged",
        )
        .expect("damage chunk");
        let mut request = query("needle", TextMatchMode::Terms);
        let cancellation = ServiceCancellation::default();
        let cancelled =
            step_noticing_damage(&state, &request, &cancellation, || cancellation.cancel())
                .expect("cancelled step");
        assert_eq!(cancelled.outcome, ProviderSearchOutcome::Cancelled);
        assert!(!cancelled.query_complete);
        assert_eq!(cancelled.hits, []);
        assert_eq!(
            cancelled.progress.map(|progress| progress.searched_parts),
            Some(3)
        );

        request.cursor = cancelled.next_cursor;
        let response = step(&state, &request, &ServiceCancellation::default()).expect("go on");
        assert_eq!(sequences(std::slice::from_ref(&response)), [1]);
        assert_eq!(
            response.progress,
            Some(SearchProgress {
                searched_parts: 6,
                total_parts: 6,
            })
        );
        assert!(response.query_complete);
        assert!(!response.coverage_complete);
        assert_eq!(
            response.omissions,
            [SearchOmission {
                reason: SearchOmissionReason::UnreadableIndex,
                count: 1,
            }]
        );
    }

    #[test]
    fn records_that_are_indexed_between_two_steps_are_found_too() {
        let directory = tempfile::tempdir().expect("storage");
        let session = SessionId::new();
        let count = MAX_SCAN_CHUNKS + 2;
        let records = chunk_records(session, count, "needle");
        let text_bytes = records.iter().map(|record| record.normalized_bytes).sum();
        let (mut state, config) = index(directory.path(), &BTreeMap::from([(session, records)]));
        let mut request = query("needle", TextMatchMode::Terms);
        let first = step(&state, &request, &ServiceCancellation::default()).expect("first step");
        assert_eq!(first.hits, []);

        let sequence = count as u64 + 1;
        let appended = ApplySearchRecordsRequest {
            batch_id: "appended".to_owned(),
            expected_previous_sequence: Some(count as u64),
            expected_previous_session_text_bytes: text_bytes,
            ..batch(session, vec![record(session, sequence, "another needle")])
        };
        apply_batch(
            &mut state,
            &config,
            &appended,
            &ServiceCancellation::default(),
        )
        .expect("append");

        request.cursor = first.next_cursor;
        let rest = steps(&state, &request);
        assert_eq!(sequences(&rest), [1, sequence]);
        let last = rest.last().expect("last step");
        assert!(last.coverage_complete);
        assert_eq!(
            last.progress.map(|progress| progress.total_parts),
            Some(sequence)
        );
    }

    #[test]
    fn a_session_that_is_removed_between_two_steps_does_not_disturb_the_others() {
        let directory = tempfile::tempdir().expect("storage");
        let config = config(directory.path());
        let provider = CompressedSearch::default();
        let [older, removed, newer] = [(); 3].map(|()| SessionId::new());
        for (index, session) in [older, removed, newer].into_iter().enumerate() {
            let request = ApplySearchRecordsRequest {
                batch_id: format!("batch-{index}"),
                ..batch(session, vec![record(session, 1, "needle")])
            };
            provider
                .apply_batch(&config, &request, &ServiceCancellation::default())
                .expect("index");
        }
        let mut request = query("needle", TextMatchMode::Terms);
        request.limit = 1;
        let mut found = Vec::new();
        loop {
            let response = provider
                .search(&config, &request, &ServiceCancellation::default())
                .expect("search");
            found.extend(response.hits.iter().map(|hit| hit.locator.session_id));
            request.cursor = response.next_cursor;
            if request.cursor.is_none() {
                assert!(response.coverage_complete);
                break;
            }
            let removal = RemoveSessionSearchRequest {
                session_id: removed,
                expected_generation_fingerprint: None,
            };
            provider.remove_session(&config, &removal).expect("remove");
        }
        assert_eq!(found, [newer, older]);
    }

    #[test]
    fn the_hit_limit_ends_a_step_and_not_the_search() {
        let directory = tempfile::tempdir().expect("storage");
        let session = SessionId::new();
        let records = (1..=5)
            .map(|sequence| record(session, sequence, "needle"))
            .collect();
        let (state, _) = index(directory.path(), &BTreeMap::from([(session, records)]));
        let mut request = query("needle", TextMatchMode::Terms);
        request.limit = 2;
        let responses = steps(&state, &request);
        assert_eq!(sequences(&responses), [1, 2, 3, 4, 5]);
        assert_eq!(responses[0].outcome, ProviderSearchOutcome::Partial);
        assert!(!responses[0].query_complete);
        assert!(responses.last().expect("last").query_complete);
    }

    #[test]
    fn a_step_reports_only_the_content_that_it_read() {
        let directory = tempfile::tempdir().expect("storage");
        let session = SessionId::new();
        let mut records = chunk_records(session, 2, "");
        records[0].content_kind = SearchContentKind::ToolOutput;
        records[0].truncated = true;
        let (state, _) = index(directory.path(), &BTreeMap::from([(session, records)]));
        let mut request = query("xx", TextMatchMode::Terms);
        request.limit = 1;
        let responses = steps(&state, &request);
        assert_eq!(
            responses[0].searched_content,
            [SearchContentKind::ShellOutput]
        );
        assert_eq!(
            responses[0].excluded_content,
            [SearchContentKind::ToolOutput]
        );
        assert_eq!(responses[0].omissions, []);
        let last = responses.last().expect("last step");
        assert_eq!(last.excluded_content, []);
        assert_eq!(last.searched_content.len(), 2);
        assert_eq!(
            last.omissions[0].reason,
            SearchOmissionReason::TruncatedText
        );
        assert!(!last.coverage_complete);

        let mut out_of_time = request;
        out_of_time.deadline_ms = Some(0);
        let nothing = step(&state, &out_of_time, &ServiceCancellation::default()).expect("step");
        assert_eq!(nothing.outcome, ProviderSearchOutcome::TimedOut);
        assert_eq!(nothing.searched_content, []);
        assert!(nothing.next_cursor.is_some());

        // The least time still reads one chunk, so that every search comes to its end.
        let mut short = query("absent", TextMatchMode::Terms);
        short.deadline_ms = Some(1);
        assert!(steps(&state, &short).last().expect("end").query_complete);
    }

    #[test]
    fn a_cursor_is_refused_for_another_search_and_for_a_rebuilt_index() {
        let refused = |state: &ProviderState, request: &SessionSearchRequest| {
            step(state, request, &ServiceCancellation::default())
                .expect_err("refused cursor")
                .code
        };
        let directory = tempfile::tempdir().expect("storage");
        let session = SessionId::new();
        let records = BTreeMap::from([(session, chunk_records(session, 2, "needle"))]);
        let (state, config) = index(directory.path(), &records);
        let mut request = query("xx", TextMatchMode::Terms);
        request.limit = 1;
        let response = step(&state, &request, &ServiceCancellation::default()).expect("first step");
        request.cursor = response.next_cursor;

        let mut other_step_size = request.clone();
        other_step_size.limit = 5;
        other_step_size.deadline_ms = None;
        step(&state, &other_step_size, &ServiceCancellation::default()).expect("same search");
        let other_query = SessionSearchRequest {
            cursor: request.cursor.clone(),
            ..query("other", TextMatchMode::Terms)
        };
        assert_eq!(refused(&state, &other_query), "invalid_cursor");
        for value in ["", "v1", "v2:a:0:1:-:-:0:0:0:0", "v1:a:0:1:-:-:0:0:0:0"] {
            let mut damaged = request.clone();
            damaged.cursor.as_mut().expect("cursor").value = value.to_owned();
            assert_eq!(refused(&state, &damaged), "invalid_cursor", "{value}");
        }
        fs::remove_dir_all(directory.path()).expect("remove index");
        let rebuilt = open_state(directory.path(), &config).expect("rebuild");
        assert_eq!(refused(&rebuilt, &request), "invalid_cursor");
    }

    #[test]
    fn an_index_of_an_earlier_release_gets_its_identity_without_reading_chunks() {
        let directory = tempfile::tempdir().expect("storage");
        let session = SessionId::new();
        let records = BTreeMap::from([(session, chunk_records(session, 3, "needle"))]);
        let (_, config) = index(directory.path(), &records);
        let path = directory.path().join("manifest.json");
        let read = || {
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).expect("manifest"))
                .expect("decode manifest")
        };
        let mut earlier = read();
        earlier
            .as_object_mut()
            .expect("manifest object")
            .remove("index_id");
        fs::write(&path, serde_json::to_vec(&earlier).expect("encode")).expect("write");
        // Opening cannot read a chunk, because there is none.
        fs::remove_dir_all(directory.path().join("chunks")).expect("remove chunks");

        let opened = open_state(directory.path(), &config).expect("open earlier index");
        assert_ne!(opened.manifest.index_id, "");
        assert_eq!(opened.manifest.chunks.len(), 3);
        let mut upgraded = read();
        assert_eq!(upgraded["index_id"], opened.manifest.index_id.as_str());
        upgraded
            .as_object_mut()
            .expect("manifest object")
            .remove("index_id");
        assert_eq!(upgraded, earlier);
        let reopened = open_state(directory.path(), &config).expect("reopen");
        assert_eq!(reopened.manifest.index_id, opened.manifest.index_id);
    }

    #[test]
    fn milestone_policy_is_independent_and_preserves_retained_manifest() {
        let enabled = ProviderConfig::default();
        assert!(
            capabilities(&enabled)
                .content_kinds
                .contains(&SearchContentKind::Milestone)
        );
        let disabled = ProviderConfig {
            index_milestones: false,
            ..enabled.clone()
        };
        assert!(
            !capabilities(&disabled)
                .content_kinds
                .contains(&SearchContentKind::Milestone)
        );
        assert!(
            capabilities(&disabled)
                .content_kinds
                .contains(&SearchContentKind::ShellOutput)
        );
        let manifest = Manifest::empty(&enabled);
        assert!(manifest.validate(&disabled).is_err());
        assert!(
            manifest
                .content_kinds
                .contains(&SearchContentKind::Milestone)
        );
        let mut future = serde_json::to_value(&manifest).expect("encode manifest");
        future["content_kinds"] = serde_json::json!(["future_milestone"]);
        assert!(serde_json::from_value::<Manifest>(future).is_err());
    }

    #[test]
    fn compressed_milestone_search_preserves_canonical_locator_and_fields() {
        let directory = tempfile::tempdir().expect("temporary provider storage");
        let config = config(directory.path());
        let session_id = SessionId::new();
        let mut header = record(session_id, 7, "Durable checkpoint");
        header.content_kind = SearchContentKind::Milestone;
        header.field = Some(SearchField::Title);
        let mut description = header.clone();
        description.record_id = "milestone-description-7".to_owned();
        description.locator.record_id = Some(description.record_id.clone());
        description.field = Some(SearchField::Text);
        description.text = Some("Durable checkpoint".to_owned());
        let expected = [header.locator.clone(), description.locator.clone()];
        let mut state = open_state(directory.path(), &config).expect("open provider");
        apply_batch(
            &mut state,
            &config,
            &batch(session_id, vec![header, description]),
            &ServiceCancellation::default(),
        )
        .expect("index finalized metadata");
        let retained =
            std::fs::read(directory.path().join("manifest.json")).expect("retained manifest");
        let disabled = ProviderConfig {
            index_milestones: false,
            ..config.clone()
        };
        assert!(open_state(directory.path(), &disabled).is_err());
        assert_eq!(
            std::fs::read(directory.path().join("manifest.json")).expect("preserved manifest"),
            retained
        );
        let reopened = open_state(directory.path(), &config).expect("re-enable metadata indexing");
        assert_eq!(
            reopened.manifest.sessions[&session_id].indexed_through_sequence,
            7
        );
        let mut request = query("Durable", TextMatchMode::Terms);
        request.filters.content_kinds = BTreeSet::from([SearchContentKind::Milestone]);
        let response =
            step(&state, &request, &ServiceCancellation::default()).expect("search metadata");
        assert_eq!(response.hits.len(), 2);
        for (hit, locator) in response.hits.iter().zip(expected) {
            assert_eq!(hit.locator, locator);
            assert_eq!(hit.content_kind, SearchContentKind::Milestone);
        }
        assert_eq!(response.hits[0].matched_field, SearchField::Title);
        assert_eq!(response.hits[1].matched_field, SearchField::Text);
    }

    #[test]
    fn milestone_snapshot_is_category_bounded_despite_unrelated_output_corpus() {
        let directory = tempfile::tempdir().expect("provider storage");
        let config = config(directory.path());
        let session_id = SessionId::new();
        let mut state = open_state(directory.path(), &config).expect("open");
        let mut milestone = record(session_id, 7, "needle milestone");
        milestone.content_kind = SearchContentKind::Milestone;
        milestone.field = Some(SearchField::Title);
        apply_batch(
            &mut state,
            &config,
            &batch(session_id, vec![milestone]),
            &ServiceCancellation::default(),
        )
        .expect("index milestone");
        let metadata = state.manifest.chunks[0].clone();
        let mut output = metadata.clone();
        output.content_kinds = large_content_kinds();
        state.manifest.chunks.clear();
        for id in 1..10_001 {
            let mut chunk = output.clone();
            chunk.id = id;
            state.manifest.chunks.push(chunk);
        }
        state.manifest.chunks.push(metadata);
        state.chunks_by_content.clear();
        state.index_chunks(0);
        let mut request = query("needle", TextMatchMode::Terms);
        request.filters.content_kinds = BTreeSet::from([SearchContentKind::Milestone]);
        state.manifest.next_chunk_id = 10_001;
        let selected = |state: &ProviderState, request: &SessionSearchRequest| {
            let snapshot = state.scan_snapshot_for(request).expect("snapshot");
            (snapshot.chunks.len(), snapshot.remaining_chunks)
        };
        assert_eq!(selected(&state, &request), (1, 1));
        let response =
            step(&state, &request, &ServiceCancellation::default()).expect("metadata search");
        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].locator.sequence, 7);
        request.filters.session_ids = BTreeSet::from([SessionId::new()]);
        assert_eq!(selected(&state, &request), (0, 0));
        request.filters.session_ids = BTreeSet::from([session_id]);
        assert_eq!(selected(&state, &request), (1, 1));
        request.filters.session_ids.clear();
        request.filters.content_kinds = large_content_kinds();
        assert_eq!(selected(&state, &request), (MAX_SCAN_CHUNKS + 1, 10_000));
        let reopened = open_state(directory.path(), &config)
            .expect("reopen reconstructs derived category index");
        request.filters.content_kinds = BTreeSet::from([SearchContentKind::Milestone]);
        assert_eq!(selected(&reopened, &request), (1, 1));
    }

    fn config(root: &Path) -> ProviderConfig {
        ProviderConfig {
            storage_root: Some(root.to_path_buf()),
            quota_bytes: 16 * 1024 * 1024,
            session_quota_bytes: 64 * 1024 * 1024,
            ..ProviderConfig::default()
        }
    }
    fn record(session_id: SessionId, sequence: u64, text: &str) -> SessionSearchRecord {
        SessionSearchRecord {
            schema_version: CURRENT_SEARCH_RECORD_VERSION,
            record_id: format!("r-{sequence}"),
            locator: SessionSearchLocator {
                session_id,
                sequence,
                record_id: Some(format!("r-{sequence}")),
            },
            timestamp_ms: sequence,
            content_kind: SearchContentKind::ShellOutput,
            field: Some(SearchField::StandardOutput),
            text: Some(text.to_owned()),
            attributes: BTreeMap::from([("stream".to_owned(), "stdout".to_owned())]),
            source_bytes: text.len() as u64,
            normalized_bytes: text.len() as u64,
            indexed_bytes: text.len() as u64,
            truncated: false,
            source_range_start: Some(0),
            source_range_end: Some(text.len() as u64),
            chunk_ordinal: Some(0),
            chunk_count: Some(1),
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
        }
    }
    fn batch(
        session_id: SessionId,
        records: Vec<SessionSearchRecord>,
    ) -> ApplySearchRecordsRequest {
        let last = records.last().map(|record| record.locator.sequence);
        ApplySearchRecordsRequest {
            provider_id: PLUGIN_ID.to_owned(),
            batch_id: "batch-1".to_owned(),
            generation: SearchCanonicalGeneration {
                session_id,
                fingerprint: "generation".to_owned(),
                last_sequence: last,
            },
            expected_previous_sequence: None,
            expected_previous_session_text_bytes: 0,
            indexed_through_sequence: last,
            records,
        }
    }
    fn query(text: &str, mode: TextMatchMode) -> SessionSearchRequest {
        SessionSearchRequest {
            query: SessionSearchQuery::Text {
                text: text.to_owned(),
                mode,
                fields: BTreeSet::new(),
            },
            filters: SessionSearchFilters {
                content_kinds: large_content_kinds(),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 20,
            cursor: None,
            deadline_ms: Some(5_000),
        }
    }

    #[test]
    fn deactivation_releases_instance_cache_without_changing_retained_state() {
        let directory = tempfile::tempdir().expect("storage");
        let config = config(directory.path());
        let session = SessionId::new();
        let plugin = CompressedSearch::default();
        let request = batch(session, vec![record(session, 1, "retained needle")]);
        plugin
            .with_state(&config, |state| {
                apply_batch(state, &config, &request, &ServiceCancellation::default())
            })
            .expect("apply");
        let manifest_path = directory.path().join("manifest.json");
        let retained = fs::read(&manifest_path).expect("manifest");

        plugin.close().expect("deactivate");
        assert!(plugin.state.lock().expect("state").is_none());
        assert_eq!(
            fs::read(&manifest_path).expect("retained manifest"),
            retained
        );

        let replacement = CompressedSearch::default();
        let response = replacement
            .with_state(&config, |state| {
                apply_batch(state, &config, &request, &ServiceCancellation::default())
            })
            .expect("reopen");
        assert_eq!(response.outcome, ApplyBatchOutcome::Duplicate);
        assert_eq!(
            fs::read(&manifest_path).expect("unchanged manifest"),
            retained
        );
        replacement.close().expect("release replacement");
        replacement.close().expect("repeat release");
    }

    #[test]
    fn apply_restart_search_and_duplicate_are_durable() {
        let directory = tempfile::tempdir().expect("tempdir");
        let config = config(directory.path());
        let session = SessionId::new();
        let plugin = CompressedSearch::default();
        let request = batch(session, vec![record(session, 1, "fatal database locked")]);
        let applied = plugin
            .with_state(&config, |state| {
                apply_batch(state, &config, &request, &ServiceCancellation::default())
            })
            .expect("apply");
        assert_eq!(applied.outcome, ApplyBatchOutcome::Applied);
        let before = plugin.status(&config);
        drop(plugin);
        let plugin = CompressedSearch::default();
        let response = plugin
            .with_state(&config, |state| {
                step(
                    state,
                    &query("database locked", TextMatchMode::Phrase),
                    &ServiceCancellation::default(),
                )
            })
            .expect("search");
        assert_eq!(response.hits.len(), 1);
        let duplicate = plugin
            .with_state(&config, |state| {
                apply_batch(state, &config, &request, &ServiceCancellation::default())
            })
            .expect("duplicate");
        assert_eq!(duplicate.outcome, ApplyBatchOutcome::Duplicate);
        let after = plugin.status(&config);
        assert_eq!(after.document_count, before.document_count);
        assert_eq!(after.index_bytes, before.index_bytes);
        assert_eq!(after.coverage, before.coverage);
    }

    #[test]
    fn corruption_missing_partial_and_high_ratio_fail_closed() {
        let directory = tempfile::tempdir().expect("tempdir");
        let config = config(directory.path());
        let session = SessionId::new();
        let plugin = CompressedSearch::default();
        let request = batch(session, vec![record(session, 1, "searchable output")]);
        plugin
            .with_state(&config, |state| {
                apply_batch(state, &config, &request, &ServiceCancellation::default())
            })
            .expect("apply");
        let chunk = plugin
            .with_state(&config, |state| Ok(state.manifest.chunks[0].clone()))
            .expect("chunk");
        fs::write(
            directory.path().join("chunks").join(&chunk.file_name),
            b"partial",
        )
        .expect("corrupt");
        let error = plugin
            .with_state(&config, |state| {
                load_chunk(
                    &state.scan_snapshot_for(&query("x", TextMatchMode::Terms))?,
                    &chunk,
                )
            })
            .expect_err("corrupt");
        assert_eq!(error.code, "corrupt_index");
        fs::remove_file(directory.path().join("chunks").join(&chunk.file_name)).expect("remove");
        let error = plugin
            .with_state(&config, |state| {
                load_chunk(
                    &state.scan_snapshot_for(&query("x", TextMatchMode::Terms))?,
                    &chunk,
                )
            })
            .expect_err("missing");
        assert_eq!(error.code, "corrupt_index");
        let mut ratio = chunk;
        ratio.compressed_bytes = 1;
        ratio.normalized_bytes = MAX_CHUNK_BYTES as u64;
        fs::write(directory.path().join("chunks").join(&ratio.file_name), [0]).expect("ratio");
        ratio.compressed_sha256 = digest(&[0]);
        let error = plugin
            .with_state(&config, |state| {
                load_chunk(
                    &state.scan_snapshot_for(&query("x", TextMatchMode::Terms))?,
                    &ratio,
                )
            })
            .expect_err("ratio");
        assert_eq!(error.code, "corrupt_index");
    }

    #[test]
    fn cancellation_timeout_regex_pathology_huge_line_and_quota_are_bounded() {
        let directory = tempfile::tempdir().expect("tempdir");
        let config = config(directory.path());
        let session = SessionId::new();
        let plugin = CompressedSearch::default();
        let huge = "x".repeat(bcode_session_search::DEFAULT_MAX_TEXT_BYTES_PER_RECORD);
        let huge_request = batch(session, vec![record(session, 1, &huge)]);
        let applied = plugin
            .with_state(&config, |state| {
                apply_batch(
                    state,
                    &config,
                    &huge_request,
                    &ServiceCancellation::default(),
                )
            })
            .expect("bounded huge record is partitioned and accepted");
        assert_eq!(applied.outcome, ApplyBatchOutcome::Applied);
        assert!(
            plugin
                .with_state(&config, |state| Ok(state.manifest.chunks.len()))
                .expect("chunk count")
                >= 1
        );
        assert!(CompiledQuery::compile(&query("(?=x)", TextMatchMode::Regex).query).is_err());
        let quota_directory = tempfile::tempdir().expect("quota tempdir");
        let quota_config = ProviderConfig {
            storage_root: Some(quota_directory.path().to_path_buf()),
            quota_bytes: 16 * 1024 * 1024,
            session_quota_bytes: 4,
            ..ProviderConfig::default()
        };
        let quota_plugin = CompressedSearch::default();
        let quota_session = SessionId::new();
        let error = quota_plugin
            .with_state(&quota_config, |state| {
                apply_batch(
                    state,
                    &quota_config,
                    &batch(quota_session, vec![record(quota_session, 1, "quota")]),
                    &ServiceCancellation::default(),
                )
            })
            .expect_err("quota");
        assert_eq!(error.code, "quota_exceeded");
        let cancellation = ServiceCancellation::default();
        cancellation.cancel();
        let cancellation_request = ApplySearchRecordsRequest {
            batch_id: "batch-2".to_owned(),
            expected_previous_sequence: Some(1),
            expected_previous_session_text_bytes: huge.len() as u64,
            ..batch(session, vec![record(session, 2, "cancel")])
        };
        let error = plugin
            .with_state(&config, |state| {
                apply_batch(state, &config, &cancellation_request, &cancellation)
            })
            .expect_err("cancel");
        assert_eq!(error.code, "cancelled");
        let mut timed = query("x", TextMatchMode::Terms);
        timed.deadline_ms = Some(0);
        let response = plugin
            .with_state(&config, |state| {
                step(state, &timed, &ServiceCancellation::default())
            })
            .expect("timeout");
        assert_eq!(response.outcome, ProviderSearchOutcome::TimedOut);
        let mut unsupported = query("x", TextMatchMode::Terms);
        unsupported
            .filters
            .roles
            .insert(bcode_session_search::SearchMessageRole::User);
        let response = plugin.search(&config, &unsupported, &ServiceCancellation::default());
        assert!(response.is_err());
    }

    #[test]
    fn capabilities_match_implemented_provider_relevance_sort() {
        let capabilities = capabilities(&ProviderConfig::default());
        assert!(
            capabilities
                .features
                .contains(&SearchFeature::RelevanceSort)
        );
        let request = SessionSearchRequest {
            query: SessionSearchQuery::Text {
                text: "needle".to_owned(),
                mode: bcode_session_search::TextMatchMode::Terms,
                fields: BTreeSet::new(),
            },
            filters: SessionSearchFilters {
                content_kinds: large_content_kinds(),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 20,
            cursor: None,
            deadline_ms: Some(5_000),
        };
        capabilities
            .supports_request(&request)
            .expect("implemented default deep request is advertised");
    }

    #[test]
    fn disabled_status_opens_no_chunk_or_manifest_resources() {
        let plugin = CompressedSearch::default();
        let config = ProviderConfig::default();

        let status = plugin.status(&config);

        assert_eq!(status.state, SearchProviderState::Disabled);
        assert!(
            plugin
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
    }

    #[test]
    fn scan_limiter_allows_two_and_bounds_a_waiting_third() {
        let limiter = Arc::new(ScanLimiter::default());
        let first = limiter
            .acquire(
                &ServiceCancellation::default(),
                Some(Duration::from_secs(1)),
            )
            .expect("first permit");
        let second = limiter
            .acquire(
                &ServiceCancellation::default(),
                Some(Duration::from_secs(1)),
            )
            .expect("second permit");
        let waiting = Arc::clone(&limiter);
        let started = Instant::now();
        let third = std::thread::spawn(move || {
            matches!(
                waiting.acquire(
                    &ServiceCancellation::default(),
                    Some(Duration::from_millis(30)),
                ),
                Err(ProviderSearchOutcome::TimedOut)
            )
        })
        .join()
        .expect("third waiter");
        assert!(third);
        assert!(started.elapsed() >= Duration::from_millis(20));
        drop(first);
        drop(second);
        assert!(
            limiter
                .acquire(
                    &ServiceCancellation::default(),
                    Some(Duration::from_secs(1))
                )
                .is_ok()
        );
    }

    #[test]
    #[ignore = "manual compressed provider performance baseline"]
    #[allow(clippy::too_many_lines)]
    fn benchmark_compressed_provider() {
        let directory = tempfile::tempdir().expect("tempdir");
        let config = config(directory.path());
        let session = SessionId::new();
        let plugin = CompressedSearch::default();
        let records = std::env::var("BCODE_COMPRESSED_SEARCH_BENCH_RECORDS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(256);
        assert!((1..=25_000).contains(&records));
        let records = (1..=records)
            .map(|sequence| {
                let sequence = u64::try_from(sequence).expect("bounded sequence");
                record(
                    session,
                    sequence,
                    &format!(
                        "repeated output line {sequence} searchable-token {}",
                        "context ".repeat(100)
                    ),
                )
            })
            .collect::<Vec<_>>();
        let normalized = records
            .iter()
            .map(|record| record.text.as_ref().map_or(0, String::len))
            .sum::<usize>();
        let started = Instant::now();
        let request = batch(session, records);
        let record_count = request.records.len();
        plugin
            .with_state(&config, |state| {
                apply_batch(state, &config, &request, &ServiceCancellation::default())
            })
            .expect("apply");
        let ingestion = started.elapsed();
        let request = query("searchable-token", TextMatchMode::Terms);
        let mut durations = Vec::new();
        for _ in 0..100 {
            let started = Instant::now();
            let response = plugin
                .with_state(&config, |state| {
                    step(state, &request, &ServiceCancellation::default())
                })
                .expect("scan");
            assert_eq!(response.hits.len(), 20);
            durations.push(started.elapsed().as_micros());
        }
        durations.sort_unstable();
        let mut cold_durations = Vec::new();
        for _ in 0..20 {
            plugin
                .with_state(&config, |state| {
                    state
                        .cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    Ok(())
                })
                .expect("clear cache");
            let started = Instant::now();
            let response = plugin
                .search(&config, &request, &ServiceCancellation::default())
                .expect("cold scan");
            assert_eq!(response.hits.len(), 20);
            cold_durations.push(started.elapsed().as_micros());
        }
        cold_durations.sort_unstable();
        let parallel_started = Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let response = plugin
                        .search(&config, &request, &ServiceCancellation::default())
                        .expect("parallel scan");
                    assert_eq!(response.hits.len(), 20);
                });
            }
        });
        let parallel_us = parallel_started.elapsed().as_micros();
        let compressed = plugin
            .with_state(&config, |state| {
                Ok(state
                    .manifest
                    .chunks
                    .iter()
                    .map(|chunk| chunk.compressed_bytes)
                    .sum::<u64>())
            })
            .expect("bytes");
        println!(
            "compressed_session_search_benchmark records={record_count} normalized_bytes={normalized} compressed_bytes={compressed} ratio_permille={} ingestion_us={} warm_query_p50_us={} warm_query_p95_us={} warm_query_p99_us={} cold_query_p50_us={} cold_query_p95_us={} cold_query_p99_us={} parallel_two_scan_us={parallel_us}",
            compressed * 1000 / normalized as u64,
            ingestion.as_micros(),
            durations[50],
            durations[95],
            durations[99],
            cold_durations[10],
            cold_durations[19],
            cold_durations[19]
        );
        assert!(compressed < normalized as u64 / 2);
    }
}
