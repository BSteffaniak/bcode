#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Optional Tantivy-backed session transcript search provider.
//!
//! This plugin indexes only bounded, normalized
//! [`SessionSearchRecord`](bcode_session_search::SessionSearchRecord) values delivered through
//! the versioned session-search service. It never opens or understands canonical Bcode session
//! storage.

mod ranking;
#[cfg(test)]
mod scan_tests;
mod storage;

use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::{ServiceCancellation, prelude::*};
use bcode_session_models::SessionId;
use bcode_session_search::contract::v1::SessionSearch;
use bcode_session_search::{
    ApplyBatchOutcome, ApplySearchRecordsRequest, ApplySearchRecordsResponse,
    BatchDeliveryClassification, CURRENT_NORMALIZATION_VERSION, CURRENT_SEARCH_POLICY_VERSION,
    CURRENT_SEARCH_RECORD_VERSION, ProviderSearchOutcome, PurgeSessionSearchRequest,
    RebuildSessionSearchRequest, RebuildSessionSearchResponse, RemoveSessionSearchRequest,
    SearchContentKind, SearchCursor, SearchExecutionKind, SearchFeature, SearchField,
    SearchOmission, SearchOmissionReason, SearchProviderState, SessionSearchCapabilities,
    SessionSearchHit, SessionSearchLocator, SessionSearchRequest, SessionSearchResponse,
    SessionSearchStatus, TextMatchMode, classify_batch_delivery, contract,
};
use bmux_plugin_sdk::OperationId;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use ranking::{Interruption, SearchTime, Timed};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tantivy::collector::TopDocs;
use tantivy::directory::MmapDirectory;
use tantivy::query::{
    BooleanQuery, EmptyQuery, FuzzyTermQuery, Occur, PhraseQuery, Query, QueryParser, RegexQuery,
    TermQuery, TermSetQuery,
};
use tantivy::schema::{
    FAST, Field, IndexRecordOption, STORED, STRING, Schema, TantivyDocument, TextFieldIndexing,
    TextOptions, Value,
};
use tantivy::tokenizer::{LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, Term};

const PLUGIN_ID: &str = "bcode.tantivy-session-search";
const INDEX_SCHEMA_VERSION: u16 = 2;
const TOKENIZER_VERSION: u16 = 1;
const DEFAULT_WRITER_MEMORY_BYTES: usize = 32 * 1024 * 1024;
const MIN_WRITER_MEMORY_BYTES: usize = 15 * 1024 * 1024;
const DEFAULT_QUOTA_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_PREVIEW_BYTES: usize = bcode_session_search::MAX_HIT_PREVIEW_BYTES;
const PURGE_CONFIRMATION: &str = "purge-bcode.tantivy-session-search";
const REBUILD_CONFIRMATION: &str = "rebuild-bcode.tantivy-session-search";
const CHECKPOINT_FILE: &str = "provider-state.json";
const REBUILD_MARKER_FILE: &str = "rebuild-in-progress";
const INDEX_DIRECTORY: &str = "index";
/// Words of this length and longer ones are left out of the index.
///
/// The limit keeps encoded data out. The default of Tantivy is 40, which is the length of a commit
/// hash. The index holds the longer words of a session since its records have projection revision 3.
const UNINDEXED_WORD_BYTES: usize = 256;
/// Words that the last word of a longer prefix search may stand for.
///
/// Each one is a search for a phrase, and keeps a reader open while a segment is searched.
const MAX_PREFIX_WORDS: usize = 1_000;
/// Minimum interval between engine open attempts after a failed open.
///
/// A failed open is remembered so status and ingestion stay bounded, but it is not permanent:
/// the most common failure on a shared state root is a transient `LockBusy` from another process
/// still holding the index writer lock, which resolves once that process exits.
const ENGINE_OPEN_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProviderConfig {
    storage_root: Option<PathBuf>,
    quota_bytes: u64,
    writer_memory_bytes: usize,
    sensitive_content: BTreeSet<SearchContentKind>,
    index_milestones: bool,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            storage_root: None,
            quota_bytes: DEFAULT_QUOTA_BYTES,
            writer_memory_bytes: DEFAULT_WRITER_MEMORY_BYTES,
            sensitive_content: BTreeSet::new(),
            index_milestones: true,
        }
    }
}

impl ProviderConfig {
    fn validate(&self) -> Result<(), ProviderError> {
        if self.quota_bytes == 0 {
            return Err(ProviderError::configuration(
                "quota_bytes must be greater than zero".to_owned(),
            ));
        }
        if self.writer_memory_bytes < MIN_WRITER_MEMORY_BYTES {
            return Err(ProviderError::configuration(format!(
                "writer_memory_bytes must be at least {MIN_WRITER_MEMORY_BYTES}"
            )));
        }
        if self.sensitive_content.iter().any(|kind| {
            matches!(
                kind,
                SearchContentKind::ShellOutput | SearchContentKind::ToolOutput
            )
        }) {
            return Err(ProviderError::configuration(
                "large shell/tool output is not supported by the transcript provider; enable a measured deep-search provider instead".to_owned(),
            ));
        }
        Ok(())
    }

    fn allowed_content(&self) -> BTreeSet<SearchContentKind> {
        let mut content = BTreeSet::from([
            SearchContentKind::SessionTitle,
            SearchContentKind::UserMessage,
            SearchContentKind::AssistantMessage,
            SearchContentKind::SystemMessage,
            SearchContentKind::ShellCommand,
            SearchContentKind::ToolError,
            SearchContentKind::Compaction,
        ]);
        content.extend(self.sensitive_content.iter().copied());
        if self.index_milestones {
            content.insert(SearchContentKind::Milestone);
        } else {
            content.remove(&SearchContentKind::Milestone);
        }
        content
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedProviderState {
    index_schema_version: u16,
    tokenizer_version: u16,
    record_schema_version: u16,
    normalization_version: u16,
    policy_version: u16,
    quota_bytes: u64,
    #[serde(default)]
    content_kinds: BTreeSet<SearchContentKind>,
    sessions: BTreeMap<SessionId, PersistedSessionState>,
    batch_digests: BTreeMap<String, String>,
    /// Canonical generations explicitly removed while stale ingestion may still be in flight.
    #[serde(default)]
    removed_sessions: BTreeMap<SessionId, Option<String>>,
}

impl PersistedProviderState {
    fn new(config: &ProviderConfig) -> Self {
        Self {
            index_schema_version: INDEX_SCHEMA_VERSION,
            tokenizer_version: TOKENIZER_VERSION,
            record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
            quota_bytes: config.quota_bytes,
            content_kinds: config.allowed_content(),
            sessions: BTreeMap::new(),
            batch_digests: BTreeMap::new(),
            removed_sessions: BTreeMap::new(),
        }
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), ProviderError> {
        if self.index_schema_version != INDEX_SCHEMA_VERSION
            || self.tokenizer_version != TOKENIZER_VERSION
            || self.record_schema_version != CURRENT_SEARCH_RECORD_VERSION
            || self.normalization_version != CURRENT_NORMALIZATION_VERSION
            || self.policy_version != CURRENT_SEARCH_POLICY_VERSION
        {
            return Err(ProviderError::incompatible(
                "provider state uses unsupported schema, tokenizer, normalization, or policy versions"
                    .to_owned(),
            ));
        }
        if self.quota_bytes != config.quota_bytes {
            return Err(ProviderError::incompatible(
                "configured quota differs from retained provider state; explicit rebuild is required"
                    .to_owned(),
            ));
        }
        if self.content_kinds != config.allowed_content() {
            return Err(ProviderError::incompatible(
                "configured content policy differs from retained provider state; explicit rebuild is required"
                    .to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSessionState {
    generation_fingerprint: String,
    canonical_tail_sequence: Option<u64>,
    indexed_through_sequence: u64,
    session_text_bytes: u64,
    content_kinds: BTreeSet<SearchContentKind>,
    record_count: u64,
    truncated_records: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum CommitMarker {
    ApplyBatch {
        version: u16,
        batch_id: String,
        operation_digest: String,
        session_id: SessionId,
        session: PersistedSessionState,
    },
    RemoveSession {
        version: u16,
        session_id: SessionId,
        #[serde(default)]
        expected_generation_fingerprint: Option<String>,
    },
}

impl CommitMarker {
    fn apply_to(&self, state: &mut PersistedProviderState) -> Result<(), ProviderError> {
        match self {
            Self::ApplyBatch {
                version,
                batch_id,
                operation_digest,
                session_id,
                session,
            } => {
                if *version != 1 {
                    return Err(ProviderError::incompatible(
                        "Tantivy commit marker uses an unsupported version".to_owned(),
                    ));
                }
                state.sessions.insert(*session_id, session.clone());
                state.removed_sessions.remove(session_id);
                state
                    .batch_digests
                    .insert(batch_id.clone(), operation_digest.clone());
            }
            Self::RemoveSession {
                version,
                session_id,
                expected_generation_fingerprint,
            } => {
                if *version != 1 {
                    return Err(ProviderError::incompatible(
                        "Tantivy commit marker uses an unsupported version".to_owned(),
                    ));
                }
                state.sessions.remove(session_id);
                state
                    .removed_sessions
                    .insert(*session_id, expected_generation_fingerprint.clone());
            }
        }
        Ok(())
    }
}

struct SearchEngine {
    root: PathBuf,
    index: Index,
    reader: IndexReader,
    writer: Mutex<IndexWriter>,
    fields: Fields,
    state: Mutex<PersistedProviderState>,
}

#[derive(Debug, Clone, Copy)]
struct Fields {
    record_id: Field,
    session_id: Field,
    sequence: Field,
    timestamp_ms: Field,
    content_kind: Field,
    matched_field: Field,
    text: Field,
    preview: Field,
    preview_truncated: Field,
    working_directory: Field,
    role: Field,
    tool_name: Field,
    tool_status: Field,
    provider: Field,
    model: Field,
    agent: Field,
    source: Field,
}

impl Fields {
    fn from_schema(schema: &Schema) -> Result<Self, ProviderError> {
        let field = |name| {
            schema
                .get_field(name)
                .map_err(|error| ProviderError::incompatible(error.to_string()))
        };
        Ok(Self {
            record_id: field("record_id")?,
            session_id: field("session_id")?,
            sequence: field("sequence")?,
            timestamp_ms: field("timestamp_ms")?,
            content_kind: field("content_kind")?,
            matched_field: field("matched_field")?,
            text: field("text")?,
            preview: field("preview")?,
            preview_truncated: field("preview_truncated")?,
            working_directory: field("working_directory")?,
            role: field("role")?,
            tool_name: field("tool_name")?,
            tool_status: field("tool_status")?,
            provider: field("provider")?,
            model: field("model")?,
            agent: field("agent")?,
            source: field("source")?,
        })
    }
}

enum EngineState {
    Uninitialized,
    Ready(Arc<SearchEngine>),
    Failed {
        error: ProviderError,
        failed_at: std::time::Instant,
    },
}

impl EngineState {
    fn failed(error: ProviderError) -> Self {
        Self::Failed {
            error,
            failed_at: std::time::Instant::now(),
        }
    }

    /// Close the index and wait for running merges, which would go on to write files.
    fn close_for_deletion(&mut self) {
        if let Self::Ready(engine) = std::mem::replace(self, Self::Uninitialized)
            && let Some(engine) = Arc::into_inner(engine)
            && let Ok(writer) = engine.writer.into_inner()
        {
            // A merge that failed has nothing left to write either.
            let _ = writer.wait_merging_threads();
        }
    }
}

#[derive(Debug, Clone)]
struct ProviderError {
    code: &'static str,
    message: String,
}

impl ProviderError {
    const fn configuration(message: String) -> Self {
        Self {
            code: "invalid_configuration",
            message,
        }
    }

    const fn incompatible(message: String) -> Self {
        Self {
            code: "incompatible_index",
            message,
        }
    }

    const fn invalid_request(message: String) -> Self {
        Self {
            code: "invalid_request",
            message,
        }
    }

    const fn unsupported(message: String) -> Self {
        Self {
            code: "unsupported_query",
            message,
        }
    }

    fn index(error: impl std::fmt::Display) -> Self {
        Self {
            code: "index_error",
            message: error.to_string(),
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

struct TantivySearch {
    lifecycle: RwLock<()>,
    engine: RwLock<EngineState>,
}

impl Default for TantivySearch {
    fn default() -> Self {
        Self {
            lifecycle: RwLock::new(()),
            engine: RwLock::new(EngineState::Uninitialized),
        }
    }
}

/// The provider: its index work reads and writes files, so it runs on its own runtime.
#[derive(Default)]
pub struct TantivySessionSearchPlugin {
    provider: Arc<TantivySearch>,
    runtime: RetainedRuntime,
}

impl Plugin for TantivySessionSearchPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn SessionSearch>();
    }

    /// Shut down the runtime, then release the open index; what is stored stays.
    ///
    /// # Errors
    ///
    /// Fails when the runtime does not shut down cleanly within five seconds, leaving the index
    /// open, or when a lock guarding the index is poisoned.
    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))?;
        self.provider.close()
    }
}

impl TantivySessionSearchPlugin {
    /// Run `work` with the call's validated settings.
    async fn run<T: Send + 'static>(
        &self,
        cx: &Call,
        operation: OperationId,
        work: impl FnOnce(&TantivySearch, &ProviderConfig, &ServiceCancellation) -> author::Result<T>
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

impl SessionSearch for TantivySessionSearchPlugin {
    /// The provider's advertised capabilities, with content kinds taken from its settings.
    ///
    /// # Errors
    ///
    /// Returns `unavailable` when the call did not arrive through the host, the host refuses it,
    /// or the runtime cannot run the work, and `invalid_configuration` when the settings cannot
    /// be read or are invalid. Every other operation of this provider can fail in these ways too.
    async fn capabilities(&self, cx: &Call) -> author::Result<contract::SessionSearchCapabilities> {
        self.run(cx, contract::OP_CAPABILITIES, |_, config, _| {
            Ok(capabilities(config).into())
        })
        .await
    }

    /// The provider's lifecycle status and coverage. With a storage root configured, this opens
    /// the index if needed, and a failed open is reported as a degraded status, not an error.
    ///
    /// # Errors
    ///
    /// Fails only in the ways common to every operation, listed on `capabilities`.
    async fn status(&self, cx: &Call) -> author::Result<contract::SessionSearchStatus> {
        self.run(cx, contract::OP_STATUS, |provider, config, _| {
            Ok(provider.status(config).into())
        })
        .await
    }

    /// Search the index with a bounded portable query.
    ///
    /// The requested order holds over all hits, and pages are cut from it. Time orders use the time
    /// of the event, then its sequence. Only hits in the order of relevance have a score.
    ///
    /// `Terms` text is parsed as Tantivy query syntax, where words are alternatives by default.
    /// `Prefix` finds the words of the text one after the other, where the last one may be the
    /// beginning of a longer word. `Regex` has to match a whole indexed word, which is lowercase.
    /// `Fuzzy` finds any word that differs in one letter at most. Words of 256 or
    /// more bytes are not indexed, so a search for one is refused.
    ///
    /// When `deadline_ms` is over, the step ends with `TimedOut`, the hits it has loaded and a
    /// cursor to go on. The time is checked before each match and each loaded hit; opening the index
    /// is not interrupted.
    ///
    /// # Errors
    ///
    /// Besides the errors common to every operation, listed on `capabilities`, returns:
    ///
    /// * `invalid_request` for a malformed request, or a cursor that is unreadable or comes from
    ///   another search. `limit` and `deadline_ms` may differ from those of the earlier request.
    ///   Query syntax and patterns that cannot be read are malformed too,
    /// * `unsupported_query` when the provider's capabilities do not cover the request, when it
    ///   filters by facts that no searched content carries together, when it
    ///   targets a match field other than title or text, when it looks for a word that is too long
    ///   to be indexed, or when a prefix stands for too many words,
    /// * `cancelled` when the call is cancelled,
    /// * `invalid_configuration` when the storage root is missing or unacceptable,
    /// * `incompatible_index` when a rebuild was interrupted or stored data is incompatible,
    /// * `index_error` when the index cannot be opened or read.
    ///
    /// For 30 seconds after a failed open, searching, `apply_batch` and `remove_session` return
    /// the same error without another try.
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

    /// Apply one idempotent bounded batch of derived records. An already applied batch ID is not
    /// applied again; the response reports a duplicate or conflicting duplicate.
    ///
    /// # Errors
    ///
    /// Besides the errors common to every operation, listed on `capabilities`, returns:
    ///
    /// * `invalid_request` for a malformed batch or one addressed to another provider,
    /// * `cancelled` when the call is cancelled before the commit,
    /// * `content_disabled` when a record's content kind is not enabled,
    /// * `stale_generation` when the session was removed or its generation changed,
    /// * `checkpoint_conflict` when the declared previous state differs from the retained one,
    /// * `quota_exceeded` when the batch would take the index over its quota,
    /// * `invalid_configuration` when the storage root is missing or unacceptable,
    /// * `incompatible_index` when a rebuild was interrupted or stored data is incompatible,
    /// * `index_error` when the index or provider state cannot be opened or written. The batch
    ///   may already be committed to the index by then.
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

    /// Remove one session's derived records, and reject later ingestion of the named generation,
    /// or of every generation when none is named.
    ///
    /// # Errors
    ///
    /// Besides the errors common to every operation, listed on `capabilities`, returns:
    ///
    /// * `generation_conflict` when the retained session has a generation other than the named
    ///   one,
    /// * `invalid_configuration` when the storage root is missing or unacceptable,
    /// * `incompatible_index` when a rebuild was interrupted or stored data is incompatible,
    /// * `index_error` when the index or provider state cannot be opened or written.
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

    /// Delete the files that this provider made, and then the empty storage root. When none is
    /// configured, that is the state root the host manages for this plugin; without either, this
    /// does nothing.
    ///
    /// # Errors
    ///
    /// Besides the errors common to every operation, listed on `capabilities`, returns:
    ///
    /// * `confirmation_required` unless the request names this provider and carries the
    ///   confirmation `purge-bcode.tantivy-session-search`,
    /// * `invalid_configuration` when the storage root is unacceptable or holds anything that this
    ///   provider did not make; nothing is deleted then,
    /// * `index_error` when the storage root cannot be inspected,
    /// * `purge_failed` when it cannot be deleted.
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

    /// Delete the files that this provider made in the storage root and create an empty index there.
    /// Records have to be ingested again.
    ///
    /// # Errors
    ///
    /// Besides the errors common to every operation, listed on `capabilities`, returns:
    ///
    /// * `confirmation_required` unless the request names this provider and carries the
    ///   confirmation `rebuild-bcode.tantivy-session-search`,
    /// * `invalid_configuration` when the storage root is missing, unacceptable, or holds anything
    ///   that this provider did not make; nothing is deleted then,
    /// * `rebuild_failed` when the old data cannot be deleted or the rebuild marker cannot be
    ///   written or removed,
    /// * `index_error` or `incompatible_index` when the storage root cannot be inspected or the
    ///   new index cannot be opened.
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

impl TantivySearch {
    /// Release the open index; what is stored stays.
    fn close(&self) -> author::Result<()> {
        let _lifecycle = self
            .lifecycle
            .write()
            .map_err(|_| author::Error::failed("search lifecycle lock unavailable"))?;
        let mut engine = self
            .engine
            .write()
            .map_err(|_| author::Error::failed("search engine lock unavailable"))?;
        // The host drains admitted invocations before deactivation. Dropping this
        // instance's engine releases its writer without purging durable state.
        *engine = EngineState::Uninitialized;
        drop(engine);
        Ok(())
    }

    fn status(&self, config: &ProviderConfig) -> SessionSearchStatus {
        let _lifecycle = self
            .lifecycle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut response = empty_status(config);
        if let Some(configured_root) = &config.storage_root
            && let Ok(root) = confined_storage_root(configured_root)
            && root.join(REBUILD_MARKER_FILE).is_file()
        {
            response.state = SearchProviderState::Rebuilding;
            response.index_bytes = directory_size(&root.join(INDEX_DIRECTORY));
            return response;
        }
        if config.storage_root.is_some()
            && let Err(error) = self.ready_engine(config)
        {
            response.state = SearchProviderState::Degraded;
            response.degraded_reason = Some(bounded_message(&error.to_string()));
            return response;
        }
        let guard = self
            .engine
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*guard {
            EngineState::Uninitialized => {
                if config.storage_root.is_none() {
                    response.state = SearchProviderState::Disabled;
                }
            }
            EngineState::Ready(engine) => {
                let state = engine
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                response.index_bytes = directory_size(&engine.root.join(INDEX_DIRECTORY));
                response.document_count = state.sessions.values().fold(0_u64, |total, session| {
                    total.saturating_add(session.record_count)
                });
                response.coverage = state
                    .sessions
                    .iter()
                    .map(
                        |(session_id, session)| bcode_session_search::SessionSearchCoverage {
                            generation: bcode_session_search::SearchCanonicalGeneration {
                                session_id: *session_id,
                                fingerprint: session.generation_fingerprint.clone(),
                                last_sequence: session.canonical_tail_sequence,
                            },
                            content_kinds: session.content_kinds.clone(),
                            indexed_through_sequence: Some(session.indexed_through_sequence),
                            complete: session
                                .canonical_tail_sequence
                                .is_some_and(|tail| tail == session.indexed_through_sequence),
                            indexed_text_bytes: session.session_text_bytes,
                            skipped_records: 0,
                            truncated_records: session.truncated_records,
                            exclusions: Vec::new(),
                        },
                    )
                    .collect();
            }
            EngineState::Failed { error, .. } => {
                response.state = SearchProviderState::Degraded;
                response.degraded_reason = Some(bounded_message(&error.message));
            }
        }
        drop(guard);
        response
    }

    fn search(
        &self,
        config: &ProviderConfig,
        request: &SessionSearchRequest,
        cancellation: &ServiceCancellation,
    ) -> author::Result<SessionSearchResponse> {
        let time = SearchTime::start(request.deadline_ms, cancellation);
        self.search_within(config, request, &time)
    }

    fn search_within(
        &self,
        config: &ProviderConfig,
        request: &SessionSearchRequest,
        time: &Arc<SearchTime>,
    ) -> author::Result<SessionSearchResponse> {
        let _lifecycle = self
            .lifecycle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(error) = request.validate() {
            return Err(author::Error::service("invalid_request", error.to_string()));
        }
        if let Err(error) = capabilities(config).supports_request(request) {
            return Err(author::Error::service(
                "unsupported_query",
                error.to_string(),
            ));
        }
        refuse_unanswerable_filters(request, config)?;
        let position = decode_search_position(request)?;
        if time.interruption() == Some(Interruption::Cancelled) {
            return Err(author::Error::service(
                "cancelled",
                "search cancelled before execution",
            ));
        }
        let engine = self.ready_engine(config)?;
        let query = build_query(&engine, request, time)?;
        let searcher = engine.reader.searcher();
        let view = index_view(&searcher);
        let SearchPosition {
            offset,
            view: first_view,
        } = position.unwrap_or_else(|| SearchPosition {
            offset: 0,
            view: view.clone(),
        });
        // Results are counted in the requested order. Other documents change that order, so a result
        // can have moved to a step that is already done.
        let index_changed = first_view != view;
        let page = TopDocs::with_limit(request.limit.saturating_add(1)).and_offset(offset);
        let ranked = ranking::rank(
            &searcher,
            query,
            request.sort,
            engine.fields.session_id,
            page,
            time,
        )?;
        let (ranked, mut interruption) = match ranked {
            Ok(ranked) => (ranked, None),
            Err(interruption) => (Vec::new(), Some(interruption)),
        };
        let mut hits = Vec::with_capacity(ranked.len().min(request.limit));
        for (rank, (score, address)) in ranked.iter().take(request.limit).enumerate() {
            // A step whose results are chosen returns one of them at least, so that it gets further.
            interruption = time
                .interruption()
                .filter(|reason| rank > 0 || *reason == Interruption::Cancelled);
            if interruption.is_some() {
                break;
            }
            let document = searcher
                .doc::<TantivyDocument>(*address)
                .map_err(ProviderError::index)?;
            hits.push(document_hit(engine.fields, &document, rank, *score)?);
        }
        if interruption == Some(Interruption::Cancelled) {
            return Err(author::Error::service("cancelled", "search cancelled"));
        }
        let timed_out = interruption.is_some();
        let next_cursor = (timed_out || ranked.len() > hits.len()).then(|| SearchCursor {
            provider_id: PLUGIN_ID.to_owned(),
            query_fingerprint: search_query_fingerprint(request),
            value: format!("{}:{first_view}", offset.saturating_add(hits.len())),
        });
        Ok(SessionSearchResponse {
            provider_id: PLUGIN_ID.to_owned(),
            outcome: if timed_out {
                ProviderSearchOutcome::TimedOut
            } else {
                ProviderSearchOutcome::Complete
            },
            hits,
            next_cursor,
            query_complete: !timed_out,
            coverage_complete: !index_changed
                && coverage_complete_for_request(engine.as_ref(), request),
            searched_content: requested_content(request, config),
            excluded_content: Vec::new(),
            message: timed_out.then(|| "search deadline reached".to_owned()),
            progress: None,
            omissions: index_changed
                .then_some(SearchOmission {
                    reason: SearchOmissionReason::IndexChanged,
                    count: 1,
                })
                .into_iter()
                .collect(),
        })
    }

    #[allow(clippy::too_many_lines)]
    fn apply_batch(
        &self,
        config: &ProviderConfig,
        request: &ApplySearchRecordsRequest,
        cancellation: &ServiceCancellation,
    ) -> author::Result<ApplySearchRecordsResponse> {
        let _lifecycle = self
            .lifecycle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if request.provider_id != PLUGIN_ID {
            return Err(author::Error::service(
                "invalid_request",
                "provider identity mismatch",
            ));
        }
        if let Err(error) = request.validate() {
            return Err(author::Error::service("invalid_request", error.to_string()));
        }
        if cancellation.is_cancelled() {
            return Err(author::Error::service(
                "cancelled",
                "ingestion cancelled before execution",
            ));
        }
        let allowed = config.allowed_content();
        if request
            .records
            .iter()
            .any(|record| !allowed.contains(&record.content_kind))
        {
            return Err(author::Error::service(
                "content_disabled",
                "ingestion batch contains content disabled by provider policy",
            ));
        }
        let engine = self.ready_engine(config)?;
        let mut state = engine
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .removed_sessions
            .get(&request.generation.session_id)
            .is_some_and(|removed_generation| {
                removed_generation
                    .as_ref()
                    .is_none_or(|generation| generation == &request.generation.fingerprint)
            })
        {
            return Err(author::Error::service(
                "stale_generation",
                "canonical session was removed; stale ingestion is rejected",
            ));
        }
        let last_sequence = request.indexed_through_sequence.unwrap_or_else(|| {
            request
                .records
                .last()
                .map_or(0, |record| record.locator.sequence)
        });
        let classification = classify_batch_delivery(
            request,
            state
                .batch_digests
                .get(&request.batch_id)
                .map(String::as_str),
        );
        let operation_digest = match classification {
            BatchDeliveryClassification::Duplicate { .. } => {
                return Ok(ApplySearchRecordsResponse {
                    batch_id: request.batch_id.clone(),
                    outcome: ApplyBatchOutcome::Duplicate,
                    applied_records: 0,
                    indexed_through_sequence: last_sequence,
                });
            }
            BatchDeliveryClassification::ConflictingDuplicate { .. } => {
                return Ok(ApplySearchRecordsResponse {
                    batch_id: request.batch_id.clone(),
                    outcome: ApplyBatchOutcome::ConflictingDuplicate,
                    applied_records: 0,
                    indexed_through_sequence: last_sequence,
                });
            }
            BatchDeliveryClassification::New { operation_digest } => operation_digest,
        };
        if let Some(existing) = state.sessions.get(&request.generation.session_id) {
            if existing.generation_fingerprint != request.generation.fingerprint {
                return Err(author::Error::service(
                    "stale_generation",
                    "canonical generation changed; explicit rebuild is required",
                ));
            }
            if existing.indexed_through_sequence != request.expected_previous_sequence.unwrap_or(0)
                || existing.session_text_bytes != request.expected_previous_session_text_bytes
            {
                return Err(author::Error::service(
                    "checkpoint_conflict",
                    "batch checkpoint does not match retained provider state",
                ));
            }
        } else if request.expected_previous_sequence.is_some()
            || request.expected_previous_session_text_bytes != 0
        {
            return Err(author::Error::service(
                "checkpoint_conflict",
                "initial batch declares non-empty previous provider state",
            ));
        }
        let estimated_bytes = request.records.iter().fold(0_u64, |total, record| {
            total.saturating_add(record.indexed_bytes)
        });
        let current_bytes = directory_size(&engine.root.join(INDEX_DIRECTORY));
        if current_bytes.saturating_add(estimated_bytes) > config.quota_bytes {
            return Err(author::Error::service(
                "quota_exceeded",
                "provider storage quota exceeded",
            ));
        }
        let mut writer = engine
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in &request.records {
            if cancellation.is_cancelled() {
                let _ = writer.rollback();
                return Err(author::Error::service(
                    "cancelled",
                    "ingestion cancelled before commit",
                ));
            }
            writer.delete_term(Term::from_field_text(
                engine.fields.record_id,
                &provider_document_id(record.locator.session_id, &record.record_id),
            ));
            let document = record_document(engine.fields, record);
            if let Err(error) = writer.add_document(document) {
                let _ = writer.rollback();
                return Err(ProviderError::index(error).into());
            }
        }
        let batch_text_bytes = request.records.iter().fold(0_u64, |total, record| {
            total.saturating_add(record.normalized_bytes)
        });
        let session = state
            .sessions
            .get(&request.generation.session_id)
            .cloned()
            .unwrap_or_else(|| PersistedSessionState {
                generation_fingerprint: request.generation.fingerprint.clone(),
                canonical_tail_sequence: request.generation.last_sequence,
                indexed_through_sequence: 0,
                session_text_bytes: 0,
                content_kinds: BTreeSet::new(),
                record_count: 0,
                truncated_records: 0,
            });
        let mut session = session;
        session.indexed_through_sequence = last_sequence;
        session.canonical_tail_sequence = request.generation.last_sequence;
        session.session_text_bytes = session.session_text_bytes.saturating_add(batch_text_bytes);
        session
            .content_kinds
            .extend(request.records.iter().map(|record| record.content_kind));
        session.record_count = session
            .record_count
            .saturating_add(u64::try_from(request.records.len()).unwrap_or(u64::MAX));
        session.truncated_records = session.truncated_records.saturating_add(
            u64::try_from(
                request
                    .records
                    .iter()
                    .filter(|record| record.truncated)
                    .count(),
            )
            .unwrap_or(u64::MAX),
        );
        let marker = CommitMarker::ApplyBatch {
            version: 1,
            batch_id: request.batch_id.clone(),
            operation_digest,
            session_id: request.generation.session_id,
            session,
        };
        let marker_payload = match serde_json::to_string(&marker) {
            Ok(payload) => payload,
            Err(error) => {
                let _ = writer.rollback();
                return Err(ProviderError::index(error).into());
            }
        };
        let mut prepared = match writer.prepare_commit() {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = writer.rollback();
                return Err(ProviderError::index(error).into());
            }
        };
        prepared.set_payload(&marker_payload);
        if let Err(error) = prepared.commit() {
            let _ = writer.rollback();
            return Err(ProviderError::index(error).into());
        }
        engine.reader.reload().map_err(ProviderError::index)?;
        marker.apply_to(&mut state)?;
        persist_state(&engine.root, &state)?;
        drop(state);
        drop(writer);
        Ok(ApplySearchRecordsResponse {
            batch_id: request.batch_id.clone(),
            outcome: ApplyBatchOutcome::Applied,
            applied_records: request.records.len(),
            indexed_through_sequence: last_sequence,
        })
    }

    fn remove_session(
        &self,
        config: &ProviderConfig,
        request: &RemoveSessionSearchRequest,
    ) -> author::Result<()> {
        let _lifecycle = self
            .lifecycle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let engine = self.ready_engine(config)?;
        let mut state = engine
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(expected) = &request.expected_generation_fingerprint
            && state
                .sessions
                .get(&request.session_id)
                .is_some_and(|session| &session.generation_fingerprint != expected)
        {
            return Err(author::Error::service(
                "generation_conflict",
                "session generation does not match remove request",
            ));
        }
        let mut writer = engine
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writer.delete_term(Term::from_field_text(
            engine.fields.session_id,
            &request.session_id.to_string(),
        ));
        let marker = CommitMarker::RemoveSession {
            version: 1,
            session_id: request.session_id,
            expected_generation_fingerprint: request.expected_generation_fingerprint.clone(),
        };
        let marker_payload = match serde_json::to_string(&marker) {
            Ok(payload) => payload,
            Err(error) => {
                let _ = writer.rollback();
                return Err(ProviderError::index(error).into());
            }
        };
        let mut prepared = match writer.prepare_commit() {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = writer.rollback();
                return Err(ProviderError::index(error).into());
            }
        };
        prepared.set_payload(&marker_payload);
        if let Err(error) = prepared.commit() {
            let _ = writer.rollback();
            return Err(ProviderError::index(error).into());
        }
        engine.reader.reload().map_err(ProviderError::index)?;
        marker.apply_to(&mut state)?;
        persist_state(&engine.root, &state)?;
        drop(state);
        drop(writer);
        Ok(())
    }

    fn rebuild(
        &self,
        config: &ProviderConfig,
        request: &RebuildSessionSearchRequest,
    ) -> author::Result<RebuildSessionSearchResponse> {
        if request.provider_id != PLUGIN_ID || request.confirmation != REBUILD_CONFIRMATION {
            return Err(author::Error::service(
                "confirmation_required",
                format!("rebuild requires exact confirmation '{REBUILD_CONFIRMATION}'"),
            ));
        }
        let Some(configured_root) = &config.storage_root else {
            return Err(author::Error::service(
                "invalid_configuration",
                "provider storage_root is not configured",
            ));
        };
        let _lifecycle = self
            .lifecycle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = confined_storage_root(configured_root)?;
        let mut guard = self
            .engine
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        storage::own_files(&root)?;
        guard.close_for_deletion();
        // The marker comes first, so that an interruption cannot leave a part of the old index.
        let marker = root.join(REBUILD_MARKER_FILE);
        if let Err(error) = std::fs::create_dir_all(&root)
            .and_then(|()| std::fs::write(&marker, b"rebuild in progress\n"))
        {
            return Err(author::Error::service("rebuild_failed", error.to_string()));
        }
        storage::delete_own_files(&root, Some(&marker))
            .map_err(|error| author::Error::service("rebuild_failed", error.message))?;
        match SearchEngine::open(root, config) {
            Ok(engine) => {
                if let Err(error) = std::fs::remove_file(&marker) {
                    *guard = EngineState::failed(ProviderError::index(&error));
                    drop(guard);
                    return Err(author::Error::service("rebuild_failed", error.to_string()));
                }
                *guard = EngineState::Ready(Arc::new(engine));
                drop(guard);
                Ok(RebuildSessionSearchResponse {
                    provider_id: PLUGIN_ID.to_owned(),
                    record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                    normalization_version: CURRENT_NORMALIZATION_VERSION,
                    policy_version: CURRENT_SEARCH_POLICY_VERSION,
                })
            }
            Err(error) => {
                *guard = EngineState::failed(error.clone());
                drop(guard);
                Err(error.into())
            }
        }
    }

    fn purge(
        &self,
        config: &ProviderConfig,
        request: &PurgeSessionSearchRequest,
    ) -> author::Result<()> {
        if request.provider_id != PLUGIN_ID || request.confirmation != PURGE_CONFIRMATION {
            return Err(author::Error::service(
                "confirmation_required",
                format!("purge requires exact confirmation '{PURGE_CONFIRMATION}'"),
            ));
        }
        let Some(root) = &config.storage_root else {
            return Ok(());
        };
        let _lifecycle = self
            .lifecycle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = confined_storage_root(root)?;
        storage::own_files(&root)?;
        self.engine
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .close_for_deletion();
        storage::delete_own_files(&root, None)
            .and_then(|()| storage::remove_empty_directory(&root))
            .map_err(|error| author::Error::service("purge_failed", error.message))
    }

    fn ready_engine(&self, config: &ProviderConfig) -> Result<Arc<SearchEngine>, ProviderError> {
        let root = config.storage_root.as_ref().ok_or_else(|| {
            ProviderError::configuration("provider storage_root is not configured".to_owned())
        })?;
        let root = confined_storage_root(root)?;
        if root.join(REBUILD_MARKER_FILE).is_file() {
            return Err(ProviderError::incompatible(
                "provider rebuild was interrupted; retry explicit rebuild".to_owned(),
            ));
        }
        let mut guard = self
            .engine
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let should_open = match &*guard {
            EngineState::Uninitialized => true,
            EngineState::Failed { failed_at, .. } => {
                failed_at.elapsed() >= ENGINE_OPEN_RETRY_COOLDOWN
            }
            EngineState::Ready(_) => false,
        };
        if should_open {
            match SearchEngine::open(root, config) {
                Ok(engine) => *guard = EngineState::Ready(Arc::new(engine)),
                Err(error) => {
                    *guard = EngineState::failed(error.clone());
                    return Err(error);
                }
            }
        }
        match &*guard {
            EngineState::Ready(engine) => Ok(Arc::clone(engine)),
            EngineState::Failed { error, .. } => Err(error.clone()),
            EngineState::Uninitialized => Err(ProviderError::index(
                "provider initialization did not reach a terminal state",
            )),
        }
    }
}

impl SearchEngine {
    fn open(root: PathBuf, config: &ProviderConfig) -> Result<Self, ProviderError> {
        let index_dir = root.join(INDEX_DIRECTORY);
        if !index_dir.join("meta.json").exists() {
            storage::own_files(&root)?;
        }
        std::fs::create_dir_all(&index_dir).map_err(ProviderError::index)?;
        let schema = build_schema();
        let directory = MmapDirectory::open(&index_dir).map_err(ProviderError::index)?;
        let index =
            Index::open_or_create(directory, schema.clone()).map_err(ProviderError::index)?;
        if index.schema() != schema {
            return Err(ProviderError::incompatible(
                "Tantivy schema changed; explicit rebuild is required".to_owned(),
            ));
        }
        // The schema refers to it by the name of the default tokenizer of Tantivy.
        index.tokenizers().register(
            "default",
            TextAnalyzer::builder(SimpleTokenizer::default())
                .filter(RemoveLongFilter::limit(UNINDEXED_WORD_BYTES))
                .filter(LowerCaser)
                .build(),
        );
        let fields = Fields::from_schema(&schema)?;
        let writer = index
            .writer::<TantivyDocument>(config.writer_memory_bytes)
            .map_err(ProviderError::index)?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(ProviderError::index)?;
        let mut state = load_state(&root, config)?;
        reconcile_commit_marker(&index, &root, &mut state)?;
        Ok(Self {
            root,
            index,
            reader,
            writer: Mutex::new(writer),
            fields,
            state: Mutex::new(state),
        })
    }
}

fn build_schema() -> Schema {
    let mut builder = Schema::builder();
    let text_indexing = TextFieldIndexing::default()
        .set_tokenizer("default")
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let text_options = TextOptions::default()
        .set_indexing_options(text_indexing)
        .set_stored();
    builder.add_text_field("record_id", STRING | STORED);
    builder.add_text_field("session_id", STRING | STORED);
    builder.add_u64_field("sequence", FAST | STORED);
    builder.add_u64_field("timestamp_ms", FAST | STORED);
    builder.add_text_field("content_kind", STRING | STORED);
    builder.add_text_field("matched_field", STRING | STORED);
    builder.add_text_field("text", text_options);
    builder.add_text_field("preview", STORED);
    builder.add_u64_field("preview_truncated", FAST | STORED);
    for field in [
        "working_directory",
        "role",
        "tool_name",
        "tool_status",
        "provider",
        "model",
        "agent",
        "source",
    ] {
        builder.add_text_field(field, STRING | STORED);
    }
    builder.build()
}

fn provider_document_id(session_id: SessionId, record_id: &str) -> String {
    format!("{session_id}:{record_id}")
}

fn record_document(
    fields: Fields,
    record: &bcode_session_search::SessionSearchRecord,
) -> TantivyDocument {
    let mut document = TantivyDocument::default();
    document.add_text(
        fields.record_id,
        provider_document_id(record.locator.session_id, &record.record_id),
    );
    document.add_text(fields.session_id, record.locator.session_id.to_string());
    document.add_u64(fields.sequence, record.locator.sequence);
    document.add_u64(fields.timestamp_ms, record.timestamp_ms);
    document.add_text(fields.content_kind, content_kind_name(record.content_kind));
    document.add_text(
        fields.matched_field,
        field_name(record.field.unwrap_or(SearchField::Text)),
    );
    if let Some(text) = &record.text {
        document.add_text(fields.text, text);
        let (preview, preview_truncated) = bounded_preview(text);
        document.add_text(fields.preview, preview);
        document.add_u64(fields.preview_truncated, u64::from(preview_truncated));
    }
    for (key, field) in attribute_fields(fields) {
        if let Some(value) = record.attributes.get(key) {
            document.add_text(field, value);
        }
    }
    document
}

const fn attribute_fields(fields: Fields) -> [(&'static str, Field); 8] {
    [
        ("working_directory", fields.working_directory),
        ("role", fields.role),
        ("tool_name", fields.tool_name),
        ("tool_status", fields.tool_status),
        ("provider", fields.provider),
        ("model", fields.model),
        ("agent", fields.agent),
        ("source", fields.source),
    ]
}

/// Refuse filters on facts that no searched record carries, instead of finding nothing.
fn refuse_unanswerable_filters(
    request: &SessionSearchRequest,
    config: &ProviderConfig,
) -> Result<(), ProviderError> {
    let allowed = config.allowed_content();
    let mut role_content = request.filters.roles.iter().map(|role| role.content_kind());
    if let Some(kind) = role_content.find(|kind| !allowed.contains(kind)) {
        return Err(ProviderError::unsupported(format!(
            "the role filter asks for {}, which this provider does not index",
            kind.plain_name()
        )));
    }
    let searched = requested_content(request, config).into_iter().collect();
    bcode_session_search::projection::unanswerable_filters(&request.filters, &searched)
        .map_or(Ok(()), |reason| Err(ProviderError::unsupported(reason)))
}

fn build_query(
    engine: &SearchEngine,
    request: &SessionSearchRequest,
    time: &Arc<SearchTime>,
) -> Result<Box<dyn Query>, ProviderError> {
    let query = build_text_query(engine, &request.query, time)?;
    let mut clauses = vec![(Occur::Must, query)];
    add_set_filter(
        &mut clauses,
        engine.fields.session_id,
        request.filters.session_ids.iter().map(ToString::to_string),
    );
    add_set_filter(
        &mut clauses,
        engine.fields.content_kind,
        request
            .filters
            .content_kinds
            .iter()
            .copied()
            .map(content_kind_name),
    );
    add_exact_filter(
        &mut clauses,
        engine.fields.working_directory,
        request
            .filters
            .working_directory
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
    );
    add_set_filter(
        &mut clauses,
        engine.fields.role,
        request.filters.roles.iter().map(|role| role.name()),
    );
    for (field, values) in [
        (engine.fields.tool_name, &request.filters.tool_names),
        (engine.fields.tool_status, &request.filters.tool_statuses),
        (engine.fields.provider, &request.filters.providers),
        (engine.fields.model, &request.filters.models),
        (engine.fields.agent, &request.filters.agents),
        (engine.fields.source, &request.filters.sources),
    ] {
        add_set_filter(&mut clauses, field, values.iter().cloned());
    }
    if request.filters.after_timestamp_ms.is_some() || request.filters.before_timestamp_ms.is_some()
    {
        use std::ops::Bound::{Included, Unbounded};
        let lower = request
            .filters
            .after_timestamp_ms
            .map_or(Unbounded, |value| {
                Included(Term::from_field_u64(engine.fields.timestamp_ms, value))
            });
        let upper = request
            .filters
            .before_timestamp_ms
            .map_or(Unbounded, |value| {
                Included(Term::from_field_u64(engine.fields.timestamp_ms, value))
            });
        clauses.push((
            Occur::Must,
            Box::new(tantivy::query::RangeQuery::new(lower, upper)),
        ));
    }
    Ok(Box::new(BooleanQuery::new(clauses)))
}

fn build_text_query(
    engine: &SearchEngine,
    query: &bcode_session_search::SessionSearchQuery,
    time: &Arc<SearchTime>,
) -> Result<Box<dyn Query>, ProviderError> {
    use bcode_session_search::SessionSearchQuery;
    match query {
        SessionSearchQuery::Text { text, mode, fields } => {
            if fields
                .iter()
                .any(|field| !matches!(field, SearchField::Title | SearchField::Text))
            {
                return Err(ProviderError::unsupported(
                    "this provider supports title and text match fields".to_owned(),
                ));
            }
            let text_query = build_match_query(engine, text, *mode, time)?;
            if fields.is_empty() {
                return Ok(text_query);
            }
            Ok(Box::new(BooleanQuery::intersection(vec![
                text_query,
                Box::new(TermSetQuery::new(
                    fields
                        .iter()
                        .map(|field| {
                            Term::from_field_text(engine.fields.matched_field, field_name(*field))
                        })
                        .collect::<Vec<_>>(),
                )),
            ])))
        }
        SessionSearchQuery::And { clauses } => Ok(Box::new(BooleanQuery::intersection(
            clauses
                .iter()
                .map(|clause| build_text_query(engine, clause, time))
                .collect::<Result<Vec<_>, _>>()?,
        ))),
        SessionSearchQuery::Or { clauses } => Ok(Box::new(BooleanQuery::union(
            clauses
                .iter()
                .map(|clause| build_text_query(engine, clause, time))
                .collect::<Result<Vec<_>, _>>()?,
        ))),
        SessionSearchQuery::Not { clause } => Ok(Box::new(BooleanQuery::new(vec![
            (Occur::Must, Box::new(tantivy::query::AllQuery)),
            (Occur::MustNot, build_text_query(engine, clause, time)?),
        ]))),
    }
}

fn build_match_query(
    engine: &SearchEngine,
    text: &str,
    mode: TextMatchMode,
    time: &Arc<SearchTime>,
) -> Result<Box<dyn Query>, ProviderError> {
    let invalid = |error: &dyn std::fmt::Display| ProviderError::invalid_request(error.to_string());
    let field = engine.fields.text;
    if mode != TextMatchMode::Regex
        && let Some(word) = text
            .split(|character: char| !character.is_alphanumeric())
            .find(|word| word.len() >= UNINDEXED_WORD_BYTES)
    {
        return Err(ProviderError::unsupported(format!(
            "words of {UNINDEXED_WORD_BYTES} or more bytes are not indexed; leave out '{word}'"
        )));
    }
    match mode {
        TextMatchMode::Terms => {
            return QueryParser::for_index(&engine.index, vec![field])
                .parse_query(text)
                .map_err(|error| invalid(&error));
        }
        TextMatchMode::Regex => {
            return match RegexQuery::from_pattern(text, field) {
                Ok(query) => Ok(Box::new(query)),
                Err(error) => Err(invalid(&error)),
            };
        }
        TextMatchMode::Phrase | TextMatchMode::Prefix | TextMatchMode::Fuzzy => {}
    }
    let mut words = Vec::new();
    engine
        .index
        .tokenizer_for_field(field)
        .map_err(ProviderError::index)?
        .token_stream(text)
        .process(&mut |token| words.push((token.position, token.text.clone())));
    let mut terms = words
        .iter()
        .map(|(position, word)| (*position, Term::from_field_text(field, word)))
        .collect::<Vec<_>>();
    let Some((_, last_word)) = words.last() else {
        return Ok(Box::new(EmptyQuery));
    };
    Ok(match mode {
        TextMatchMode::Fuzzy => Box::new(BooleanQuery::union(
            terms
                .into_iter()
                .map(|(_, term)| Box::new(FuzzyTermQuery::new(term, 1, true)) as Box<dyn Query>)
                .collect(),
        )),
        // Words consist of letters and digits, so none has a meaning of its own in a pattern.
        TextMatchMode::Prefix if words.len() == 1 => Box::new(
            RegexQuery::from_pattern(&format!("{last_word}.*"), field)
                .map_err(ProviderError::index)?,
        ),
        TextMatchMode::Prefix => {
            let Some(endings) = words_with_prefix(engine, last_word)? else {
                return Err(ProviderError::unsupported(format!(
                    "more than {MAX_PREFIX_WORDS} indexed words begin with '{last_word}'; type more of the last word"
                )));
            };
            // Tantivy's own query compares each document that has the first words with every ending,
            // without a chance to stop. A phrase starts from its rarest word instead.
            let last = terms.len() - 1;
            let phrases = endings.iter().map(|ending| {
                terms[last].1 = Term::from_field_text(field, ending);
                let phrase = PhraseQuery::new_with_offset(terms.clone());
                Box::new(Timed::new(Box::new(phrase), time)) as Box<dyn Query>
            });
            Box::new(BooleanQuery::union(phrases.collect()))
        }
        _ if terms.len() == 1 => Box::new(TermQuery::new(
            terms.remove(0).1,
            IndexRecordOption::WithFreqs,
        )),
        _ => Box::new(PhraseQuery::new_with_offset(terms)),
    })
}

/// List the indexed words that begin with `prefix`, or `None` when there are too many.
fn words_with_prefix(
    engine: &SearchEngine,
    prefix: &str,
) -> Result<Option<BTreeSet<String>>, ProviderError> {
    let mut found = BTreeSet::new();
    for segment in engine.reader.searcher().segment_readers() {
        let index = segment
            .inverted_index(engine.fields.text)
            .map_err(ProviderError::index)?;
        let mut words = index
            .terms()
            .range()
            .ge(prefix)
            .into_stream()
            .map_err(ProviderError::index)?;
        while words.advance() && words.key().starts_with(prefix.as_bytes()) {
            found.insert(String::from_utf8_lossy(words.key()).into_owned());
            if found.len() > MAX_PREFIX_WORDS {
                return Ok(None);
            }
        }
    }
    Ok(Some(found))
}

fn add_set_filter<T>(clauses: &mut Vec<(Occur, Box<dyn Query>)>, field: Field, values: T)
where
    T: IntoIterator,
    T::Item: AsRef<str>,
{
    let terms = values
        .into_iter()
        .map(|value| Term::from_field_text(field, value.as_ref()))
        .collect::<Vec<_>>();
    if !terms.is_empty() {
        clauses.push((Occur::Must, Box::new(TermSetQuery::new(terms))));
    }
}

fn add_exact_filter(
    clauses: &mut Vec<(Occur, Box<dyn Query>)>,
    field: Field,
    value: Option<String>,
) {
    if let Some(value) = value {
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(
                Term::from_field_text(field, &value),
                IndexRecordOption::Basic,
            )),
        ));
    }
}

fn document_hit(
    fields: Fields,
    document: &TantivyDocument,
    rank: usize,
    score: Option<f32>,
) -> Result<SessionSearchHit, ProviderError> {
    let string = |field, name| {
        document
            .get_first(field)
            .and_then(|value| value.as_value().as_str())
            .map(str::to_owned)
            .ok_or_else(|| ProviderError::incompatible(format!("stored document lacks {name}")))
    };
    let u64_value = |field, name| {
        document
            .get_first(field)
            .and_then(|value| value.as_value().as_u64())
            .ok_or_else(|| ProviderError::incompatible(format!("stored document lacks {name}")))
    };
    let session_id = string(fields.session_id, "session_id")?
        .parse::<SessionId>()
        .map_err(ProviderError::index)?;
    let stored_record_id = string(fields.record_id, "record_id")?;
    let record_id = stored_record_id
        .strip_prefix(&format!("{session_id}:"))
        .unwrap_or(&stored_record_id)
        .to_owned();
    Ok(SessionSearchHit {
        locator: SessionSearchLocator {
            session_id,
            sequence: u64_value(fields.sequence, "sequence")?,
            record_id: Some(record_id),
        },
        content_kind: parse_content_kind(&string(fields.content_kind, "content_kind")?)?,
        matched_field: parse_field(&string(fields.matched_field, "matched_field")?)?,
        provider_id: PLUGIN_ID.to_owned(),
        provider_rank: u32::try_from(rank + 1).unwrap_or(u32::MAX),
        provider_score: score.map(|score| format!("{score:.6}")),
        preview: document
            .get_first(fields.preview)
            .and_then(|value| value.as_value().as_str())
            .map(str::to_owned),
        preview_truncated: document
            .get_first(fields.preview_truncated)
            .and_then(|value| value.as_value().as_u64())
            .is_some_and(|value| value != 0),
    })
}

fn capabilities(config: &ProviderConfig) -> SessionSearchCapabilities {
    SessionSearchCapabilities {
        provider_id: PLUGIN_ID.to_owned(),
        execution: SearchExecutionKind::Indexed,
        content_kinds: config.allowed_content(),
        features: BTreeSet::from([
            SearchFeature::Terms,
            SearchFeature::Phrase,
            SearchFeature::Prefix,
            SearchFeature::Regex,
            SearchFeature::Fuzzy,
            SearchFeature::StructuredFilters,
            SearchFeature::RelevanceSort,
            SearchFeature::IncrementalIngestion,
            SearchFeature::HistoricalBackfill,
            SearchFeature::RemoveSession,
            SearchFeature::Rebuild,
            SearchFeature::Purge,
        ]),
        max_hits: bcode_session_search::MAX_SEARCH_HITS,
        max_batch_records: bcode_session_search::MAX_INGEST_RECORDS,
        max_batch_text_bytes: bcode_session_search::MAX_INGEST_TEXT_BYTES,
    }
}

fn empty_status(config: &ProviderConfig) -> SessionSearchStatus {
    SessionSearchStatus {
        provider_id: PLUGIN_ID.to_owned(),
        state: if config.storage_root.is_some() {
            SearchProviderState::Ready
        } else {
            SearchProviderState::Disabled
        },
        record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
        normalization_version: CURRENT_NORMALIZATION_VERSION,
        policy_version: CURRENT_SEARCH_POLICY_VERSION,
        index_bytes: 0,
        quota_bytes: config.quota_bytes,
        document_count: 0,
        pending_sessions: 0,
        coverage: Vec::new(),
        degraded_reason: None,
    }
}

fn coverage_complete_for_request(engine: &SearchEngine, request: &SessionSearchRequest) -> bool {
    let state = engine
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let complete = if request.filters.session_ids.is_empty() {
        !state.sessions.is_empty()
            && state.sessions.values().all(|session| {
                session
                    .canonical_tail_sequence
                    .is_some_and(|tail| tail == session.indexed_through_sequence)
            })
    } else {
        request.filters.session_ids.iter().all(|session_id| {
            state.sessions.get(session_id).is_some_and(|session| {
                session
                    .canonical_tail_sequence
                    .is_some_and(|tail| tail == session.indexed_through_sequence)
            })
        })
    };
    drop(state);
    complete
}

fn requested_content(
    request: &SessionSearchRequest,
    config: &ProviderConfig,
) -> Vec<SearchContentKind> {
    if request.filters.content_kinds.is_empty() {
        config.allowed_content().into_iter().collect()
    } else {
        request.filters.content_kinds.iter().copied().collect()
    }
}

fn reconcile_commit_marker(
    index: &Index,
    root: &Path,
    state: &mut PersistedProviderState,
) -> Result<(), ProviderError> {
    let Some(payload) = index.load_metas().map_err(ProviderError::index)?.payload else {
        return Ok(());
    };
    let marker = serde_json::from_str::<CommitMarker>(&payload).map_err(|error| {
        ProviderError::incompatible(format!("Tantivy commit marker is corrupt: {error}"))
    })?;
    marker.apply_to(state)?;
    persist_state(root, state)
}

fn load_state(
    root: &Path,
    config: &ProviderConfig,
) -> Result<PersistedProviderState, ProviderError> {
    let path = root.join(CHECKPOINT_FILE);
    if !path.exists() {
        return Ok(PersistedProviderState::new(config));
    }
    let bytes = std::fs::read(&path).map_err(ProviderError::index)?;
    let state =
        serde_json::from_slice::<PersistedProviderState>(&bytes).map_err(ProviderError::index)?;
    state.validate(config)?;
    Ok(state)
}

fn persist_state(root: &Path, state: &PersistedProviderState) -> Result<(), ProviderError> {
    let path = root.join(CHECKPOINT_FILE);
    let temporary = root.join(format!("{CHECKPOINT_FILE}.tmp"));
    let bytes = serde_json::to_vec_pretty(state).map_err(ProviderError::index)?;
    std::fs::write(&temporary, bytes).map_err(ProviderError::index)?;
    std::fs::rename(&temporary, &path).map_err(ProviderError::index)
}

fn confined_storage_root(configured: &Path) -> Result<PathBuf, ProviderError> {
    if !configured.is_absolute() {
        return Err(ProviderError::configuration(
            "storage_root must be absolute".to_owned(),
        ));
    }
    if configured.file_name().is_none() {
        return Err(ProviderError::configuration(
            "storage_root must identify a provider-owned directory".to_owned(),
        ));
    }
    if configured
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(ProviderError::configuration(
            "storage_root must not contain parent traversal".to_owned(),
        ));
    }
    reject_symlink_components(configured)?;
    if configured.exists() {
        let metadata = std::fs::symlink_metadata(configured).map_err(ProviderError::index)?;
        if !metadata.is_dir() {
            return Err(ProviderError::configuration(
                "storage_root must identify a directory".to_owned(),
            ));
        }
        configured.canonicalize().map_err(ProviderError::index)
    } else {
        let mut existing = configured.parent().ok_or_else(|| {
            ProviderError::configuration("storage_root has no parent directory".to_owned())
        })?;
        let mut missing = Vec::new();
        while !existing.exists() {
            let name = existing.file_name().ok_or_else(|| {
                ProviderError::configuration(
                    "storage_root has no existing confined ancestor".to_owned(),
                )
            })?;
            missing.push(name.to_os_string());
            existing = existing.parent().ok_or_else(|| {
                ProviderError::configuration(
                    "storage_root has no existing confined ancestor".to_owned(),
                )
            })?;
        }
        let metadata = std::fs::symlink_metadata(existing).map_err(ProviderError::index)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(ProviderError::configuration(
                "storage_root ancestor must be a non-symlink directory".to_owned(),
            ));
        }
        let mut confined = existing.canonicalize().map_err(ProviderError::index)?;
        for component in missing.into_iter().rev() {
            confined.push(component);
        }
        confined.push(configured.file_name().ok_or_else(|| {
            ProviderError::configuration("storage_root has no final component".to_owned())
        })?);
        Ok(confined)
    }
}

fn reject_symlink_components(configured: &Path) -> Result<(), ProviderError> {
    for path in [Some(configured), configured.parent()]
        .into_iter()
        .flatten()
    {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ProviderError::configuration(
                    "storage_root and its provider parent must not be symbolic links".to_owned(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(ProviderError::index(error)),
        }
    }
    Ok(())
}

fn directory_size(root: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries.flatten().fold(0_u64, |total, entry| {
        let path = entry.path();
        match entry.metadata() {
            Ok(metadata) if metadata.is_dir() => total.saturating_add(directory_size(&path)),
            Ok(metadata) => total.saturating_add(metadata.len()),
            Err(_) => total,
        }
    })
}

/// Identify what a search looks for. How much one step may return, and how long it may take, can
/// change between the steps.
fn search_query_fingerprint(request: &SessionSearchRequest) -> String {
    let mut stable = request.clone();
    stable.cursor = None;
    stable.limit = 0;
    stable.deadline_ms = None;
    let bytes = serde_json::to_vec(&stable).expect("validated search request serializes");
    hex::encode(Sha256::digest(bytes))
}

/// Where a search goes on.
struct SearchPosition {
    /// Results that earlier steps returned.
    offset: usize,
    /// [`index_view`] of the first step.
    view: String,
}

fn decode_search_position(
    request: &SessionSearchRequest,
) -> Result<Option<SearchPosition>, ProviderError> {
    let Some(cursor) = &request.cursor else {
        return Ok(None);
    };
    if cursor.query_fingerprint != search_query_fingerprint(request) {
        return Err(ProviderError::invalid_request(
            "search cursor does not match this query".to_owned(),
        ));
    }
    cursor
        .value
        .split_once(':')
        .and_then(|(offset, view)| {
            Some(SearchPosition {
                offset: offset.parse().ok()?,
                view: view.to_owned(),
            })
        })
        .map(Some)
        .ok_or_else(|| ProviderError::invalid_request("search cursor is invalid".to_owned()))
}

/// Identify the documents that a searcher sees and their order.
///
/// It is the same in every process that has the index open, and differs after every commit that
/// adds or removes documents and after every merge of segments.
fn index_view(searcher: &tantivy::Searcher) -> String {
    let mut digest = Sha256::new();
    for segment in searcher.segment_readers() {
        digest.update(segment.segment_id().uuid_string().as_bytes());
        digest.update(segment.num_docs().to_le_bytes());
    }
    hex::encode(&digest.finalize()[..16])
}

fn bounded_preview(text: &str) -> (&str, bool) {
    if text.len() <= MAX_PREVIEW_BYTES {
        return (text, false);
    }
    let mut end = MAX_PREVIEW_BYTES;
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    (&text[..end], true)
}

fn bounded_message(message: &str) -> String {
    let (bounded, truncated) = bounded_preview(message);
    if truncated {
        format!("{bounded}…")
    } else {
        bounded.to_owned()
    }
}

const fn content_kind_name(kind: SearchContentKind) -> &'static str {
    match kind {
        SearchContentKind::SessionTitle => "session_title",
        SearchContentKind::Milestone => "milestone",
        SearchContentKind::UserMessage => "user_message",
        SearchContentKind::AssistantMessage => "assistant_message",
        SearchContentKind::AssistantReasoning => "assistant_reasoning",
        SearchContentKind::SystemMessage => "system_message",
        SearchContentKind::ShellCommand => "shell_command",
        SearchContentKind::ShellOutput => "shell_output",
        SearchContentKind::ToolArguments => "tool_arguments",
        SearchContentKind::ToolOutput => "tool_output",
        SearchContentKind::ToolError => "tool_error",
        SearchContentKind::Permission => "permission",
        SearchContentKind::RuntimeDiagnostic => "runtime_diagnostic",
        SearchContentKind::Compaction => "compaction",
        SearchContentKind::TraceMetadata => "trace_metadata",
        SearchContentKind::ArtifactMetadata => "artifact_metadata",
    }
}

fn parse_content_kind(value: &str) -> Result<SearchContentKind, ProviderError> {
    [
        SearchContentKind::Milestone,
        SearchContentKind::SessionTitle,
        SearchContentKind::UserMessage,
        SearchContentKind::AssistantMessage,
        SearchContentKind::AssistantReasoning,
        SearchContentKind::SystemMessage,
        SearchContentKind::ShellCommand,
        SearchContentKind::ShellOutput,
        SearchContentKind::ToolArguments,
        SearchContentKind::ToolOutput,
        SearchContentKind::ToolError,
        SearchContentKind::Permission,
        SearchContentKind::RuntimeDiagnostic,
        SearchContentKind::Compaction,
        SearchContentKind::TraceMetadata,
        SearchContentKind::ArtifactMetadata,
    ]
    .into_iter()
    .find(|kind| content_kind_name(*kind) == value)
    .ok_or_else(|| ProviderError::incompatible(format!("unknown stored content kind '{value}'")))
}

const fn field_name(field: SearchField) -> &'static str {
    match field {
        SearchField::Title => "title",
        SearchField::Text => "text",
        SearchField::Command => "command",
        SearchField::StandardOutput => "standard_output",
        SearchField::StandardError => "standard_error",
        SearchField::ToolName => "tool_name",
        SearchField::ToolArguments => "tool_arguments",
        SearchField::ErrorMessage => "error_message",
        SearchField::WorkingDirectory => "working_directory",
        SearchField::Provider => "provider",
        SearchField::Model => "model",
        SearchField::Agent => "agent",
        SearchField::Source => "source",
    }
}

fn parse_field(value: &str) -> Result<SearchField, ProviderError> {
    [
        SearchField::Title,
        SearchField::Text,
        SearchField::Command,
        SearchField::StandardOutput,
        SearchField::StandardError,
        SearchField::ToolName,
        SearchField::ToolArguments,
        SearchField::ErrorMessage,
        SearchField::WorkingDirectory,
        SearchField::Provider,
        SearchField::Model,
        SearchField::Agent,
        SearchField::Source,
    ]
    .into_iter()
    .find(|field| field_name(*field) == value)
    .ok_or_else(|| ProviderError::incompatible(format!("unknown stored search field '{value}'")))
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    TantivySessionSearchPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        contract::SERVICE_DESCRIPTOR,
        bcode_session_search::bpdl::SERVICE_PACKAGES
    )],
);

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::{
        NativeServiceContext, PluginConfigContext, ServiceBridge, ServiceCancellation,
        ServiceEventEmitter, ServiceRequest, TransientProgressLimits,
    };
    use bcode_session_search::{
        SearchCanonicalGeneration, SessionSearchFilters, SessionSearchQuery, SessionSearchRecord,
        SessionSearchSort,
    };

    #[test]
    fn milestone_policy_is_independent_and_retained_state_is_not_purged() {
        let enabled = ProviderConfig::default();
        assert!(
            enabled
                .allowed_content()
                .contains(&SearchContentKind::Milestone)
        );
        let disabled = ProviderConfig {
            index_milestones: false,
            ..enabled.clone()
        };
        assert!(
            !disabled
                .allowed_content()
                .contains(&SearchContentKind::Milestone)
        );
        assert!(
            disabled
                .allowed_content()
                .contains(&SearchContentKind::UserMessage)
        );
        let state = PersistedProviderState::new(&enabled);
        assert!(state.validate(&disabled).is_err());
        assert!(state.content_kinds.contains(&SearchContentKind::Milestone));
        assert_eq!(content_kind_name(SearchContentKind::Milestone), "milestone");
        assert_eq!(
            parse_content_kind("milestone").expect("milestone category"),
            SearchContentKind::Milestone
        );
        assert!(parse_content_kind("future_milestone").is_err());
    }

    pub fn config(root: &Path) -> ProviderConfig {
        ProviderConfig {
            storage_root: Some(root.to_path_buf()),
            quota_bytes: 32 * 1024 * 1024,
            writer_memory_bytes: MIN_WRITER_MEMORY_BYTES,
            ..ProviderConfig::default()
        }
    }

    pub fn record(session_id: SessionId, sequence: u64, text: &str) -> SessionSearchRecord {
        SessionSearchRecord {
            schema_version: CURRENT_SEARCH_RECORD_VERSION,
            record_id: format!("{session_id}-{sequence}"),
            locator: SessionSearchLocator {
                session_id,
                sequence,
                record_id: Some(format!("{session_id}-{sequence}")),
            },
            timestamp_ms: sequence,
            content_kind: SearchContentKind::UserMessage,
            field: Some(SearchField::Text),
            text: Some(text.to_owned()),
            attributes: BTreeMap::from([("role".to_owned(), "user".to_owned())]),
            source_bytes: u64::try_from(text.len()).unwrap_or(u64::MAX),
            normalized_bytes: u64::try_from(text.len()).unwrap_or(u64::MAX),
            indexed_bytes: u64::try_from(text.len()).unwrap_or(u64::MAX),
            truncated: false,
            source_range_start: None,
            source_range_end: None,
            chunk_ordinal: None,
            chunk_count: None,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
        }
    }

    pub fn request_with_mode(text: &str, mode: TextMatchMode) -> SessionSearchRequest {
        SessionSearchRequest {
            query: SessionSearchQuery::Text {
                text: text.to_owned(),
                mode,
                fields: BTreeSet::new(),
            },
            filters: SessionSearchFilters {
                content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: None,
            deadline_ms: Some(1_000),
        }
    }

    fn request(text: &str) -> SessionSearchRequest {
        request_with_mode(text, TextMatchMode::Terms)
    }

    pub fn index_records(engine: &SearchEngine, records: &[SessionSearchRecord]) {
        let mut writer = engine.writer.lock().expect("writer");
        for record in records {
            writer
                .add_document(record_document(engine.fields, record))
                .expect("add");
        }
        writer.commit().expect("commit");
        drop(writer);
        engine.reader.reload().expect("reload");
    }

    fn no_limit() -> Arc<SearchTime> {
        SearchTime::start(None, &ServiceCancellation::default())
    }

    fn search_count(engine: &SearchEngine, request: &SessionSearchRequest) -> usize {
        let query = build_query(engine, request, &no_limit()).expect("query");
        engine
            .reader
            .searcher()
            .search(&query, &TopDocs::with_limit(20).order_by_score())
            .expect("search")
            .len()
    }

    /// The service error code a refused operation reports.
    pub fn service_code<T>(answer: &author::Result<T>) -> Option<&str> {
        answer.as_ref().err().and_then(author::Error::service_code)
    }

    fn service_context(configured_root: &Path, managed_root: &Path) -> NativeServiceContext {
        NativeServiceContext {
            plugin_id: PLUGIN_ID.to_owned(),
            request: ServiceRequest {
                interface_id: contract::INTERFACE_ID_STR.to_owned(),
                operation: contract::OP_STATUS.as_str().to_owned(),
                payload: Vec::new(),
            },
            config: PluginConfigContext {
                config: serde_json::json!({
                    "storage_root": configured_root,
                    "writer_memory_bytes": MIN_WRITER_MEMORY_BYTES,
                }),
                state_root: Some(managed_root.to_path_buf()),
                ..PluginConfigContext::default()
            },
            events: ServiceEventEmitter::default(),
            cancellation: ServiceCancellation::default(),
            bridge: ServiceBridge::default(),
            host: bcode_plugin_sdk::InvocationHostPort::default(),
            transient_progress_limits: TransientProgressLimits::default(),
        }
    }

    #[test]
    fn explicit_storage_root_takes_precedence_over_managed_root() {
        let parent = tempfile::tempdir().expect("parent");
        let configured_root = parent.path().join("configured");
        let managed_root = parent.path().join("managed");
        let plugin = TantivySearch::default();

        let config = provider_config(&service_context(&configured_root, &managed_root))
            .expect("valid settings");
        assert_eq!(plugin.status(&config).state, SearchProviderState::Ready);
        assert!(configured_root.exists());
        assert!(!managed_root.exists());
    }

    #[test]
    fn milestone_header_and_description_are_searchable_by_stable_fields() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
        let session_id = SessionId::new();
        let mut header = record(session_id, 7, "Durable checkpoint");
        header.content_kind = SearchContentKind::Milestone;
        header.field = Some(SearchField::Title);
        let mut description = record(session_id, 8, "Durable checkpoint description");
        description.content_kind = SearchContentKind::Milestone;
        index_records(&engine, &[header, description]);
        for field in [SearchField::Title, SearchField::Text] {
            let mut query = request("Durable");
            query.filters.content_kinds = BTreeSet::from([SearchContentKind::Milestone]);
            query.query = SessionSearchQuery::Text {
                text: "Durable".to_owned(),
                mode: TextMatchMode::Terms,
                fields: BTreeSet::from([field]),
            };
            assert_eq!(search_count(&engine, &query), 1);
        }
    }

    #[test]
    fn supported_text_modes_convert_to_real_tantivy_queries() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
        let session_id = SessionId::new();
        index_records(
            &engine,
            &[
                record(session_id, 1, "database locking failure"),
                record(session_id, 2, "unrelated transcript"),
            ],
        );
        for (mode, text) in [
            (TextMatchMode::Terms, "database failure"),
            (TextMatchMode::Phrase, "database locking"),
            (TextMatchMode::Prefix, "lock"),
            (TextMatchMode::Regex, "lock.*"),
            (TextMatchMode::Fuzzy, "databaze"),
        ] {
            assert!(
                search_count(&engine, &request_with_mode(text, mode)) >= 1,
                "mode {mode:?}"
            );
        }
    }

    #[test]
    fn boolean_queries_and_structured_filters_are_applied_without_approximation() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
        let first_session = SessionId::new();
        let second_session = SessionId::new();
        let mut first = record(first_session, 1, "database locking failure");
        first.timestamp_ms = 100;
        first
            .attributes
            .insert("working_directory".to_owned(), "/workspace/one".to_owned());
        first
            .attributes
            .insert("tool_name".to_owned(), "shell.run".to_owned());
        let mut second = record(second_session, 2, "database unrelated");
        second.timestamp_ms = 200;
        second
            .attributes
            .insert("working_directory".to_owned(), "/workspace/two".to_owned());
        index_records(&engine, &[first, second]);

        let mut filtered = request("database");
        filtered.query = SessionSearchQuery::And {
            clauses: vec![
                SessionSearchQuery::Text {
                    text: "database".to_owned(),
                    mode: TextMatchMode::Terms,
                    fields: BTreeSet::new(),
                },
                SessionSearchQuery::Not {
                    clause: Box::new(SessionSearchQuery::Text {
                        text: "unrelated".to_owned(),
                        mode: TextMatchMode::Terms,
                        fields: BTreeSet::new(),
                    }),
                },
            ],
        };
        filtered.filters.session_ids.insert(first_session);
        filtered.filters.working_directory = Some(PathBuf::from("/workspace/one"));
        filtered.filters.tool_names.insert("shell.run".to_owned());
        filtered.filters.after_timestamp_ms = Some(100);
        filtered.filters.before_timestamp_ms = Some(150);
        assert_eq!(search_count(&engine, &filtered), 1);
    }

    #[test]
    fn unsupported_field_targeting_fails_explicitly() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
        let mut request = request("needle");
        request.query = SessionSearchQuery::Text {
            text: "needle".to_owned(),
            mode: TextMatchMode::Terms,
            fields: BTreeSet::from([SearchField::Command]),
        };
        assert!(matches!(
            build_query(&engine, &request, &no_limit()),
            Err(ProviderError {
                code: "unsupported_query",
                ..
            })
        ));
    }

    #[test]
    fn event_level_documents_round_trip_through_real_tantivy_index() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
        let session_id = SessionId::new();
        let projected = record(session_id, 7, "needle transcript text");
        {
            let mut writer = engine.writer.lock().expect("writer");
            writer
                .add_document(record_document(engine.fields, &projected))
                .expect("add");
            writer.commit().expect("commit");
        }
        engine.reader.reload().expect("reload");
        let query = build_query(&engine, &request("needle"), &no_limit()).expect("query");
        let results = engine
            .reader
            .searcher()
            .search(&query, &TopDocs::with_limit(10).order_by_score())
            .expect("search");
        assert_eq!(results.len(), 1);
        let document = engine
            .reader
            .searcher()
            .doc::<TantivyDocument>(results[0].1)
            .expect("document");
        let hit = document_hit(engine.fields, &document, 0, Some(results[0].0)).expect("hit");
        assert_eq!(hit.locator.session_id, session_id);
        assert_eq!(hit.locator.sequence, 7);
        assert_eq!(hit.preview.as_deref(), Some("needle transcript text"));
    }

    #[test]
    fn duplicate_and_conflicting_batches_are_classified_before_index_mutation() {
        let session_id = SessionId::new();
        let request = ApplySearchRecordsRequest {
            provider_id: PLUGIN_ID.to_owned(),
            batch_id: "batch-1".to_owned(),
            generation: SearchCanonicalGeneration {
                session_id,
                fingerprint: "generation".to_owned(),
                last_sequence: Some(1),
            },
            expected_previous_sequence: None,
            expected_previous_session_text_bytes: 0,
            indexed_through_sequence: None,
            records: vec![record(session_id, 1, "hello")],
        };
        let BatchDeliveryClassification::New { operation_digest } =
            classify_batch_delivery(&request, None)
        else {
            panic!("new batch");
        };
        assert!(matches!(
            classify_batch_delivery(&request, Some(&operation_digest)),
            BatchDeliveryClassification::Duplicate { .. }
        ));
        let mut conflict = request;
        conflict.records[0].text = Some("different".to_owned());
        assert!(matches!(
            classify_batch_delivery(&conflict, Some(&operation_digest)),
            BatchDeliveryClassification::ConflictingDuplicate { .. }
        ));
    }

    fn apply_batch_request(
        session_id: SessionId,
        batch_id: &str,
        sequence: u64,
        text: &str,
    ) -> ApplySearchRecordsRequest {
        ApplySearchRecordsRequest {
            provider_id: PLUGIN_ID.to_owned(),
            batch_id: batch_id.to_owned(),
            generation: SearchCanonicalGeneration {
                session_id,
                fingerprint: "generation".to_owned(),
                last_sequence: Some(sequence),
            },
            expected_previous_sequence: None,
            expected_previous_session_text_bytes: 0,
            indexed_through_sequence: None,
            records: vec![record(session_id, sequence, text)],
        }
    }

    fn apply_to_engine(engine: &SearchEngine, request: &ApplySearchRecordsRequest) -> CommitMarker {
        let mut writer = engine.writer.lock().expect("writer");
        for record in &request.records {
            writer.delete_term(Term::from_field_text(
                engine.fields.record_id,
                &provider_document_id(record.locator.session_id, &record.record_id),
            ));
            writer
                .add_document(record_document(engine.fields, record))
                .expect("add document");
        }
        let operation_digest = request.operation_digest_sha256();
        let session = PersistedSessionState {
            generation_fingerprint: request.generation.fingerprint.clone(),
            canonical_tail_sequence: request.generation.last_sequence,
            indexed_through_sequence: request.records.last().expect("record").locator.sequence,
            session_text_bytes: request.records.iter().fold(0, |total, record| {
                total.saturating_add(record.normalized_bytes)
            }),
            content_kinds: request
                .records
                .iter()
                .map(|record| record.content_kind)
                .collect(),
            record_count: u64::try_from(request.records.len()).unwrap_or(u64::MAX),
            truncated_records: 0,
        };
        let marker = CommitMarker::ApplyBatch {
            version: 1,
            batch_id: request.batch_id.clone(),
            operation_digest,
            session_id: request.generation.session_id,
            session,
        };
        let payload = serde_json::to_string(&marker).expect("marker");
        let mut prepared = writer.prepare_commit().expect("prepare commit");
        prepared.set_payload(&payload);
        prepared.commit().expect("commit");
        drop(writer);
        marker
    }

    #[test]
    fn conflicting_duplicate_reports_the_requested_checkpoint_without_advancing_state() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let plugin = TantivySearch::default();
        let session_id = SessionId::new();
        let request = apply_batch_request(session_id, "batch-conflict", 1, "original");
        let first = plugin.apply_batch(&config, &request, &ServiceCancellation::default());
        assert!(first.is_ok());

        let mut conflicting = request;
        conflicting.records[0].text = Some("different".to_owned());
        conflicting.records[0].indexed_bytes = 9;
        conflicting.records[0].normalized_bytes = 9;
        let response = plugin.apply_batch(&config, &conflicting, &ServiceCancellation::default());
        let acknowledgment: ApplySearchRecordsResponse = response.expect("conflict acknowledgment");
        assert_eq!(
            acknowledgment.outcome,
            ApplyBatchOutcome::ConflictingDuplicate
        );
        assert_eq!(acknowledgment.indexed_through_sequence, 1);
        assert_eq!(
            plugin.status(&config).coverage[0].indexed_through_sequence,
            Some(1)
        );
    }

    #[test]
    fn deletion_tombstone_rejects_stale_inflight_ingestion_across_restart() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let session_id = SessionId::new();
        let request = apply_batch_request(session_id, "batch-before-delete", 1, "retained");
        let plugin = TantivySearch::default();
        assert!(
            plugin
                .apply_batch(&config, &request, &ServiceCancellation::default())
                .is_ok()
        );
        assert!(
            plugin
                .remove_session(
                    &config,
                    &RemoveSessionSearchRequest {
                        session_id,
                        expected_generation_fingerprint: Some("generation".to_owned()),
                    },
                )
                .is_ok()
        );
        drop(plugin);

        let restarted = TantivySearch::default();
        let mut stale = request;
        stale.batch_id = "batch-after-delete".to_owned();
        stale.expected_previous_sequence = None;
        stale.expected_previous_session_text_bytes = 0;
        let response = restarted.apply_batch(&config, &stale, &ServiceCancellation::default());
        assert_eq!(service_code(&response), Some("stale_generation"));
        assert_eq!(
            restarted.status(&config).coverage,
            [] as [bcode_session_search::SessionSearchCoverage; 0]
        );
    }

    #[test]
    fn restart_preserves_completed_checkpoint_and_classifies_duplicate_delivery() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let session_id = SessionId::new();
        let request = apply_batch_request(session_id, "batch-complete-restart", 1, "needle");
        {
            let plugin = TantivySearch::default();
            let response = plugin.apply_batch(&config, &request, &ServiceCancellation::default());
            assert!(response.is_ok());
            let status = plugin.status(&config);
            assert!(status.coverage[0].complete);
            assert_eq!(status.document_count, 1);
        }

        let before = TantivySearch::default().status(&config);
        let restarted = TantivySearch::default();
        let response = restarted.apply_batch(&config, &request, &ServiceCancellation::default());
        let acknowledgment: ApplySearchRecordsResponse =
            response.expect("duplicate acknowledgment");
        assert_eq!(acknowledgment.outcome, ApplyBatchOutcome::Duplicate);
        let status = restarted.status(&config);
        assert_eq!(status.coverage.len(), 1);
        assert!(status.coverage[0].complete);
        assert_eq!(status.coverage[0].indexed_through_sequence, Some(1));
        assert_eq!(status.document_count, 1);
        assert_eq!(status.index_bytes, before.index_bytes);
        assert_eq!(status.coverage, before.coverage);
    }

    #[test]
    fn restart_reconciles_committed_index_marker_into_provider_state() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let session_id = SessionId::new();
        let request = apply_batch_request(session_id, "batch-restart", 1, "restart needle");
        {
            let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
            let _marker = apply_to_engine(&engine, &request);
            assert!(!root.path().join(CHECKPOINT_FILE).exists());
        }

        let reopened = SearchEngine::open(root.path().to_path_buf(), &config).expect("reopen");
        let state = reopened.state.lock().expect("state");
        assert_eq!(
            state.batch_digests.get("batch-restart"),
            Some(&request.operation_digest_sha256())
        );
        assert_eq!(state.sessions[&session_id].indexed_through_sequence, 1);
        drop(state);
        assert!(root.path().join(CHECKPOINT_FILE).exists());
    }

    #[test]
    fn coverage_is_incomplete_until_checkpoint_reaches_known_canonical_tail() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let session_id = SessionId::new();
        let mut batch = apply_batch_request(session_id, "batch-partial", 1, "partial needle");
        batch.generation.last_sequence = Some(2);
        {
            let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
            let marker = apply_to_engine(&engine, &batch);
            let mut state = engine.state.lock().expect("state");
            marker.apply_to(&mut state).expect("apply marker");
            persist_state(root.path(), &state).expect("persist");
        }
        let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("reopen");
        let mut search = request("partial");
        search.filters.session_ids.insert(session_id);
        assert!(!coverage_complete_for_request(&engine, &search));
    }

    #[test]
    fn corrupt_commit_marker_fails_closed_on_restart() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
        {
            let mut writer = engine.writer.lock().expect("writer");
            let mut prepared = writer.prepare_commit().expect("prepare");
            prepared.set_payload("not-json");
            prepared.commit().expect("commit");
            drop(writer);
        }
        drop(engine);
        assert!(matches!(
            SearchEngine::open(root.path().to_path_buf(), &config),
            Err(ProviderError {
                code: "incompatible_index",
                ..
            })
        ));
    }

    #[test]
    fn deactivation_releases_writer_and_preserves_checkpoint_for_replacement() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let session_id = SessionId::new();
        let batch = apply_batch_request(session_id, "activation-batch", 1, "retained needle");
        {
            let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
            let marker = apply_to_engine(&engine, &batch);
            let mut state = engine.state.lock().expect("state");
            marker.apply_to(&mut state).expect("marker");
            persist_state(root.path(), &state).expect("persist");
        }
        let plugin = TantivySearch::default();
        assert_eq!(plugin.status(&config).document_count, 1);
        let checkpoint_path = root.path().join(CHECKPOINT_FILE);
        let checkpoint = std::fs::read(&checkpoint_path).expect("checkpoint");

        plugin.close().expect("deactivate");
        assert!(matches!(
            *plugin.engine.read().expect("engine state"),
            EngineState::Uninitialized
        ));
        assert_eq!(
            std::fs::read(&checkpoint_path).expect("retained checkpoint"),
            checkpoint
        );
        // A fresh instance can acquire the writer while the old instance still exists.
        let replacement = TantivySearch::default();
        let status = replacement.status(&config);
        assert_eq!(status.state, SearchProviderState::Ready);
        assert_eq!(status.document_count, 1);
        assert_eq!(status.coverage.len(), 1);
        replacement.close().expect("release replacement");
        replacement.close().expect("repeat release");
    }

    #[test]
    fn disabled_status_opens_no_index_or_writer_resources() {
        let plugin = TantivySearch::default();
        let config = ProviderConfig::default();
        let status = plugin.status(&config);
        assert_eq!(status.state, SearchProviderState::Disabled);
        assert!(matches!(
            *plugin.engine.read().expect("engine state"),
            EngineState::Uninitialized
        ));
    }

    #[test]
    fn configured_status_opens_existing_state_and_reports_document_count() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let session_id = SessionId::new();
        let batch = apply_batch_request(session_id, "batch-status", 1, "status needle");
        {
            let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
            let marker = apply_to_engine(&engine, &batch);
            let mut state = engine.state.lock().expect("state");
            marker.apply_to(&mut state).expect("apply marker");
            persist_state(root.path(), &state).expect("persist");
        }
        let plugin = TantivySearch::default();
        let status = plugin.status(&config);
        assert_eq!(status.state, SearchProviderState::Ready);
        assert_eq!(status.document_count, 1);
        assert_eq!(status.coverage.len(), 1);
    }

    #[test]
    fn configured_status_surfaces_corrupt_state_as_degraded() {
        let root = tempfile::tempdir().expect("root");
        std::fs::write(root.path().join(CHECKPOINT_FILE), b"not-json").expect("corrupt state");
        let plugin = TantivySearch::default();
        let status = plugin.status(&config(root.path()));
        assert_eq!(status.state, SearchProviderState::Degraded);
        assert!(status.degraded_reason.is_some());
    }

    #[test]
    fn failed_engine_open_is_remembered_but_retried_after_cooldown() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        // Hold the index writer lock from a second engine so the plugin's open fails with
        // `LockBusy`, the same transient failure another daemon on a shared state root produces.
        let holder = SearchEngine::open(root.path().to_path_buf(), &config).expect("lock holder");
        let plugin = TantivySearch::default();
        assert!(plugin.ready_engine(&config).is_err());
        assert_eq!(plugin.status(&config).state, SearchProviderState::Degraded);

        // Within the cooldown the remembered failure is returned without reopening.
        drop(holder);
        assert!(plugin.ready_engine(&config).is_err());

        // A remembered failure keeps its own code.
        let incompatible = tempfile::tempdir().expect("root");
        let mut state = PersistedProviderState::new(&config);
        state.tokenizer_version = TOKENIZER_VERSION + 1;
        persist_state(incompatible.path(), &state).expect("incompatible state");
        let other = TantivySearch::default();
        for _ in 0..2 {
            let error = other.ready_engine(&self::config(incompatible.path()));
            assert_eq!(
                error.err().map(|error| error.code),
                Some("incompatible_index")
            );
        }

        // Once the cooldown elapses the next call reopens and recovers instead of staying degraded
        // until an explicit rebuild.
        {
            let mut guard = plugin.engine.write().expect("engine state");
            if let EngineState::Failed { failed_at, .. } = &mut *guard {
                *failed_at = std::time::Instant::now()
                    .checked_sub(ENGINE_OPEN_RETRY_COOLDOWN)
                    .expect("cooldown fits within process uptime");
            } else {
                panic!("engine must remember the failed open");
            }
        }
        assert!(plugin.ready_engine(&config).is_ok());
        assert_eq!(plugin.status(&config).state, SearchProviderState::Ready);
    }

    #[test]
    fn content_policy_change_requires_explicit_rebuild() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        {
            let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
            let state = engine.state.lock().expect("state");
            persist_state(root.path(), &state).expect("persist initial state");
        }

        let mut changed = config;
        changed
            .sensitive_content
            .insert(SearchContentKind::AssistantReasoning);
        let plugin = TantivySearch::default();
        let status = plugin.status(&changed);
        assert_eq!(status.state, SearchProviderState::Degraded);
        assert!(
            status
                .degraded_reason
                .as_deref()
                .is_some_and(
                    |reason| reason.contains("content policy") && reason.contains("rebuild")
                )
        );
    }

    #[test]
    fn quota_exhaustion_rejects_before_index_commit() {
        let root = tempfile::tempdir().expect("root");
        let mut config = config(root.path());
        config.quota_bytes = 1;
        let plugin = TantivySearch::default();
        let session_id = SessionId::new();
        let batch = apply_batch_request(session_id, "batch-quota", 1, "quota needle");
        let response = plugin.apply_batch(&config, &batch, &ServiceCancellation::default());
        assert_eq!(service_code(&response), Some("quota_exceeded"));
        assert!(!root.path().join(CHECKPOINT_FILE).exists());
    }

    #[test]
    fn quota_exhaustion_preserves_committed_data_and_incomplete_coverage() {
        let root = tempfile::tempdir().expect("root");
        let mut config = config(root.path());
        let empty_bytes = {
            let engine = SearchEngine::open(root.path().to_path_buf(), &config).expect("engine");
            let bytes = directory_size(&engine.root.join(INDEX_DIRECTORY));
            drop(engine);
            bytes
        };
        config.quota_bytes = empty_bytes.saturating_add(32 * 1024);
        let plugin = TantivySearch::default();
        let session_id = SessionId::new();
        let mut first = apply_batch_request(session_id, "batch-old", 1, "retained needle");
        first.generation.last_sequence = Some(2);
        let first_response = plugin.apply_batch(&config, &first, &ServiceCancellation::default());
        assert!(first_response.is_ok());

        let mut second = apply_batch_request(
            session_id,
            "batch-quota-later",
            2,
            &"x".repeat(bcode_session_search::DEFAULT_MAX_TEXT_BYTES_PER_RECORD),
        );
        second.expected_previous_sequence = Some(1);
        second.expected_previous_session_text_bytes =
            u64::try_from("retained needle".len()).unwrap_or(u64::MAX);
        let second_response = plugin.apply_batch(&config, &second, &ServiceCancellation::default());
        assert_eq!(service_code(&second_response), Some("quota_exceeded"));

        let search_response = plugin.search(
            &config,
            &request("retained"),
            &ServiceCancellation::default(),
        );
        let search: SessionSearchResponse = search_response.expect("search response");
        assert_eq!(search.hits.len(), 1);
        assert_eq!(search.hits[0].locator.sequence, 1);
        assert!(!search.coverage_complete);
        let status = plugin.status(&config);
        assert_eq!(status.document_count, 1);
        assert_eq!(status.coverage[0].indexed_through_sequence, Some(1));
        assert!(!status.coverage[0].complete);
    }

    #[test]
    fn prior_document_identity_schema_requires_explicit_rebuild() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let mut state = PersistedProviderState::new(&config);
        state.index_schema_version = INDEX_SCHEMA_VERSION - 1;
        persist_state(root.path(), &state).expect("legacy provider state");
        let plugin = TantivySearch::default();

        let status = plugin.status(&config);
        assert_eq!(status.state, SearchProviderState::Degraded);
        assert!(
            status
                .degraded_reason
                .as_deref()
                .is_some_and(|message| message.contains("unsupported schema"))
        );
    }

    #[test]
    fn repeated_canonical_record_ids_remain_isolated_by_session() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let plugin = TantivySearch::default();
        let first_session = SessionId::new();
        let second_session = SessionId::new();
        let first = apply_batch_request(first_session, "first-batch", 1, "shared marker first");
        let second = apply_batch_request(second_session, "second-batch", 1, "shared marker second");
        assert!(
            plugin
                .apply_batch(&config, &first, &ServiceCancellation::default())
                .is_ok()
        );
        assert!(
            plugin
                .apply_batch(&config, &second, &ServiceCancellation::default())
                .is_ok()
        );

        let response = plugin
            .search(&config, &request("marker"), &ServiceCancellation::default())
            .expect("search response");
        assert_eq!(response.hits.len(), 2);
        assert_eq!(
            response
                .hits
                .iter()
                .map(|hit| hit.locator.session_id)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([first_session, second_session])
        );
    }

    #[test]
    fn an_index_that_changes_between_two_steps_makes_the_search_incomplete() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let plugin = TantivySearch::default();
        let index = |session_id, batch: &str, text: &str| {
            plugin
                .apply_batch(
                    &config,
                    &apply_batch_request(session_id, batch, 1, text),
                    &ServiceCancellation::default(),
                )
                .expect("index");
        };
        for number in 1..=3 {
            index(
                SessionId::new(),
                &format!("batch-{number}"),
                "needle in text",
            );
        }
        let step = |cursor| {
            let request = SessionSearchRequest {
                limit: 1,
                cursor,
                ..request("needle")
            };
            plugin
                .search(&config, &request, &ServiceCancellation::default())
                .expect("step")
        };
        let first = step(None);
        assert!(first.coverage_complete);
        assert_eq!(first.omissions, []);

        // The best match of all moves every result by one place.
        index(SessionId::new(), "batch-4", "needle");
        let mut next_cursor = first.next_cursor;
        let mut steps = 0;
        while let Some(cursor) = next_cursor {
            let response = step(Some(cursor));
            assert!(!response.coverage_complete);
            assert_eq!(
                response.omissions,
                [SearchOmission {
                    reason: SearchOmissionReason::IndexChanged,
                    count: 1,
                }]
            );
            next_cursor = response.next_cursor;
            steps += 1;
            assert!(steps < 10, "the search does not come to its end");
        }
    }

    #[test]
    fn search_cursor_pages_without_duplicates_and_rejects_query_mismatch() {
        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let plugin = TantivySearch::default();
        let session_id = SessionId::new();
        let engine = plugin.ready_engine(&config).expect("engine");
        index_records(
            &engine,
            &(1..=5)
                .map(|sequence| record(session_id, sequence, "pagination needle"))
                .collect::<Vec<_>>(),
        );
        drop(engine);

        let mut first_request = request("needle");
        first_request.limit = 2;
        let first = plugin
            .search(&config, &first_request, &ServiceCancellation::default())
            .expect("first page");
        assert_eq!(first.hits.len(), 2);
        let cursor = first.next_cursor.expect("next cursor");

        let mut second_request = first_request;
        second_request.cursor = Some(cursor.clone());
        let second = plugin
            .search(&config, &second_request, &ServiceCancellation::default())
            .expect("second page");
        assert_eq!(second.hits.len(), 2);
        assert!(second.next_cursor.is_some());
        assert!(first.hits.iter().all(|first_hit| {
            second
                .hits
                .iter()
                .all(|second_hit| second_hit.locator != first_hit.locator)
        }));

        // How much one step returns may change between the steps.
        let last = plugin
            .search(
                &config,
                &SessionSearchRequest {
                    limit: 5,
                    cursor: second.next_cursor,
                    deadline_ms: Some(9_999),
                    ..second_request
                },
                &ServiceCancellation::default(),
            )
            .expect("last page");
        assert_eq!(last.hits.len(), 1);
        assert_eq!(last.next_cursor, None);
        assert_eq!(last.omissions, []);

        let mut mismatched = request("different");
        mismatched.limit = 2;
        mismatched.cursor = Some(cursor);
        let error = plugin.search(&config, &mismatched, &ServiceCancellation::default());
        assert_eq!(service_code(&error), Some("invalid_request"));
    }

    #[test]
    fn pre_cancelled_ingestion_publishes_nothing() {
        use std::sync::atomic::AtomicBool;

        let root = tempfile::tempdir().expect("root");
        let config = config(root.path());
        let cancelled = Arc::new(AtomicBool::new(true));
        let cancellation = ServiceCancellation::new(cancelled);
        let plugin = TantivySearch::default();
        let batch = apply_batch_request(SessionId::new(), "batch-cancel", 1, "cancel needle");
        let response = plugin.apply_batch(&config, &batch, &cancellation);
        assert_eq!(service_code(&response), Some("cancelled"));
        assert!(!root.path().join(CHECKPOINT_FILE).exists());
    }

    #[test]
    fn explicit_purge_removes_provider_state_without_touching_parent() {
        let parent = tempfile::tempdir().expect("parent");
        let root = parent.path().join("tantivy-provider");
        let sentinel = parent.path().join("canonical-sentinel");
        std::fs::write(&sentinel, b"canonical").expect("sentinel");
        let plugin = TantivySearch::default();
        let config = config(&root);
        // Commits, deletions and merges leave files of every kind.
        for number in 0..12 {
            let session_id = SessionId::new();
            let batch = apply_batch_request(session_id, &format!("batch-{number}"), 1, "text");
            plugin
                .apply_batch(&config, &batch, &ServiceCancellation::default())
                .expect("index");
            if number % 2 == 0 {
                plugin
                    .remove_session(
                        &config,
                        &RemoveSessionSearchRequest {
                            session_id,
                            expected_generation_fingerprint: None,
                        },
                    )
                    .expect("remove");
            }
        }
        // macOS adds these to directories that somebody looked at or copied.
        std::fs::write(root.join(".DS_Store"), b"finder").expect("system file");
        std::fs::write(root.join("index/._meta.json"), b"finder").expect("system file");
        plugin.purge(&config, &purge_request()).expect("purge");
        assert!(!root.exists());
        assert!(sentinel.exists());
    }

    #[test]
    fn an_interrupted_purge_never_leaves_coverage_without_its_records() {
        let files_when_interrupted_after = |deleted: usize| {
            let root = tempfile::tempdir().expect("root");
            let config = config(root.path());
            let plugin = TantivySearch::default();
            let batch = apply_batch_request(SessionId::new(), "batch", 1, "needle");
            plugin
                .apply_batch(&config, &batch, &ServiceCancellation::default())
                .expect("index");
            drop(plugin);
            let files = storage::own_files(root.path()).expect("own files");
            for file in files.iter().take(deleted) {
                std::fs::remove_file(file).expect("delete");
            }
            let plugin = TantivySearch::default();
            let status = plugin.status(&config);
            if status.state == SearchProviderState::Ready && !status.coverage.is_empty() {
                let answer =
                    plugin.search(&config, &request("needle"), &ServiceCancellation::default());
                assert_eq!(answer.expect("search").hits.len(), 1, "after {deleted}");
            }
            files.len()
        };
        for deleted in 0..=files_when_interrupted_after(0) {
            files_when_interrupted_after(deleted);
        }
    }

    fn purge_request() -> PurgeSessionSearchRequest {
        PurgeSessionSearchRequest {
            provider_id: PLUGIN_ID.to_owned(),
            confirmation: PURGE_CONFIRMATION.to_owned(),
        }
    }

    #[test]
    fn a_directory_with_foreign_files_is_refused_and_stays_as_it_is() {
        let foreign_files: [&[&str]; 3] = [
            &["notes.txt"],
            &["index/index.html"],
            // One stray file in the directory of a real index.
            &["index/meta.json", "index/thesis.tex"],
        ];
        for files in foreign_files {
            let root = tempfile::tempdir().expect("root");
            for file in files {
                let path = root.path().join(file);
                std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
                std::fs::write(path, b"mine").expect("foreign file");
            }
            let plugin = TantivySearch::default();
            let config = config(root.path());
            let opened = plugin.status(&config);
            assert_eq!(opened.state, SearchProviderState::Degraded);
            let purged = plugin.purge(&config, &purge_request());
            assert_eq!(service_code(&purged), Some("invalid_configuration"));
            let rebuilt = plugin.rebuild(
                &config,
                &RebuildSessionSearchRequest {
                    provider_id: PLUGIN_ID.to_owned(),
                    confirmation: REBUILD_CONFIRMATION.to_owned(),
                },
            );
            assert_eq!(service_code(&rebuilt), Some("invalid_configuration"));
            for file in files {
                assert_eq!(
                    std::fs::read(root.path().join(file)).expect("foreign file"),
                    b"mine"
                );
            }
            assert!(!root.path().join(REBUILD_MARKER_FILE).exists());
        }
    }

    #[test]
    fn purge_requires_exact_confirmation() {
        let root = tempfile::tempdir().expect("root");
        let plugin = TantivySearch::default();
        let request = PurgeSessionSearchRequest {
            provider_id: PLUGIN_ID.to_owned(),
            confirmation: "wrong".to_owned(),
        };
        let response = plugin.purge(&config(root.path()), &request);
        assert_eq!(service_code(&response), Some("confirmation_required"));
        assert!(root.path().exists());
    }

    #[test]
    #[cfg(unix)]
    fn path_confinement_rejects_symlink_roots() {
        use std::os::unix::fs::symlink;

        let parent = tempfile::tempdir().expect("parent");
        let target = tempfile::tempdir().expect("target");
        let link = parent.path().join("provider-link");
        symlink(target.path(), &link).expect("symlink");
        assert!(confined_storage_root(&link).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn path_confinement_rejects_symlink_ancestors_and_traversal() {
        use std::os::unix::fs::symlink;

        let parent = tempfile::tempdir().expect("parent");
        let target = tempfile::tempdir().expect("target");
        let link = parent.path().join("provider-parent-link");
        symlink(target.path(), &link).expect("symlink");
        assert!(confined_storage_root(&link.join("provider")).is_err());
        assert!(confined_storage_root(&parent.path().join("safe/../provider")).is_err());
    }

    #[test]
    fn path_confinement_rejects_files_and_ambiguous_roots() {
        let parent = tempfile::tempdir().expect("parent");
        let file = parent.path().join("provider-file");
        std::fs::write(&file, b"not a directory").expect("file");
        assert!(confined_storage_root(&file).is_err());
        assert!(confined_storage_root(Path::new("/")).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn purge_rejects_symlink_ancestor_without_touching_target() {
        use std::os::unix::fs::symlink;

        let parent = tempfile::tempdir().expect("parent");
        let target = tempfile::tempdir().expect("target");
        let sentinel = target.path().join("derived");
        std::fs::write(&sentinel, b"retained").expect("sentinel");
        let link = parent.path().join("provider-parent-link");
        symlink(target.path(), &link).expect("symlink");
        let plugin = TantivySearch::default();
        let response = plugin.purge(
            &config(&link),
            &PurgeSessionSearchRequest {
                provider_id: PLUGIN_ID.to_owned(),
                confirmation: PURGE_CONFIRMATION.to_owned(),
            },
        );
        assert!(response.is_err());
        assert!(sentinel.exists());
        assert!(target.path().exists());
    }

    #[test]
    fn explicit_rebuild_replaces_corrupt_state_with_empty_compatible_index() {
        let root = tempfile::tempdir().expect("root");
        let provider_config = config(root.path());
        let session_id = SessionId::new();
        let batch = apply_batch_request(session_id, "batch-rebuild", 1, "rebuild needle");
        {
            let engine =
                SearchEngine::open(root.path().to_path_buf(), &provider_config).expect("engine");
            let marker = apply_to_engine(&engine, &batch);
            let mut state = engine.state.lock().expect("state");
            marker.apply_to(&mut state).expect("apply marker");
            persist_state(root.path(), &state).expect("persist");
        }
        std::fs::write(root.path().join(CHECKPOINT_FILE), b"not-json").expect("corrupt state");
        let sentinel = root
            .path()
            .parent()
            .expect("parent")
            .join("rebuild-sentinel");
        std::fs::write(&sentinel, b"canonical").expect("sentinel");

        let plugin = TantivySearch::default();
        let response = plugin.rebuild(
            &provider_config,
            &RebuildSessionSearchRequest {
                provider_id: PLUGIN_ID.to_owned(),
                confirmation: REBUILD_CONFIRMATION.to_owned(),
            },
        );
        assert!(response.is_ok());
        let result: RebuildSessionSearchResponse = response.expect("response");
        assert_eq!(result.provider_id, PLUGIN_ID);
        assert_eq!(result.record_schema_version, CURRENT_SEARCH_RECORD_VERSION);
        assert!(sentinel.exists());

        let status = plugin.status(&provider_config);
        assert_eq!(status.state, SearchProviderState::Ready);
        assert_eq!(status.document_count, 0);
        assert_eq!(
            status.coverage,
            [] as [bcode_session_search::SessionSearchCoverage; 0]
        );
        let search = plugin.search(
            &provider_config,
            &request("rebuild"),
            &ServiceCancellation::default(),
        );
        let search: SessionSearchResponse = search.expect("search");
        assert_eq!(
            search.hits,
            [] as [bcode_session_search::SessionSearchHit; 0]
        );
    }

    #[test]
    fn rebuild_requires_exact_confirmation_and_configured_storage() {
        let root = tempfile::tempdir().expect("root");
        let plugin = TantivySearch::default();
        let response = plugin.rebuild(
            &config(root.path()),
            &RebuildSessionSearchRequest {
                provider_id: PLUGIN_ID.to_owned(),
                confirmation: "wrong".to_owned(),
            },
        );
        assert_eq!(service_code(&response), Some("confirmation_required"));
        assert!(root.path().exists());

        let response = plugin.rebuild(
            &ProviderConfig::default(),
            &RebuildSessionSearchRequest {
                provider_id: PLUGIN_ID.to_owned(),
                confirmation: REBUILD_CONFIRMATION.to_owned(),
            },
        );
        assert_eq!(service_code(&response), Some("invalid_configuration"));
    }

    #[test]
    #[ignore = "manual deterministic Tantivy provider performance baseline"]
    #[allow(clippy::too_many_lines)]
    fn benchmark_tantivy_provider_query_ingestion_open_and_amplification() {
        use std::time::Instant;

        const DEFAULT_RECORDS: usize = 25_000;
        const MAX_RECORDS: usize = 100_000;
        const BATCH_SIZE: usize = 250;
        const QUERY_RUNS: usize = 100;
        const QUERY_P95_BUDGET_US: u128 = 100_000;
        const MAX_AMPLIFICATION_PERMILLE: u64 = 500;

        let records = std::env::var("BCODE_SESSION_SEARCH_BENCH_RECORDS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_RECORDS);
        assert!(
            records > 0 && records <= MAX_RECORDS && records.is_multiple_of(BATCH_SIZE),
            "benchmark record count must be a non-zero multiple of {BATCH_SIZE} no larger than {MAX_RECORDS}"
        );
        let root = std::env::var_os("BCODE_SESSION_SEARCH_BENCH_OUTPUT")
            .map(PathBuf::from)
            .map_or_else(
                || tempfile::tempdir().expect("root").keep(),
                |root| {
                    let root = if root.is_absolute() {
                        root
                    } else {
                        std::env::current_dir()
                            .expect("benchmark current directory")
                            .join(root)
                    };
                    std::fs::create_dir_all(&root).expect("benchmark output root");
                    root
                },
            );
        let mut provider_config = config(&root);
        provider_config.quota_bytes = DEFAULT_QUOTA_BYTES;
        let plugin = TantivySearch::default();
        let session_id = SessionId::new();
        let mut normalized_bytes = 0_u64;
        let ingestion_started = Instant::now();
        let mut commit_durations = Vec::with_capacity(records / BATCH_SIZE);
        let mut previous_sequence = None;
        let mut previous_session_text_bytes = 0_u64;

        for batch_index in 0..(records / BATCH_SIZE) {
            let first = batch_index * BATCH_SIZE + 1;
            let records = (first..first + BATCH_SIZE)
                .map(|sequence| {
                    let text = format!(
                        "benchmark transcript event {sequence} searchable-token-{} {}",
                        sequence % 97,
                        "representative assistant response content with repeated natural-language context and bounded metadata ".repeat(10)
                    );
                    normalized_bytes = normalized_bytes
                        .saturating_add(u64::try_from(text.len()).unwrap_or(u64::MAX));
                    record(
                        session_id,
                        u64::try_from(sequence).unwrap_or(u64::MAX),
                        &text,
                    )
                })
                .collect::<Vec<_>>();
            let last_sequence = u64::try_from(first + BATCH_SIZE - 1).unwrap_or(u64::MAX);
            let request = ApplySearchRecordsRequest {
                provider_id: PLUGIN_ID.to_owned(),
                batch_id: format!("benchmark-{batch_index}"),
                generation: SearchCanonicalGeneration {
                    session_id,
                    fingerprint: "benchmark-generation".to_owned(),
                    last_sequence: Some(last_sequence),
                },
                expected_previous_sequence: previous_sequence,
                expected_previous_session_text_bytes: previous_session_text_bytes,
                indexed_through_sequence: None,
                records,
            };
            let started = Instant::now();
            let response =
                plugin.apply_batch(&provider_config, &request, &ServiceCancellation::default());
            commit_durations.push(started.elapsed().as_micros());
            assert!(response.is_ok(), "benchmark batch failed");
            previous_sequence = Some(last_sequence);
            previous_session_text_bytes = normalized_bytes;
        }
        let ingestion_us = ingestion_started.elapsed().as_micros();
        let index_bytes = directory_size(&root.join(INDEX_DIRECTORY));
        let amplification_permille = index_bytes
            .saturating_mul(1_000)
            .checked_div(normalized_bytes)
            .unwrap_or(u64::MAX);

        let mut query_durations = Vec::with_capacity(QUERY_RUNS);
        for _ in 0..QUERY_RUNS {
            let started = Instant::now();
            let response = plugin.search(
                &provider_config,
                &request("searchable-token-42"),
                &ServiceCancellation::default(),
            );
            query_durations.push(started.elapsed().as_micros());
            assert!(response.is_ok(), "benchmark query failed");
        }
        query_durations.sort_unstable();
        commit_durations.sort_unstable();
        let query_p50_us = query_durations[QUERY_RUNS / 2];
        let query_p95_us = query_durations[QUERY_RUNS * 95 / 100];
        let query_p99_us = query_durations[QUERY_RUNS * 99 / 100];
        let commit_p50_us = commit_durations[commit_durations.len() / 2];
        let commit_p95_us = commit_durations[commit_durations.len() * 95 / 100];
        let commit_p99_us = commit_durations[commit_durations.len() * 99 / 100];

        drop(plugin);
        let open_started = Instant::now();
        let reopened = SearchEngine::open(root, &provider_config).expect("reopen benchmark index");
        let open_us = open_started.elapsed().as_micros();
        let writer_memory_bytes = provider_config.writer_memory_bytes;
        drop(reopened);

        eprintln!(
            "tantivy_session_search_benchmark records={records} batches={} normalized_bytes={normalized_bytes} index_bytes={index_bytes} amplification_permille={amplification_permille} ingestion_us={ingestion_us} records_per_second={} commit_p50_us={commit_p50_us} commit_p95_us={commit_p95_us} commit_p99_us={commit_p99_us} query_runs={QUERY_RUNS} query_p50_us={query_p50_us} query_p95_us={query_p95_us} query_p99_us={query_p99_us} open_us={open_us} configured_writer_memory_bytes={writer_memory_bytes} hydration=not_measured_provider_has_no_canonical_access",
            records / BATCH_SIZE,
            u128::try_from(records)
                .unwrap_or(u128::MAX)
                .saturating_mul(1_000_000)
                .checked_div(ingestion_us)
                .unwrap_or(u128::MAX),
        );
        assert!(
            query_p95_us <= QUERY_P95_BUDGET_US,
            "ordinary query p95 {query_p95_us} us exceeds 100 ms budget"
        );
        assert!(
            amplification_permille <= MAX_AMPLIFICATION_PERMILLE,
            "index amplification {amplification_permille} permille exceeds 50% budget"
        );
    }

    #[test]
    fn interrupted_rebuild_marker_surfaces_rebuilding_and_blocks_use() {
        let root = tempfile::tempdir().expect("root");
        std::fs::write(
            root.path().join(REBUILD_MARKER_FILE),
            b"rebuild in progress\n",
        )
        .expect("marker");
        let plugin = TantivySearch::default();
        let config = config(root.path());

        let status = plugin.status(&config);
        assert_eq!(status.state, SearchProviderState::Rebuilding);
        assert!(plugin.ready_engine(&config).is_err());
    }

    #[test]
    fn transcript_provider_rejects_unmeasured_large_output_categories() {
        for content_kind in [
            SearchContentKind::ShellOutput,
            SearchContentKind::ToolOutput,
        ] {
            let mut config = ProviderConfig::default();
            config.sensitive_content.insert(content_kind);
            let error = config
                .validate()
                .expect_err("large output must fail closed");
            assert_eq!(error.code, "invalid_configuration");
            assert!(error.message.contains("measured deep-search provider"));
        }
    }

    #[test]
    fn sensitive_content_is_disabled_by_default_and_relative_storage_is_rejected() {
        let config = ProviderConfig::default();
        let content = config.allowed_content();
        assert!(!content.contains(&SearchContentKind::AssistantReasoning));
        assert!(!content.contains(&SearchContentKind::ShellOutput));
        assert!(!content.contains(&SearchContentKind::ToolArguments));
        assert!(!content.contains(&SearchContentKind::ToolOutput));
        assert!(confined_storage_root(Path::new("relative")).is_err());
    }

    #[test]
    fn enablement_and_purge_are_independent_lifecycle_controls() {
        let parent = tempfile::tempdir().expect("parent");
        let root = parent.path().join("provider-state");
        let enabled = config(&root);
        assert_eq!(
            TantivySearch::default().status(&enabled).state,
            SearchProviderState::Ready
        );
        let retained = root.join(INDEX_DIRECTORY).join("meta.json");
        assert!(retained.exists());

        let plugin = TantivySearch::default();
        assert_eq!(
            plugin.status(&ProviderConfig::default()).state,
            SearchProviderState::Disabled
        );
        assert!(retained.exists());

        assert_eq!(plugin.status(&enabled).state, SearchProviderState::Ready);
        assert!(retained.exists());

        assert_eq!(
            plugin.status(&ProviderConfig::default()).state,
            SearchProviderState::Disabled
        );
        assert!(retained.exists());

        let response = plugin.purge(
            &enabled,
            &PurgeSessionSearchRequest {
                provider_id: PLUGIN_ID.to_owned(),
                confirmation: PURGE_CONFIRMATION.to_owned(),
            },
        );
        assert!(response.is_ok());
        assert!(!root.exists());
        assert!(parent.path().exists());
    }
}
