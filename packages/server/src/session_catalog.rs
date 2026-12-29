//! Unified non-blocking session catalog snapshots.

use crate::ServerState;
use bcode_session::SessionCatalogEntry;
use bcode_session_import::ImportableSessionStatus;
use bcode_session_models::{SessionCatalogSourceStatus, SessionCatalogStatus};
use bcode_session_models::{SessionId, SessionImportSummary, SessionSummary, SessionTitleSource};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify, OnceCell, watch};

const NATIVE_SOURCE_ID: &str = "native";
const NATIVE_DISPLAY_NAME: &str = "Native Bcode sessions";

/// Server-owned session catalog cache.
#[derive(Debug)]
pub struct SessionCatalog {
    inner: Mutex<SessionCatalogInner>,
    revision_tx: watch::Sender<u64>,
    revision_rx: watch::Receiver<u64>,
    notify: Notify,
    import_sources: Mutex<BTreeMap<String, Arc<OnceCell<Vec<String>>>>>,
    #[cfg(test)]
    discovery_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
}

/// Revisions retained for changed-session deltas. Older gaps fall back to revision-only.
const MAX_CATALOG_CHANGES: usize = 1024;

#[derive(Debug, Default)]
struct SessionCatalogInner {
    revision: u64,
    /// Recent revisions and the single session each changed, or `None` when a revision
    /// cannot be attributed to one session (source loads, invalidation, refresh).
    changes: std::collections::VecDeque<(u64, Option<SessionId>)>,
    sources: BTreeMap<CatalogSourceKey, SourceCache>,
    import_plans: BTreeMap<PathBuf, Option<Vec<CatalogSourcePlan>>>,
    planning_generation: u64,
    native_scan: NativeScan,
    retry_import_plans: BTreeMap<PathBuf, std::time::Instant>,
    /// Whether the user asked to look for importable sessions since the daemon started.
    imports_requested: bool,
}

/// The daemon's startup search for sessions on disk that `catalog.db` does not name.
#[derive(Debug, Default)]
enum NativeScan {
    /// Finished, or never started because this process does not search.
    #[default]
    Settled,
    Running {
        /// A page said that it was not complete yet, so its reader waits for the end.
        reported: bool,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CatalogSourceKey {
    source_id: String,
    scope: CatalogSourceScope,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CatalogSourceScope {
    Global,
    WorkingDirectory(PathBuf),
}

#[derive(Debug, Clone)]
struct SourceMetadata {
    display_name: String,
}

#[derive(Debug, Clone)]
struct SourceCache {
    metadata: SourceMetadata,
    state: SourceCacheState,
    updated_at_ms: u64,
    generation: u64,
}

#[derive(Debug, Clone)]
enum SourceCacheState {
    Empty,
    Loading {
        sessions: Vec<SessionSummary>,
    },
    Loaded {
        sessions: Vec<SessionSummary>,
        diagnostics: SourceDiagnostics,
    },
    Failed {
        retry_at: std::time::Instant,
        message: String,
        sessions: Vec<SessionSummary>,
        diagnostics: SourceDiagnostics,
    },
}

#[derive(Debug, Clone, Default)]
struct SourceDiagnostics {}

#[derive(Debug, Clone)]
enum CatalogSourcePlan {
    /// Sessions owned by an in-memory manager, with no durable location claim.
    InMemory,
    /// Canonical sessions owned by one resolved state location.
    ///
    /// The primary location is loaded through the owning `SessionManager`. Additional
    /// readable locations are discovered read-only: no canonical database is opened, no
    /// lease or lock is taken, and nothing is migrated or repaired. Aggregated discovery
    /// confers no authority.
    Native { location: NativeLocation },
    Import {
        plugin_id: String,
        source_id: String,
        working_directory: PathBuf,
    },
}

/// One state location participating in aggregated native discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeLocation {
    location_id: String,
    profile: Option<String>,
    sessions_root: PathBuf,
    primary: bool,
}

impl NativeLocation {
    fn source_id(&self) -> String {
        if self.primary {
            NATIVE_SOURCE_ID.to_owned()
        } else {
            format!("{NATIVE_SOURCE_ID}:{}", self.location_id)
        }
    }

    fn display_name(&self) -> String {
        match (&self.profile, self.primary) {
            (Some(profile), true) => format!("{NATIVE_DISPLAY_NAME} [{profile}]"),
            (Some(profile), false) => format!("Bcode sessions [{profile}]"),
            (None, true) => NATIVE_DISPLAY_NAME.to_owned(),
            (None, false) => format!("Bcode sessions [{}]", self.location_id),
        }
    }

    fn summary(&self) -> bcode_session_models::SessionLocationSummary {
        bcode_session_models::SessionLocationSummary {
            location_id: self.location_id.clone(),
            profile: self.profile.clone(),
            primary: self.primary,
            ambiguous: false,
        }
    }
}

/// Point-in-time catalog response for one working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogSnapshot {
    pub sessions: Vec<SessionSummary>,
    pub status: SessionCatalogStatus,
    pub sources: Vec<SessionCatalogSourceStatus>,
    pub revision: u64,
}

impl Default for SessionCatalog {
    fn default() -> Self {
        let (revision_tx, revision_rx) = watch::channel(0);
        Self {
            inner: Mutex::default(),
            revision_tx,
            revision_rx,
            notify: Notify::new(),
            import_sources: Mutex::default(),
            #[cfg(test)]
            discovery_gate: Mutex::default(),
        }
    }
}

impl SessionCatalog {
    /// Subscribe to catalog revision changes.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision_rx.clone()
    }

    /// Say that pages of the primary location may miss sessions until [`Self::finish_native_scan`].
    pub async fn begin_native_scan(&self) {
        self.inner.lock().await.native_scan = NativeScan::Running { reported: false };
    }

    /// Record the end of the search, and announce it if a page was read while it ran.
    pub async fn finish_native_scan(&self, result: Result<(), String>) {
        let mut inner = self.inner.lock().await;
        let ended = result.map_or_else(NativeScan::Failed, |()| NativeScan::Settled);
        let before = std::mem::replace(&mut inner.native_scan, ended);
        if matches!(before, NativeScan::Running { reported: true }) {
            self.bump_revision(&mut inner);
        }
        drop(inner);
    }

    /// Status of a page of the primary location that is about to be read.
    async fn native_scan_status(&self) -> SessionCatalogStatus {
        match &mut self.inner.lock().await.native_scan {
            NativeScan::Settled => SessionCatalogStatus::Loaded,
            NativeScan::Running { reported } => {
                *reported = true;
                SessionCatalogStatus::Loading
            }
            NativeScan::Failed(error) => {
                SessionCatalogStatus::Degraded(format!("sessions may be missing: {error}"))
            }
        }
    }

    /// Return the current catalog revision without starting discovery or loading storage.
    #[must_use]
    pub fn revision(&self) -> u64 {
        *self.revision_rx.borrow()
    }

    /// Read the candidates of one location, and whether they are all there are.
    async fn location_page(
        &self,
        state: &ServerState,
        location: &NativeLocation,
        after: Option<bcode_session_models::SessionCatalogPosition>,
        include_boundary: bool,
        limit: usize,
    ) -> (
        Vec<bcode_session::SessionDiscoveryCandidate>,
        SessionCatalogStatus,
    ) {
        // Read the status first: a search that ends meanwhile has then added its sessions.
        let (status, page) = if location.primary {
            (
                self.native_scan_status().await,
                state
                    .sessions
                    .discovery_activity_page(after, include_boundary, limit)
                    .await,
            )
        } else {
            (
                SessionCatalogStatus::Loaded,
                bcode_session::SessionStore::new(&location.sessions_root)
                    .discovery_activity_page(after, include_boundary, limit)
                    .await,
            )
        };
        let damaged = page.as_ref().map_or(true, |page| {
            page.iter().any(|candidate| candidate.summary.is_none())
        });
        let status = if damaged {
            SessionCatalogStatus::Degraded(
                "native catalog metadata missing or unsupported; explicit maintenance required"
                    .into(),
            )
        } else {
            status
        };
        (page.unwrap_or_default(), status)
    }

    /// Read native candidates directly, without starting full catalog discovery.
    /// Empty filtered windows may carry a continuation; each location contributes at most
    /// 256 candidates and only one bounded merged window is returned.
    ///
    /// # Errors
    /// Returns an error for limits outside `1..=256`, text queries over 4096 bytes, invalid
    /// origin filters, relative directory scopes, changed cursor selections and unavailable
    /// cursor locations. Revision updates are permitted because pages are live keyset windows
    /// rather than coherent snapshots.
    pub async fn page_with_scope(
        &self,
        state: &Arc<ServerState>,
        scope: bcode_session_models::SessionDiscoveryScope,
        query: bcode_session_models::SessionCatalogQuery,
        cursor: Option<bcode_session_models::SessionCatalogCursor>,
        limit: usize,
    ) -> Result<bcode_session_models::SessionCatalogPage, String> {
        use bcode_session_models::{SessionCatalogCursor, SessionCatalogPage};
        validate_catalog_selection(&scope, &query, limit)?;
        let revision = *self.revision_rx.borrow();
        // Activity keysets are live windows, not revision-pinned snapshots. Unrelated
        // discovery completion or session updates must not make ordinary browsing fail.
        if let Some(cursor) = &cursor
            && (cursor.scope != scope || cursor.query != query)
        {
            return Err("catalog cursor selection changed; restart from the first page".into());
        }
        let locations = native_locations(state);
        if cursor
            .as_ref()
            .is_some_and(|cursor| cursor.location_index >= locations.len().max(1))
        {
            return Err("catalog cursor location is no longer available; restart".into());
        }
        let after = cursor.as_ref().and_then(|cursor| cursor.after);
        let mut candidates = Vec::new();
        let mut sources = Vec::new();
        for (index, location) in locations.iter().enumerate() {
            let include_boundary = cursor
                .as_ref()
                .is_some_and(|cursor| index > cursor.location_index);
            let (page, status) = self
                .location_page(state, location, after, include_boundary, limit)
                .await;
            candidates.extend(page.into_iter().map(|candidate| (index, candidate)));
            sources.push(SessionCatalogSourceStatus {
                source_id: location.source_id(),
                display_name: location.display_name(),
                updated_at_ms: 0,
                status,
            });
        }
        if locations.is_empty() {
            candidates.extend(
                state
                    .sessions
                    .loaded_catalog_activity_page(after, limit)
                    .await
                    .into_iter()
                    .map(|candidate| (0, candidate)),
            );
        }
        candidates.sort_by_key(|(index, candidate)| (candidate.position.sort_key(), *index));
        candidates.truncate(limit);
        let next_cursor =
            candidates
                .last()
                .filter(|_| candidates.len() == limit)
                .map(|(index, candidate)| SessionCatalogCursor {
                    scope: scope.clone(),
                    query: query.clone(),
                    revision,
                    location_index: *index,
                    after: Some(candidate.position),
                });
        let mut sessions = Vec::new();
        let mut unclassified_origin_count = 0;
        for (index, candidate) in candidates {
            if candidate.summary.is_none() && query.origin.is_some() {
                unclassified_origin_count += 1;
            }
            if let Some(mut session) = candidate.summary {
                if let Some(location) = locations.get(index) {
                    session.location = Some(location.summary());
                    let claims = exact_location_claims(state, session.id);
                    if let Some(location) = &mut session.location {
                        location.ambiguous =
                            claims.as_ref().map_or(true, |claims| claims.len() > 1);
                    }
                }
                sessions.push(session);
            }
        }
        let text = query.text.as_ref().map(|text| text.to_lowercase());
        sessions.retain(|session| {
            catalog_summary_matches(session, &scope, text.as_deref(), query.origin.as_ref())
        });
        Ok(SessionCatalogPage {
            unclassified_origin_count,
            sessions,
            catalog_status: self
                .page_status(&sources, &scope, text.as_deref(), query.origin.as_ref())
                .await,
            catalog_sources: sources,
            catalog_revision: revision,
            next_cursor,
        })
    }

    /// Whether a page may miss sessions: ones of its native `sources`, or ones of other
    /// applications that can be imported and match. Of the latter, what discovery knows of the
    /// directory is considered; none is started. Missing sessions say more than a search that
    /// still runs.
    async fn page_status(
        &self,
        sources: &[SessionCatalogSourceStatus],
        scope: &bcode_session_models::SessionDiscoveryScope,
        text: Option<&str>,
        origin: Option<&bcode_session_models::SessionOriginFilter>,
    ) -> SessionCatalogStatus {
        let any = |matches: fn(&SessionCatalogStatus) -> bool| {
            sources.iter().any(|source| matches(&source.status))
        };
        if any(|status| matches!(status, SessionCatalogStatus::Degraded(_))) {
            return SessionCatalogStatus::Degraded("native catalog requires maintenance".into());
        }
        let imports = self.page_import_status(scope, text, origin).await;
        if matches!(imports, SessionCatalogStatus::Loaded)
            && any(|status| matches!(status, SessionCatalogStatus::Loading))
        {
            return SessionCatalogStatus::Loading;
        }
        imports
    }

    /// Whether sessions that can be imported may be missing from a page.
    async fn page_import_status(
        &self,
        scope: &bcode_session_models::SessionDiscoveryScope,
        text: Option<&str>,
        origin: Option<&bcode_session_models::SessionOriginFilter>,
    ) -> SessionCatalogStatus {
        use bcode_session_models::SessionDiscoveryScope;
        let SessionDiscoveryScope::WorkingDirectory(directory) = scope else {
            return SessionCatalogStatus::Loaded;
        };
        // Sessions to import have no origin, so a page of one application's sessions misses none.
        if origin.is_some_and(|filter| !filter.matches(None)) {
            return SessionCatalogStatus::Loaded;
        }
        let directory = normalize_path(directory);
        let inner = self.inner.lock().await;
        import_status(&inner, &directory, text)
    }

    /// Return the current coherent catalog snapshot for a working directory.
    pub async fn snapshot(
        &self,
        state: &Arc<ServerState>,
        working_directory: &Path,
    ) -> SessionCatalogSnapshot {
        let working_directory = normalize_path(working_directory);
        self.ensure_sources(state, &working_directory).await;
        let hide_imported = import_setting(state, |imports| imports.hide_already_imported);
        let inner = self.inner.lock().await;
        snapshot_locked(&inner, &working_directory, hide_imported)
    }

    /// Return the IDs of the readable state locations claiming this session ID when more than
    /// one does, and an empty list otherwise.
    ///
    /// Ambiguity is reported from already-loaded catalog state only; this never triggers
    /// discovery, opens canonical storage, or takes a lease. Callers must refuse to open an
    /// ambiguous session as authoritative until explicit maintenance resolves the conflict.
    pub async fn ambiguous_location_ids(&self, session_id: SessionId) -> Vec<String> {
        let mut locations = BTreeSet::new();
        {
            let inner = self.inner.lock().await;
            for source in inner.sources.values() {
                for session in source.sessions() {
                    if session.id == session_id
                        && let Some(location) = &session.location
                    {
                        locations.insert(location.location_id.clone());
                    }
                }
            }
        }
        if locations.len() > 1 {
            locations.into_iter().collect()
        } else {
            Vec::new()
        }
    }

    /// Replace the primary native source with a fresh view from the session manager.
    pub async fn refresh_native_now(&self, state: &ServerState) {
        let generation = {
            let mut inner = self.inner.lock().await;
            let source = inner
                .sources
                .entry(native_source_key())
                .or_insert_with(|| SourceCache {
                    metadata: native_metadata(),
                    state: SourceCacheState::Empty,
                    updated_at_ms: 0,
                    generation: 0,
                });
            source.generation += 1;
            let generation = source.generation;
            drop(inner);
            generation
        };
        if state.sessions.session_store_root().is_none() {
            self.publish_source_result(
                native_source_key(),
                native_metadata(),
                load_in_memory_source(state).await,
                Some(generation),
            )
            .await;
            return;
        }
        let Some(location) = native_locations(state)
            .into_iter()
            .find(|location| location.primary)
        else {
            return;
        };
        let result = load_native_source(state, &location).await;
        self.publish_source_result(
            native_source_key(),
            native_metadata(),
            result,
            Some(generation),
        )
        .await;
    }

    /// Mark native sessions dirty so the next snapshot reloads them.
    pub async fn invalidate_native(&self) {
        self.invalidate_source_id(NATIVE_SOURCE_ID).await;
    }

    #[allow(clippy::significant_drop_tightening)]
    /// Update a materialized native session cache after a native session mutation.
    pub async fn upsert_native_session(&self, session: SessionSummary) {
        let session_id = session.id;
        let mut inner = self.inner.lock().await;
        let Some(source) = inner.sources.get_mut(&native_source_key()) else {
            return;
        };
        let sessions = match &mut source.state {
            SourceCacheState::Loaded { sessions, .. }
            | SourceCacheState::Failed { sessions, .. } => sessions,
            SourceCacheState::Empty | SourceCacheState::Loading { .. } => {
                source.generation += 1;
                source.state = SourceCacheState::Empty;
                source.updated_at_ms = current_unix_millis();
                self.bump_revision(&mut inner);
                return;
            }
        };
        if upsert_session(sessions, session) {
            source.generation += 1;
            source.updated_at_ms = current_unix_millis();
            self.bump_revision_for(&mut inner, Some(session_id));
        }
    }

    #[allow(clippy::significant_drop_tightening)]
    /// Remove a native session from a materialized native session cache.
    pub async fn remove_native_session(&self, session_id: SessionId) {
        let mut inner = self.inner.lock().await;
        let Some(source) = inner.sources.get_mut(&native_source_key()) else {
            return;
        };
        let sessions = match &mut source.state {
            SourceCacheState::Loaded { sessions, .. }
            | SourceCacheState::Failed { sessions, .. } => sessions,
            SourceCacheState::Empty | SourceCacheState::Loading { .. } => {
                source.generation += 1;
                source.state = SourceCacheState::Empty;
                source.updated_at_ms = current_unix_millis();
                self.bump_revision(&mut inner);
                return;
            }
        };
        let original_len = sessions.len();
        sessions.retain(|session| session.id != session_id);
        if sessions.len() != original_len {
            source.generation += 1;
            source.updated_at_ms = current_unix_millis();
            self.bump_revision_for(&mut inner, Some(session_id));
        }
    }

    /// How many directories importable sessions were looked for in.
    #[cfg(test)]
    pub async fn planned_imports(&self) -> usize {
        self.inner.lock().await.import_plans.len()
    }

    /// Force a catalog refresh for the selected sources.
    ///
    /// `None` or an empty `sources` selects all of them.
    pub async fn refresh(
        &self,
        state: &Arc<ServerState>,
        working_directory: &Path,
        sources: Option<&[String]>,
    ) -> SessionCatalogSnapshot {
        let working_directory = normalize_path(working_directory);
        // Source enumeration is cached independently of per-directory session discovery.
        // A refresh must discover newly available sources too. In-flight readers retain
        // their old cell, but cannot repopulate the invalidated cache.
        {
            let mut inner = self.inner.lock().await;
            inner.imports_requested |= sources.is_none_or(|sources| {
                sources.is_empty() || sources.iter().any(|source| source != NATIVE_SOURCE_ID)
            });
            inner.planning_generation += 1;
            inner.import_plans.clear();
            inner.retry_import_plans.clear();
            self.bump_revision(&mut inner);
            drop(inner);
        }
        self.import_sources.lock().await.clear();
        self.invalidate_sources(&working_directory, sources).await;
        self.snapshot(state, &working_directory).await
    }

    async fn import_source_ids(
        &self,
        plugin_id: &str,
        load: impl std::future::Future<Output = Result<Vec<String>, String>>,
    ) -> Vec<String> {
        let cell = {
            let mut sources = self.import_sources.lock().await;
            Arc::clone(sources.entry(plugin_id.to_owned()).or_default())
        };
        // OnceCell coalesces concurrent enumeration, releases initialization on
        // cancellation, and retains only successes so transient failures can retry.
        cell.get_or_try_init(|| load)
            .await
            .cloned()
            .unwrap_or_default()
    }

    async fn ensure_sources(&self, state: &Arc<ServerState>, working_directory: &Path) {
        if !import_setting(state, |imports| imports.auto_discover_on_startup)
            && !self.inner.lock().await.imports_requested
        {
            for plan in native_source_plans(state) {
                self.ensure_source(state, plan).await;
            }
            return;
        }
        let directory = working_directory.to_path_buf();
        let load_state = Arc::clone(state);
        let load_directory = directory.clone();
        self.ensure_sources_with_imports(state, directory, async move {
            source_plans(&load_state, &load_directory).await
        })
        .await;
    }

    async fn ensure_sources_with_imports(
        &self,
        state: &Arc<ServerState>,
        working_directory: PathBuf,
        imports: impl std::future::Future<Output = Vec<CatalogSourcePlan>> + Send + 'static,
    ) {
        for plan in native_source_plans(state) {
            self.ensure_source(state, plan).await;
        }
        let mut inner = self.inner.lock().await;
        let retry = inner
            .retry_import_plans
            .get(&working_directory)
            .is_some_and(|deadline| std::time::Instant::now() >= *deadline);
        if retry {
            inner.retry_import_plans.remove(&working_directory);
        }
        if let Some(plans) = inner.import_plans.get(&working_directory) {
            let plans = plans.clone().unwrap_or_default();
            let generation = inner.planning_generation;
            drop(inner);
            for plan in plans {
                self.ensure_source_for_generation(state, plan, Some(generation))
                    .await;
            }
            if !retry {
                return;
            }
            inner = self.inner.lock().await;
            // Another observer may already have started the retry.
            if inner
                .import_plans
                .get(&working_directory)
                .is_some_and(Option::is_none)
            {
                return;
            }
        }
        let generation = inner.planning_generation;
        inner.import_plans.insert(working_directory.clone(), None);
        self.bump_revision(&mut inner);
        drop(inner);
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let plans = imports.await;
            let catalog = &state.session_catalog;
            let enumeration_complete = catalog
                .import_sources
                .lock()
                .await
                .values()
                .all(|cell| cell.initialized());
            let mut inner = catalog.inner.lock().await;
            let mut retry_deadline = None;
            if inner.planning_generation == generation {
                if !enumeration_complete {
                    // Install successful providers' plans before retrying failed enumeration.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    inner
                        .retry_import_plans
                        .insert(working_directory.clone(), deadline);
                    retry_deadline = Some(deadline);
                }
                inner
                    .import_plans
                    .insert(working_directory.clone(), Some(plans));
                catalog.bump_revision(&mut inner);
            }
            drop(inner);
            let weak_state = Arc::downgrade(&state);
            drop(state);
            if let Some(deadline) = retry_deadline {
                notify_planning_retry(&weak_state, working_directory, generation, deadline).await;
            }
            drop(weak_state);
        });
    }

    async fn ensure_source(&self, state: &Arc<ServerState>, plan: CatalogSourcePlan) {
        self.ensure_source_for_generation(state, plan, None).await;
    }

    #[allow(clippy::significant_drop_tightening)]
    async fn ensure_source_for_generation(
        &self,
        state: &Arc<ServerState>,
        plan: CatalogSourcePlan,
        planning_generation: Option<u64>,
    ) {
        let key = plan.key();
        let metadata = plan.metadata();
        let generation = {
            let mut inner = self.inner.lock().await;
            if planning_generation.is_some_and(|generation| generation != inner.planning_generation)
            {
                return;
            }
            let source = inner
                .sources
                .entry(key.clone())
                .or_insert_with(|| SourceCache {
                    metadata: metadata.clone(),
                    state: SourceCacheState::Empty,
                    updated_at_ms: 0,
                    generation: 0,
                });
            source.metadata = metadata.clone();
            match source.state {
                SourceCacheState::Failed { retry_at, .. }
                    if std::time::Instant::now() < retry_at =>
                {
                    None
                }
                SourceCacheState::Empty | SourceCacheState::Failed { .. } => {
                    source.state = SourceCacheState::Loading {
                        sessions: source.sessions().to_vec(),
                    };
                    source.updated_at_ms = current_unix_millis();
                    source.generation += 1;
                    let generation = source.generation;
                    self.bump_revision(&mut inner);
                    Some(generation)
                }
                SourceCacheState::Loading { .. } | SourceCacheState::Loaded { .. } => None,
            }
        };
        let Some(generation) = generation else {
            return;
        };
        let state = Arc::clone(state);
        let catalog = Arc::clone(&state.session_catalog);
        tokio::spawn(async move {
            let key = plan.key();
            let metadata = plan.metadata();
            let labels = catalog_source_metric_labels(&key);
            if let CatalogSourcePlan::Native { location } = &plan
                && location.primary
                && !state.sessions.catalog_loaded()
            {
                let store = bcode_session::SessionStore::new(&location.sessions_root);
                let (mut pages, completion) = store.stream_catalog_pages();
                while let Some(mut page) = pages.recv().await {
                    for summary in &mut page {
                        summary.location = Some(location.summary());
                    }
                    let mut inner = catalog.inner.lock().await;
                    let Some(source) = inner.sources.get_mut(&key) else {
                        break;
                    };
                    if source.generation != generation {
                        break;
                    }
                    let SourceCacheState::Loading { sessions } = &mut source.state else {
                        break;
                    };
                    if !page.is_empty() {
                        merge_catalog_page(sessions, page);
                        source.updated_at_ms = current_unix_millis();
                        catalog.bump_revision(&mut inner);
                    }
                }
                drop(pages);
                // Missing or damaged disposable catalogs fall back to normal discovery.
                if let Err(error) = completion.await {
                    tracing::warn!(%error, "catalog page reader task failed");
                }
            }
            let load = state.metrics.time_result_async(
                "session.catalog.source_load",
                labels.clone(),
                Box::pin(load_source(&state, &plan)),
            );
            // Who looks again for the sessions of other programs does not need the earlier answer.
            // Dropping the call tells the plugin to stop.
            let result = tokio::select! {
                result = load => result,
                () = catalog.superseded(&key, generation), if plan.is_import() => return,
            };
            if let Ok(source) = &result {
                state.metrics.record_histogram_with_labels(
                    "session.catalog.source_load.sessions",
                    source.sessions.len() as u64,
                    labels,
                );
            }
            catalog
                .publish_source_result(key, metadata, result, Some(generation))
                .await;
        });
    }

    /// Wait until nobody needs the load that `generation` of a source stands for.
    async fn superseded(&self, key: &CatalogSourceKey, generation: u64) {
        let mut revisions = self.revision_tx.subscribe();
        loop {
            let current =
                (self.inner.lock().await.sources.get(key)).map(|source| source.generation);
            if current != Some(generation) {
                return;
            }
            if revisions.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    async fn invalidate_sources(&self, working_directory: &Path, sources: Option<&[String]>) {
        let refresh_all = sources.is_none_or(<[String]>::is_empty);
        let should_refresh = |source_id: &str| {
            refresh_all
                || sources.is_some_and(|sources| sources.iter().any(|source| source == source_id))
        };
        let mut changed = false;
        {
            let mut inner = self.inner.lock().await;
            for (key, source) in &mut inner.sources {
                let in_scope = matches!(key.scope, CatalogSourceScope::Global)
                    || matches!(&key.scope, CatalogSourceScope::WorkingDirectory(path) if path == working_directory);
                if in_scope && should_refresh(&key.source_id) {
                    source.generation += 1;
                    source.state = SourceCacheState::Empty;
                    source.updated_at_ms = current_unix_millis();
                    changed = true;
                }
            }
            if changed {
                self.bump_revision(&mut inner);
            }
            drop(inner);
        }
    }

    async fn invalidate_source_id(&self, source_id: &str) {
        let mut changed = false;
        {
            let mut inner = self.inner.lock().await;
            for (key, source) in &mut inner.sources {
                if key.source_id == source_id {
                    source.generation += 1;
                    source.state = SourceCacheState::Empty;
                    source.updated_at_ms = current_unix_millis();
                    changed = true;
                }
            }
            if changed {
                self.bump_revision(&mut inner);
            }
            drop(inner);
        }
    }

    #[cfg(test)]
    async fn apply_source_result(
        &self,
        key: CatalogSourceKey,
        metadata: SourceMetadata,
        result: Result<SourceLoadResult, String>,
    ) {
        self.publish_source_result(key, metadata, result, None)
            .await;
    }

    async fn publish_source_result(
        &self,
        key: CatalogSourceKey,
        metadata: SourceMetadata,
        result: Result<SourceLoadResult, String>,
        expected_generation: Option<u64>,
    ) {
        {
            let mut inner = self.inner.lock().await;
            if let Some(expected) = expected_generation
                && inner
                    .sources
                    .get(&key)
                    .is_none_or(|source| source.generation != expected)
            {
                return;
            }
            let source = inner.sources.entry(key).or_insert_with(|| SourceCache {
                metadata: metadata.clone(),
                state: SourceCacheState::Empty,
                updated_at_ms: 0,
                generation: 0,
            });
            source.generation += 1;
            source.metadata = metadata;
            source.updated_at_ms = current_unix_millis();
            source.state = match result {
                Ok(result) => SourceCacheState::Loaded {
                    sessions: result.sessions,
                    diagnostics: result.diagnostics,
                },
                Err(message) => SourceCacheState::Failed {
                    retry_at: std::time::Instant::now() + std::time::Duration::from_secs(5),
                    message,
                    // A late discovery error does not invalidate already published
                    // display metadata. Mutations fence and clear it separately.
                    sessions: source.sessions().to_vec(),
                    diagnostics: SourceDiagnostics::default(),
                },
            };
            self.bump_revision(&mut inner);
            drop(inner);
        }
    }

    fn bump_revision(&self, inner: &mut SessionCatalogInner) {
        self.bump_revision_for(inner, None);
    }

    fn bump_revision_for(&self, inner: &mut SessionCatalogInner, changed: Option<SessionId>) {
        inner.revision = inner.revision.saturating_add(1);
        inner.changes.push_back((inner.revision, changed));
        while inner.changes.len() > MAX_CATALOG_CHANGES {
            inner.changes.pop_front();
        }
        self.revision_tx.send_replace(inner.revision);
        self.notify.notify_waiters();
    }

    /// Distinct sessions changed after `from` through `through`, when every revision in that
    /// range is retained and attributable and at most
    /// [`bcode_session_models::MAX_SESSION_CATALOG_DELTA_IDS`] sessions changed.
    pub async fn changes_since(&self, from: u64, through: u64) -> Option<Vec<SessionId>> {
        if through <= from {
            return Some(Vec::new());
        }
        let inner = self.inner.lock().await;
        if inner.changes.front()?.0 > from.saturating_add(1) {
            return None;
        }
        let mut changed = BTreeSet::new();
        for (_, id) in inner
            .changes
            .iter()
            .filter(|(revision, _)| *revision > from && *revision <= through)
        {
            changed.insert((*id)?);
            if changed.len() > bcode_session_models::MAX_SESSION_CATALOG_DELTA_IDS {
                return None;
            }
        }
        drop(inner);
        Some(changed.into_iter().collect())
    }
}

// Retry pages replace matching retained rows; successful completion replaces the
// entire source, so rows absent from the final discovery do not survive forever.
fn merge_catalog_page(sessions: &mut Vec<SessionSummary>, page: Vec<SessionSummary>) {
    let incoming_ids = page
        .iter()
        .map(|summary| summary.id)
        .collect::<BTreeSet<_>>();
    sessions.retain(|summary| !incoming_ids.contains(&summary.id));
    sessions.extend(page);
}

#[derive(Debug, Clone)]
struct SourceLoadResult {
    sessions: Vec<SessionSummary>,
    diagnostics: SourceDiagnostics,
}

impl CatalogSourcePlan {
    const fn is_import(&self) -> bool {
        matches!(self, Self::Import { .. })
    }

    fn key(&self) -> CatalogSourceKey {
        match self {
            Self::InMemory => native_source_key(),
            Self::Native { location } => CatalogSourceKey {
                source_id: location.source_id(),
                scope: CatalogSourceScope::Global,
            },
            Self::Import {
                source_id,
                working_directory,
                ..
            } => CatalogSourceKey {
                source_id: source_id.clone(),
                scope: CatalogSourceScope::WorkingDirectory(normalize_path(working_directory)),
            },
        }
    }

    fn metadata(&self) -> SourceMetadata {
        match self {
            Self::InMemory => native_metadata(),
            Self::Native { location } => SourceMetadata {
                display_name: location.display_name(),
            },
            Self::Import { source_id, .. } => SourceMetadata {
                display_name: format!("Imported [{source_id}] sessions"),
            },
        }
    }
}

fn catalog_source_metric_labels(key: &CatalogSourceKey) -> bcode_metrics::MetricLabels {
    let mut labels = bcode_metrics::MetricLabels::new();
    labels.insert("source_id".to_owned(), key.source_id.clone());
    labels.insert(
        "scope".to_owned(),
        match &key.scope {
            CatalogSourceScope::Global => "global".to_owned(),
            CatalogSourceScope::WorkingDirectory(_) => "working_directory".to_owned(),
        },
    );
    labels
}

fn native_source_key() -> CatalogSourceKey {
    CatalogSourceKey {
        source_id: NATIVE_SOURCE_ID.to_owned(),
        scope: CatalogSourceScope::Global,
    }
}

fn native_metadata() -> SourceMetadata {
    SourceMetadata {
        display_name: NATIVE_DISPLAY_NAME.to_owned(),
    }
}

/// Resolve the state locations that participate in aggregated native discovery.
///
/// The primary location always participates. Additional readable locations come from
/// `[state] readable_profiles` in the daemon's startup configuration. Resolution failures are
/// skipped rather than propagated: a location that cannot be resolved must not prevent the rest
/// of the catalog from loading (`Domain-local durable failures remain isolated`).
fn native_locations(state: &ServerState) -> Vec<NativeLocation> {
    let Some(primary_sessions_root) = state.sessions.session_store_root() else {
        return Vec::new();
    };
    let Some(primary_id) = state.daemon_status.state_location_id.clone() else {
        return Vec::new();
    };
    let mut locations = vec![NativeLocation {
        location_id: primary_id.clone(),
        profile: None,
        sessions_root: primary_sessions_root,
        primary: true,
    }];

    // Resolved from the daemon's startup configuration, like its primary location, never
    // reacquired per call: session authorization consults these claims on every request.
    let resolved = if let Some(locations) = &state.locations {
        locations.clone()
    } else {
        let config = &state.startup_config.state;
        if config.readable_profiles.is_empty() {
            return locations;
        }
        let Ok(resolved) = bcode_config::resolve_state_location_set(
            config,
            &bcode_config::StateLocationSelection::default(),
        ) else {
            return locations;
        };
        resolved
    };
    for location in resolved.readable() {
        let location_id = location.id().as_str().to_owned();
        if location_id == primary_id
            || locations
                .iter()
                .any(|existing| existing.location_id == location_id)
        {
            continue;
        }
        locations.push(NativeLocation {
            location_id,
            profile: location.profile().map(str::to_owned),
            sessions_root: location.sessions_root().to_path_buf(),
            primary: false,
        });
    }
    locations
}

/// Exact, non-discovering canonical-directory claims across the configured readable roots.
/// Unavailable roots fail closed: they are not evidence of an absent claim.
pub(crate) fn exact_location_claims(state: &ServerState, id: SessionId) -> Result<Vec<String>, ()> {
    let mut claims = Vec::new();
    for location in native_locations(state) {
        std::fs::metadata(&location.sessions_root).map_err(|_| ())?;
        match std::fs::symlink_metadata(location.sessions_root.join(id.to_string())) {
            Ok(_) => claims.push(location.location_id),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(()),
        }
    }
    Ok(claims)
}

async fn load_in_memory_source(state: &ServerState) -> Result<SourceLoadResult, String> {
    let entries = state.sessions.all_session_catalog_entries().await;
    Ok(SourceLoadResult {
        diagnostics: native_source_diagnostics(&entries),
        sessions: entries
            .into_iter()
            .map(|entry| {
                let mut summary = entry.summary;
                summary.location = None;
                summary
            })
            .collect(),
    })
}

fn native_source_plans(state: &ServerState) -> Vec<CatalogSourcePlan> {
    let mut plans = native_locations(state)
        .into_iter()
        .map(|location| CatalogSourcePlan::Native { location })
        .collect::<Vec<_>>();
    if state.sessions.session_store_root().is_none() {
        plans.push(CatalogSourcePlan::InMemory);
    }
    plans
}

/// A `session_import` setting as configured now, or on when the configuration cannot be read.
fn import_setting(
    state: &ServerState,
    setting: impl FnOnce(&bcode_config::SessionImportConfig) -> bool,
) -> bool {
    if state.locations.is_some() {
        setting(&state.startup_config.session_import)
    } else {
        bcode_config::load_config().map_or(true, |config| setting(&config.session_import))
    }
}

async fn source_plans(state: &ServerState, working_directory: &Path) -> Vec<CatalogSourcePlan> {
    let mut plans = Vec::new();
    if !import_setting(state, |imports| imports.enabled) {
        return plans;
    }
    for plugin_id in crate::session_import::import_providers(state) {
        for source_id in state
            .session_catalog
            .import_source_ids(&plugin_id, Box::pin(import_source_ids(state, &plugin_id)))
            .await
        {
            plans.push(CatalogSourcePlan::Import {
                plugin_id: plugin_id.clone(),
                source_id,
                working_directory: working_directory.to_path_buf(),
            });
        }
    }
    plans
}

async fn load_source(
    state: &ServerState,
    plan: &CatalogSourcePlan,
) -> Result<SourceLoadResult, String> {
    #[cfg(test)]
    {
        let gate = state.session_catalog.discovery_gate.lock().await.clone();
        if let Some(gate) = gate {
            // Release opens discovery for subsequent generations too. Backfill or a
            // concurrent mutation can invalidate the first load without consuming
            // the test's only release and stranding its replacement.
            drop(gate.acquire().await.expect("discovery gate open"));
        }
    }
    match plan {
        CatalogSourcePlan::InMemory => load_in_memory_source(state).await,
        CatalogSourcePlan::Native { location } => {
            if location.primary {
                load_native_source(state, location).await
            } else {
                load_foreign_native_source(location).await
            }
        }
        CatalogSourcePlan::Import {
            plugin_id,
            source_id,
            working_directory,
        } => discover_import_source(state, plugin_id, source_id, working_directory).await,
    }
}

/// Discover sessions in a state location this daemon does not own.
///
/// Bounded and non-mutating by construction: it reads derived manifests plus canonical
/// directory presence through `SessionStore::discover_readable_session_summaries`, so it
/// opens no canonical database and takes no lease. An unavailable root (for example an
/// unmounted volume) yields a degraded source rather than failing the whole catalog.
async fn load_foreign_native_source(location: &NativeLocation) -> Result<SourceLoadResult, String> {
    let sessions_root = location.sessions_root.clone();
    let location_summary = location.summary();
    tokio::task::spawn_blocking(move || {
        let store = bcode_session::SessionStore::new(&sessions_root);
        let sessions = store
            .discover_readable_session_summaries()
            .map_err(|error| error.to_string())?;
        Ok(SourceLoadResult {
            sessions: sessions
                .into_iter()
                .map(|mut summary| {
                    summary.location = Some(location_summary.clone());
                    summary
                })
                .collect(),
            diagnostics: SourceDiagnostics::default(),
        })
    })
    .await
    .map_err(|error| format!("foreign session discovery task failed: {error}"))?
}

async fn load_native_source(
    state: &ServerState,
    location: &NativeLocation,
) -> Result<SourceLoadResult, String> {
    state
        .sessions
        .wait_catalog_loaded()
        .await
        .map_err(|error| error.to_string())?;
    let entries = state.sessions.all_session_catalog_entries().await;
    let diagnostics = native_source_diagnostics(&entries);
    let location_summary = location.summary();
    Ok(SourceLoadResult {
        sessions: entries
            .into_iter()
            .map(|entry| {
                let mut summary = entry.summary;
                summary.location = Some(location_summary.clone());
                summary
            })
            .collect(),
        diagnostics,
    })
}

fn import_source_result(sessions: Vec<SessionSummary>) -> SourceLoadResult {
    SourceLoadResult {
        sessions,
        diagnostics: SourceDiagnostics::default(),
    }
}

fn native_source_diagnostics(_entries: &[SessionCatalogEntry]) -> SourceDiagnostics {
    SourceDiagnostics::default()
}

fn snapshot_locked(
    inner: &SessionCatalogInner,
    working_directory: &Path,
    hide_imported: bool,
) -> SessionCatalogSnapshot {
    let native_sessions = inner
        .sources
        .get(&native_source_key())
        .map_or(&[][..], SourceCache::sessions);
    let own = OwnConversations::of(native_sessions);
    let mut sessions = Vec::new();
    let mut sources = Vec::new();
    // Resolve each distinct directory once per snapshot, not once per session.
    // Keep this cache local so symlink changes are observed on subsequent reads.
    let mut normalized_directories = BTreeMap::new();

    for (key, source) in &inner.sources {
        if !source_relevant_to_working_directory(key, working_directory) {
            continue;
        }
        sources.push(source_status(key, source));
        match &key.scope {
            // Native/global sources are filtered to the caller's working directory. Foreign
            // readable locations are discovered from derived manifests, where a session
            // without manifest metadata falls back to the store root as its working
            // directory, so those entries cannot be working-directory filtered without
            // hiding them entirely. Retain foreign sessions that carry no usable working
            // directory, and filter the ones that do.
            CatalogSourceScope::Global => sessions.extend(
                source
                    .sessions()
                    .iter()
                    .filter(|session| {
                        let is_foreign = session
                            .location
                            .as_ref()
                            .is_some_and(|location| !location.primary);
                        if is_foreign && session.updated_at_ms == 0 {
                            return true;
                        }
                        normalized_directories
                            .entry(session.working_directory.clone())
                            .or_insert_with(|| normalize_path(&session.working_directory))
                            .as_path()
                            == working_directory
                    })
                    .cloned(),
            ),
            CatalogSourceScope::WorkingDirectory(_) => sessions.extend(
                source
                    .sessions()
                    .iter()
                    .filter(|session| {
                        session.import.as_ref().is_none_or(|import| {
                            let is_own = own.are_run_as(import)
                                || (hide_imported && own.are_copied_from(import));
                            !is_own
                        })
                    })
                    .cloned(),
            ),
        }
    }

    sort_sessions(&mut sessions);
    mark_ambiguous_locations(&mut sessions);
    SessionCatalogSnapshot {
        status: import_planning_status(inner, working_directory)
            .unwrap_or_else(|| aggregate_status(sources.iter().map(|source| &source.status))),
        sessions,
        sources,
        revision: inner.revision,
    }
}

/// Why the import sources of a directory are not all known, or `None` when they are.
fn import_planning_status(
    inner: &SessionCatalogInner,
    working_directory: &Path,
) -> Option<SessionCatalogStatus> {
    let planning = inner
        .import_plans
        .get(working_directory)
        .is_some_and(|plans| {
            plans.as_ref().is_none_or(|plans| {
                plans
                    .iter()
                    .any(|plan| !inner.sources.contains_key(&plan.key()))
            })
        });
    if planning {
        return Some(SessionCatalogStatus::Loading);
    }
    inner
        .retry_import_plans
        .contains_key(working_directory)
        .then(|| {
            SessionCatalogStatus::Degraded(
                "Some import sources could not be enumerated; discovery will retry.".to_owned(),
            )
        })
}

/// Whether sessions of `working_directory` that match `text` can be imported, or may be, as far as
/// discovery knows its import sources.
fn import_status(
    inner: &SessionCatalogInner,
    working_directory: &Path,
    text: Option<&str>,
) -> SessionCatalogStatus {
    let sources = || {
        inner
            .sources
            .iter()
            .filter_map(|(key, source)| match &key.scope {
                CatalogSourceScope::WorkingDirectory(path) if path == working_directory => {
                    Some(source)
                }
                _ => None,
            })
    };
    // Discovery was for this directory; not every source names it again.
    let everywhere = bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories;
    let own = std::cell::LazyCell::new(|| {
        OwnConversations::of(
            inner
                .sources
                .get(&native_source_key())
                .map_or(&[][..], SourceCache::sessions),
        )
    });
    let importable = sources().flat_map(SourceCache::sessions).any(|session| {
        session.import.as_ref().is_some_and(|import| {
            import.imported_at_ms == 0
                && catalog_summary_matches(session, &everywhere, text, None)
                && !own.are_run_as(import)
                && !own.are_copied_from(import)
        })
    });
    // Sessions known to be missing say more than discovery that still runs or failed.
    if importable {
        return SessionCatalogStatus::Degraded(
            "sessions that can be imported require the compatibility listing API".into(),
        );
    }
    if let Some(status) = import_planning_status(inner, working_directory) {
        return status;
    }
    if sources().next().is_none() {
        return SessionCatalogStatus::Loaded;
    }
    match aggregate_status(&sources().map(SourceCache::status).collect::<Vec<_>>()) {
        // The page itself did not fail.
        SessionCatalogStatus::Failed(message) => SessionCatalogStatus::Degraded(message),
        status => status,
    }
}

/// Flag sessions whose ID is claimed by more than one readable state location.
///
/// Duplicate canonical roots are never merged automatically. Every claim is retained and
/// marked ambiguous so the conflict is visible; callers must refuse to open an ambiguous
/// session as authoritative until an explicit maintenance operation resolves it
/// (`Canonical history is never silently merged`, `Sensitive ambiguity fails closed`).
fn mark_ambiguous_locations(sessions: &mut [SessionSummary]) {
    let mut claims: BTreeMap<SessionId, BTreeSet<String>> = BTreeMap::new();
    for session in sessions.iter() {
        if let Some(location) = &session.location {
            claims
                .entry(session.id)
                .or_default()
                .insert(location.location_id.clone());
        }
    }
    for session in sessions.iter_mut() {
        let ambiguous = claims
            .get(&session.id)
            .is_some_and(|locations| locations.len() > 1);
        if ambiguous && let Some(location) = session.location.as_mut() {
            location.ambiguous = true;
        }
    }
}

impl SourceCache {
    fn status(&self) -> SessionCatalogStatus {
        match &self.state {
            SourceCacheState::Empty => SessionCatalogStatus::NotStarted,
            SourceCacheState::Loading { .. } => SessionCatalogStatus::Loading,
            SourceCacheState::Loaded { .. } => {
                let status = diagnostic_status(&self.metadata.display_name, self.diagnostics());
                status.unwrap_or(SessionCatalogStatus::Loaded)
            }
            SourceCacheState::Failed { message, .. } => {
                SessionCatalogStatus::Failed(message.clone())
            }
        }
    }

    fn sessions(&self) -> &[SessionSummary] {
        match &self.state {
            SourceCacheState::Loaded { sessions, .. }
            | SourceCacheState::Loading { sessions }
            | SourceCacheState::Failed { sessions, .. } => sessions,
            SourceCacheState::Empty => &[],
        }
    }

    fn diagnostics(&self) -> &SourceDiagnostics {
        static EMPTY: SourceDiagnostics = SourceDiagnostics {};
        match &self.state {
            SourceCacheState::Loaded { diagnostics, .. }
            | SourceCacheState::Failed { diagnostics, .. } => diagnostics,
            SourceCacheState::Empty | SourceCacheState::Loading { .. } => &EMPTY,
        }
    }
}

const fn diagnostic_status(
    _display_name: &str,
    _diagnostics: &SourceDiagnostics,
) -> Option<SessionCatalogStatus> {
    None
}

fn source_relevant_to_working_directory(key: &CatalogSourceKey, working_directory: &Path) -> bool {
    match &key.scope {
        CatalogSourceScope::Global => true,
        CatalogSourceScope::WorkingDirectory(path) => path == working_directory,
    }
}

/// The conversations of other programs that this daemon has as sessions of its own.
struct OwnConversations {
    /// The source and identity of each copy.
    copies: BTreeSet<(String, String)>,
    sessions: BTreeSet<String>,
}

impl OwnConversations {
    fn of(sessions: &[SessionSummary]) -> Self {
        let copies = sessions
            .iter()
            .filter_map(|session| session.import.as_ref())
            .filter(|import| import.imported_at_ms != 0)
            .map(|import| (import.source_id.clone(), import.external_session_id.clone()));
        Self {
            copies: copies.collect(),
            sessions: (sessions.iter().map(|session| session.id.to_string())).collect(),
        }
    }

    /// Whether an agent runs `import` for a session here, under the identity it got from it. An
    /// agent that chooses its own is known only to the store of the session, which no list opens.
    fn are_run_as(&self, import: &bcode_session_models::SessionImportSummary) -> bool {
        self.sessions.contains(&import.external_session_id)
    }

    fn are_copied_from(&self, import: &bcode_session_models::SessionImportSummary) -> bool {
        (self.copies).contains(&(import.source_id.clone(), import.external_session_id.clone()))
    }
}

fn source_status(key: &CatalogSourceKey, source: &SourceCache) -> SessionCatalogSourceStatus {
    SessionCatalogSourceStatus {
        source_id: key.source_id.clone(),
        display_name: source.metadata.display_name.clone(),
        status: source.status(),
        updated_at_ms: source.updated_at_ms,
    }
}

fn aggregate_status<'a>(
    statuses: impl IntoIterator<Item = &'a SessionCatalogStatus>,
) -> SessionCatalogStatus {
    let mut has_loading = false;
    let mut failures = Vec::new();
    let mut saw_status = false;
    for status in statuses {
        saw_status = true;
        match status {
            SessionCatalogStatus::NotStarted | SessionCatalogStatus::Loading => has_loading = true,
            SessionCatalogStatus::Failed(message) | SessionCatalogStatus::Degraded(message) => {
                failures.push(message.clone());
            }
            SessionCatalogStatus::Loaded => {}
        }
    }
    if has_loading || !saw_status {
        SessionCatalogStatus::Loading
    } else if failures.is_empty() {
        SessionCatalogStatus::Loaded
    } else {
        SessionCatalogStatus::Failed(failures.join("; "))
    }
}

async fn import_source_ids(state: &ServerState, plugin_id: &str) -> Result<Vec<String>, String> {
    crate::session_import::provider_sources(state, plugin_id)
        .await
        .map(|response| {
            response
                .sources
                .into_iter()
                .map(|source| source.source_id)
                .collect()
        })
        .map_err(|error| error.to_string())
}

async fn discover_import_source(
    state: &ServerState,
    plugin_id: &str,
    source_id: &str,
    working_directory: &Path,
) -> Result<SourceLoadResult, String> {
    let response = crate::session_import::provider_discover(
        state,
        plugin_id,
        bcode_session_import::DiscoverImportableSessionsRequest {
            source_id: None,
            working_directory: Some(working_directory.to_string_lossy().into_owned()),
            include_diagnostics: false,
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    for row in &response.sessions {
        if row.status == ImportableSessionStatus::Unavailable {
            tracing::warn!(source_id, "a part of an import source could not be read");
        }
    }
    let sessions = response
        .sessions
        .into_iter()
        .filter(|summary| {
            summary.status == ImportableSessionStatus::Available && summary.source_id == source_id
        })
        .map(importable_to_summary)
        .collect();
    Ok(import_source_result(sessions))
}

fn importable_to_summary(
    summary: bcode_session_import::ImportableSessionSummary,
) -> SessionSummary {
    let id = crate::session_import::external_session_id(
        &summary.source_id,
        &summary.external_session_id,
    );
    let name = Some(
        summary
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| summary.external_session_id.clone()),
    );
    SessionSummary {
        origin: None,
        automatic_title: None,
        automatic_title_source_sequence: None,
        parent_id: None,
        id,
        name: name.clone(),
        explicit_name: name,
        derived_title: None,
        title_source: SessionTitleSource::Imported,
        client_count: 0,
        created_at_ms: summary.created_at_ms.unwrap_or(0),
        updated_at_ms: summary.updated_at_ms.or(summary.created_at_ms).unwrap_or(0),
        working_directory: summary.working_directory.map_or_default(Into::into),
        import: Some(SessionImportSummary {
            content_digest: None,
            source_id: summary.source_id,
            source_display_name: summary.source_display_name,
            external_session_id: summary.external_session_id,
            imported_at_ms: 0,
        }),
        execution: None,
        // Importable external sessions are not owned by a Bcode state location until they
        // are imported, so they carry no owning-location label.
        location: None,
    }
}

fn upsert_session(sessions: &mut Vec<SessionSummary>, session: SessionSummary) -> bool {
    if let Some(existing) = sessions
        .iter_mut()
        .find(|existing| existing.id == session.id)
    {
        if *existing == session {
            false
        } else {
            *existing = session;
            true
        }
    } else {
        sessions.push(session);
        true
    }
}

fn sort_sessions(sessions: &mut [SessionSummary]) {
    sessions.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
            .then_with(|| left.id.cmp(&right.id))
    });
}

async fn notify_planning_retry(
    state: &std::sync::Weak<ServerState>,
    working_directory: PathBuf,
    generation: u64,
    deadline: std::time::Instant,
) {
    tokio::time::sleep_until(deadline.into()).await;
    if let Some(state) = state.upgrade() {
        let catalog = &state.session_catalog;
        let mut inner = catalog.inner.lock().await;
        if inner.planning_generation == generation
            && inner.retry_import_plans.get(&working_directory) == Some(&deadline)
        {
            // Observers perform the retry through normal source planning. No provider
            // work is started here when the catalog has no active observers.
            catalog.bump_revision(&mut inner);
        }
    }
}

fn catalog_summary_matches(
    session: &SessionSummary,
    scope: &bcode_session_models::SessionDiscoveryScope,
    text: Option<&str>,
    origin: Option<&bcode_session_models::SessionOriginFilter>,
) -> bool {
    session.is_picker_visible()
        && origin.is_none_or(|filter| filter.matches(session.origin.as_ref()))
        && match scope {
            bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories => true,
            bcode_session_models::SessionDiscoveryScope::WorkingDirectory(path) => {
                normalize_path(&session.working_directory) == normalize_path(path)
            }
        }
        && text.is_none_or(|text| {
            session.id.to_string().contains(text)
                || session
                    .title()
                    .is_some_and(|name| name.to_lowercase().contains(text))
                || session
                    .working_directory
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(text)
        })
}

fn validate_catalog_selection(
    scope: &bcode_session_models::SessionDiscoveryScope,
    query: &bcode_session_models::SessionCatalogQuery,
    limit: usize,
) -> Result<(), String> {
    if !(1..=256).contains(&limit) || query.text.as_ref().is_some_and(|text| text.len() > 4096) {
        return Err("catalog page limit must be 1..=256 and query at most 4096 bytes".into());
    }
    if let Some(filter) = &query.origin {
        filter
            .validate()
            .map_err(|error| format!("invalid catalog origin filter: {error}"))?;
    }
    if let bcode_session_models::SessionDiscoveryScope::WorkingDirectory(path) = scope
        && !path.is_absolute()
    {
        return Err("catalog working directory must be absolute".into());
    }
    Ok(())
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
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
    #[tokio::test]
    async fn deltas_name_attributed_sessions_and_fall_back_when_unattributable_or_unbounded() {
        use bcode_session_models::{MAX_SESSION_CATALOG_DELTA_IDS, SessionId};
        let catalog = super::SessionCatalog::default();
        let session = SessionId::new();
        let bump = |changed: Option<SessionId>| {
            let catalog = &catalog;
            async move {
                let mut inner = catalog.inner.lock().await;
                catalog.bump_revision_for(&mut inner, changed);
            }
        };
        let before = catalog.revision();
        bump(Some(session)).await;
        bump(Some(session)).await;
        let after = catalog.revision();
        assert_eq!(
            catalog.changes_since(before, after).await,
            Some(vec![session])
        );
        assert_eq!(catalog.changes_since(after, after).await, Some(Vec::new()));

        // An unattributable revision in range suppresses the delta.
        bump(None).await;
        assert_eq!(
            catalog.changes_since(before, catalog.revision()).await,
            None
        );
        let unattributed = catalog.revision();

        // More distinct sessions than one delta may name.
        for _ in 0..=MAX_SESSION_CATALOG_DELTA_IDS {
            bump(Some(SessionId::new())).await;
        }
        let bounded = catalog
            .changes_since(unattributed, unattributed + 2)
            .await
            .unwrap();
        assert_eq!(bounded.len(), 2);
        assert_eq!(
            catalog
                .changes_since(unattributed, catalog.revision())
                .await,
            None
        );

        // Revisions older than the retained window fall back to the revision alone.
        for _ in 0..super::MAX_CATALOG_CHANGES {
            bump(Some(session)).await;
        }
        assert_eq!(
            catalog
                .changes_since(unattributed, catalog.revision())
                .await,
            None
        );
        let recent = catalog.revision() - 1;
        assert_eq!(
            catalog.changes_since(recent, catalog.revision()).await,
            Some(vec![session])
        );
    }

    #[tokio::test]
    async fn activity_pages_survive_catalog_revision_updates() {
        use bcode_session_models::{SessionCatalogQuery, SessionDiscoveryScope};
        let manager = bcode_session::SessionManager::default();
        for _ in 0..3 {
            manager
                .create_session(None, "/project".into())
                .await
                .unwrap();
        }
        let state = std::sync::Arc::new(crate::tests::test_server_state(manager));
        let catalog = &state.session_catalog;
        let first = catalog
            .page_with_scope(
                &state,
                SessionDiscoveryScope::AllWorkingDirectories,
                SessionCatalogQuery::default(),
                None,
                1,
            )
            .await
            .unwrap();
        let updater = {
            let state = state.clone();
            tokio::spawn(async move {
                for _ in 0..8 {
                    let mut inner = state.session_catalog.inner.lock().await;
                    state.session_catalog.bump_revision(&mut inner);
                    drop(inner);
                    tokio::task::yield_now().await;
                }
            })
        };
        let next = catalog
            .page_with_scope(
                &state,
                SessionDiscoveryScope::AllWorkingDirectories,
                SessionCatalogQuery::default(),
                first.next_cursor,
                1,
            )
            .await
            .unwrap();
        updater.await.unwrap();
        assert_ne!(first.sessions[0].id, next.sessions[0].id);
        assert!(catalog.revision() > first.catalog_revision);
        let last = catalog
            .page_with_scope(
                &state,
                SessionDiscoveryScope::AllWorkingDirectories,
                SessionCatalogQuery::default(),
                next.next_cursor,
                1,
            )
            .await
            .unwrap();
        assert_ne!(next.sessions[0].id, last.sessions[0].id);
        drop(state);
    }

    fn single_location_state(root: &std::path::Path) -> std::sync::Arc<crate::ServerState> {
        let config = bcode_config::StateConfig {
            root: Some(root.to_path_buf()),
            sessions_root: Some(root.to_path_buf()),
            ..Default::default()
        };
        let mut raw =
            crate::tests::test_server_state(bcode_session::SessionManager::persistent_lazy(root));
        raw.locations = Some(
            bcode_config::resolve_state_location_set(
                &config,
                &bcode_config::StateLocationSelection::default(),
            )
            .unwrap(),
        );
        raw.daemon_status.state_location_id = raw
            .locations
            .as_ref()
            .map(|locations| locations.primary().id().as_str().to_owned());
        std::sync::Arc::new(raw)
    }

    /// Page through every candidate; returns sorted ids and the summed unclassified count.
    async fn collect_global_pages(
        state: &std::sync::Arc<crate::ServerState>,
        query: bcode_session_models::SessionCatalogQuery,
    ) -> (Vec<SessionId>, usize) {
        let mut cursor = None;
        let mut ids = Vec::new();
        let mut unclassified = 0;
        loop {
            let page = state
                .session_catalog
                .page_with_scope(
                    state,
                    bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories,
                    query.clone(),
                    cursor,
                    2,
                )
                .await
                .unwrap();
            unclassified += page.unclassified_origin_count;
            ids.extend(page.sessions.into_iter().map(|session| session.id));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        ids.sort();
        (ids, unclassified)
    }

    #[tokio::test]
    async fn origin_filters_page_by_app_and_report_unclassified_candidates() {
        use bcode_session_models::{
            SessionCatalogQuery, SessionOrigin, SessionOriginFilter, SessionVisibility,
        };
        let root = tempfile::tempdir().unwrap();
        let manager = bcode_session::SessionManager::persistent(root.path()).unwrap();
        let bdata = SessionOrigin::new("bdata").with_context("connection", "prod");
        let mut created = Vec::new();
        for origin in [
            Some(bdata.clone()),
            None,
            Some(SessionOrigin::new("bcode.code-review")),
            Some(bdata.clone().with_context("connection", "dev")),
            Some(bdata.clone().with_visibility(SessionVisibility::Background)),
            Some(bdata.clone()),
        ] {
            created.push(
                manager
                    .create_session_with_origin(None, root.path().to_path_buf(), origin)
                    .await
                    .unwrap()
                    .id,
            );
        }
        manager.flush_catalog_updates().await;
        manager.shutdown_catalog_updates().await;
        drop(manager);
        // The last bdata session's manifest is damaged, so its origin cannot be classified.
        let damaged = root
            .path()
            .join(created[5].to_string())
            .join("manifest.json");
        std::fs::write(damaged, b"damaged").unwrap();
        let state = single_location_state(root.path());
        let sorted = |indices: &[usize]| {
            let mut ids = indices
                .iter()
                .map(|index| created[*index])
                .collect::<Vec<_>>();
            ids.sort();
            ids
        };
        let by_origin = |filter: SessionOriginFilter| SessionCatalogQuery {
            text: None,
            origin: Some(filter),
        };

        let (ids, unclassified) =
            collect_global_pages(&state, by_origin(SessionOriginFilter::app("bdata"))).await;
        assert_eq!(
            ids,
            sorted(&[0, 3]),
            "background sessions stay out of pickers"
        );
        assert_eq!(unclassified, 1);
        let prod = SessionOriginFilter::app("bdata").with_context("connection", "prod");
        assert_eq!(
            collect_global_pages(&state, by_origin(prod)).await.0,
            sorted(&[0])
        );
        let (ids, unclassified) =
            collect_global_pages(&state, SessionCatalogQuery::default()).await;
        assert_eq!(ids, sorted(&[0, 1, 2, 3]));
        assert_eq!(unclassified, 0, "unfiltered pages classify nothing");
        assert!(
            state
                .session_catalog
                .page_with_scope(
                    &state,
                    bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories,
                    by_origin(SessionOriginFilter::app("Not Valid")),
                    None,
                    2,
                )
                .await
                .is_err()
        );
        drop(state);
    }

    #[tokio::test]
    async fn global_activity_pages_merge_readable_locations() {
        use bcode_session_models::{SessionCatalogQuery, SessionDiscoveryScope};
        let primary = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        for (root, activity) in [
            (primary.path(), 10),
            (foreign.path(), 40),
            (primary.path(), 30),
            (foreign.path(), 20),
        ] {
            let manager = bcode_session::SessionManager::persistent(root).unwrap();
            let mut session = manager
                .create_session(None, root.to_path_buf())
                .await
                .unwrap();
            drop(manager);
            session.updated_at_ms = 4_000_000_000_000 + activity;
            session.created_at_ms = 1;
            let manifest_path = root.join(session.id.to_string()).join("manifest.json");
            let mut manifest: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
            manifest["summary"] = serde_json::to_value(&session).unwrap();
            std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            let catalog = bcode_session::db::GlobalSessionDb::open_turso_in_root(root)
                .await
                .unwrap();
            catalog
                .upsert_sessions(root, std::slice::from_ref(&session))
                .await
                .unwrap();
            catalog.close().await.unwrap();
            expected.push(session);
        }
        expected.sort_by_key(|s| {
            (
                std::cmp::Reverse(s.updated_at_ms),
                std::cmp::Reverse(s.created_at_ms),
                s.id,
            )
        });
        let config = bcode_config::StateConfig {
            root: Some(primary.path().to_path_buf()),
            sessions_root: Some(primary.path().to_path_buf()),
            profile: std::collections::BTreeMap::from([(
                "foreign".into(),
                bcode_config::StateProfileConfig {
                    root: Some(foreign.path().to_path_buf()),
                    sessions_root: Some(foreign.path().to_path_buf()),
                },
            )]),
            readable_profiles: vec!["foreign".into()],
            ..Default::default()
        };
        let state = std::sync::Arc::new({
            let mut raw = crate::tests::test_server_state(
                bcode_session::SessionManager::persistent_lazy(primary.path()),
            );
            raw.locations = Some(
                bcode_config::resolve_state_location_set(
                    &config,
                    &bcode_config::StateLocationSelection::default(),
                )
                .unwrap(),
            );
            raw.daemon_status.state_location_id = raw
                .locations
                .as_ref()
                .map(|locations| locations.primary().id().as_str().to_owned());
            raw
        });
        let mut cursor = None;
        let mut found = Vec::new();
        loop {
            let page = state
                .session_catalog
                .page_with_scope(
                    &state,
                    SessionDiscoveryScope::AllWorkingDirectories,
                    SessionCatalogQuery::default(),
                    cursor,
                    2,
                )
                .await
                .unwrap();
            assert!(page.sessions.len() <= 2);
            found.extend(page.sessions.into_iter().map(|summary| summary.id));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(
            found,
            expected
                .iter()
                .map(|summary| summary.id)
                .collect::<Vec<_>>()
        );
        drop(state);
    }

    #[tokio::test]
    async fn global_pages_are_incomplete_until_the_startup_search_ends() {
        use bcode_session_models::SessionCatalogStatus;
        let root = tempfile::tempdir().unwrap();
        let state = single_location_state(root.path());
        let catalog = &state.session_catalog;
        let status = || async {
            let page = catalog
                .page_with_scope(
                    &state,
                    bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories,
                    bcode_session_models::SessionCatalogQuery::default(),
                    None,
                    2,
                )
                .await
                .unwrap();
            assert_eq!(page.catalog_sources[0].status, page.catalog_status);
            page.catalog_status
        };
        assert_eq!(status().await, SessionCatalogStatus::Loaded);

        // Nobody waits for a search that ends unseen.
        let before = catalog.revision();
        catalog.begin_native_scan().await;
        catalog.finish_native_scan(Ok(())).await;
        assert_eq!(catalog.revision(), before);

        catalog.begin_native_scan().await;
        assert_eq!(status().await, SessionCatalogStatus::Loading);
        assert_eq!(catalog.revision(), before);
        catalog.finish_native_scan(Ok(())).await;
        assert!(catalog.revision() > before, "the reader hears of the end");
        assert_eq!(status().await, SessionCatalogStatus::Loaded);

        catalog.begin_native_scan().await;
        catalog.finish_native_scan(Err("unreadable".into())).await;
        let page = catalog
            .page_with_scope(
                &state,
                bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories,
                bcode_session_models::SessionCatalogQuery::default(),
                None,
                2,
            )
            .await
            .unwrap();
        assert!(matches!(
            page.catalog_status,
            SessionCatalogStatus::Degraded(_)
        ));
        assert!(matches!(
            &page.catalog_sources[0].status,
            SessionCatalogStatus::Degraded(why) if why.contains("unreadable")
        ));
        drop(state);
    }

    #[tokio::test]
    async fn native_pages_continue_empty_filters_and_reject_changed_selection() {
        use bcode_session_models::{SessionCatalogQuery, SessionDiscoveryScope};
        let manager = bcode_session::SessionManager::default();
        let first = manager
            .create_session(None, std::path::PathBuf::from("/project-b"))
            .await
            .unwrap();
        let second = manager
            .create_session(None, std::path::PathBuf::from("/project-b"))
            .await
            .unwrap();
        let state = std::sync::Arc::new(crate::tests::test_server_state(manager));
        let scope = SessionDiscoveryScope::AllWorkingDirectories;
        let query = SessionCatalogQuery {
            origin: None,
            text: Some("not-a-session-title".into()),
        };
        let page = state
            .session_catalog
            .page_with_scope(&state, scope.clone(), query.clone(), None, 1)
            .await
            .unwrap();
        assert_eq!(
            page.sessions,
            [] as [bcode_session_models::SessionSummary; 0]
        );
        let cursor = page.next_cursor.unwrap();
        assert!(
            state
                .session_catalog
                .page_with_scope(
                    &state,
                    scope.clone(),
                    SessionCatalogQuery::default(),
                    Some(cursor.clone()),
                    1
                )
                .await
                .is_err()
        );
        assert!(
            state
                .session_catalog
                .page_with_scope(
                    &state,
                    SessionDiscoveryScope::WorkingDirectory("/project-b".into()),
                    query.clone(),
                    Some(cursor.clone()),
                    1
                )
                .await
                .is_err()
        );
        let next = state
            .session_catalog
            .page_with_scope(&state, scope.clone(), query, Some(cursor), 1)
            .await
            .unwrap();
        assert_eq!(
            next.sessions,
            [] as [bcode_session_models::SessionSummary; 0]
        );
        let one = state
            .session_catalog
            .page_with_scope(
                &state,
                scope.clone(),
                SessionCatalogQuery::default(),
                None,
                1,
            )
            .await
            .unwrap();
        let two = state
            .session_catalog
            .page_with_scope(
                &state,
                scope,
                SessionCatalogQuery::default(),
                one.next_cursor,
                1,
            )
            .await
            .unwrap();
        let mut ids = vec![one.sessions[0].id, two.sessions[0].id];
        ids.sort();
        let mut expected = vec![first.id, second.id];
        expected.sort();
        assert_eq!(ids, expected);
        assert!(
            two.sessions
                .iter()
                .all(|session| session.working_directory == std::path::Path::new("/project-b"))
        );
        drop(state);
    }

    #[tokio::test]
    async fn global_discovery_attach_preserves_cwd_and_history() {
        use bcode_session_models::{SessionCatalogQuery, SessionDiscoveryScope};
        let manager = bcode_session::SessionManager::default();
        let first = manager
            .create_session(None, "/project-b".into())
            .await
            .unwrap();
        let missing_root = tempfile::tempdir().unwrap();
        let missing_cwd = missing_root.path().join("unavailable-project-b");
        let missing = manager
            .create_session(None, missing_cwd.clone())
            .await
            .unwrap();
        let missing_attachment = manager
            .attach_session(missing.id, bcode_session_models::ClientId::new())
            .await
            .unwrap();
        assert_eq!(missing_attachment.session.working_directory, missing_cwd);
        assert!(!missing_attachment.session.working_directory.exists());
        drop(missing_attachment);
        drop(missing_root);
        let state = std::sync::Arc::new(crate::tests::test_server_state(manager));
        let before = state.sessions.session_history(first.id).await.unwrap();
        let attached = state
            .sessions
            .attach_session(first.id, bcode_session_models::ClientId::new())
            .await
            .unwrap();
        assert_eq!(
            attached.session.working_directory,
            std::path::Path::new("/project-b")
        );
        assert_eq!(
            state.sessions.session_history(first.id).await.unwrap(),
            before
        );
        assert!(
            state
                .session_catalog
                .page_with_scope(
                    &state,
                    SessionDiscoveryScope::AllWorkingDirectories,
                    SessionCatalogQuery {
                        origin: None,
                        text: Some(first.id.to_string())
                    },
                    None,
                    256
                )
                .await
                .unwrap()
                .sessions
                .iter()
                .any(|summary| summary.id == first.id)
        );
        drop(attached);
        drop(state);
    }

    #[tokio::test]
    async fn direct_page_claim_checks_reject_duplicate_and_unavailable_locations() {
        let primary = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let config = bcode_config::StateConfig {
            root: Some(primary.path().to_path_buf()),
            sessions_root: Some(primary.path().to_path_buf()),
            profile: std::collections::BTreeMap::from([(
                "foreign".into(),
                bcode_config::StateProfileConfig {
                    root: Some(foreign.path().to_path_buf()),
                    sessions_root: Some(foreign.path().to_path_buf()),
                },
            )]),
            readable_profiles: vec!["foreign".into()],
            ..Default::default()
        };
        let state = crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(primary.path()),
        );
        let resolved = bcode_config::resolve_state_location_set(
            &config,
            &bcode_config::StateLocationSelection::default(),
        )
        .unwrap();
        let state = std::sync::Arc::new({
            let mut state = state;
            state.daemon_status.state_location_id =
                Some(resolved.primary().id().as_str().to_owned());
            state.locations = Some(resolved);
            state
        });
        let id = SessionId::new();
        std::fs::create_dir(primary.path().join(id.to_string())).unwrap();
        std::fs::create_dir(foreign.path().join(id.to_string())).unwrap();
        let page = state
            .session_catalog
            .page_with_scope(
                &state,
                bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories,
                bcode_session_models::SessionCatalogQuery::default(),
                None,
                1,
            )
            .await
            .unwrap();
        assert!(matches!(
            page.catalog_status,
            bcode_session_models::SessionCatalogStatus::Degraded(_)
        ));
        assert_eq!(
            state.session_catalog.ambiguous_location_ids(id).await,
            [] as [std::string::String; 0]
        );
        assert_eq!(super::exact_location_claims(&state, id).unwrap().len(), 2);
        assert!(
            matches!(crate::ambiguous_session_location_response(&state, id).await, Some(bcode_ipc::Response::Err(error)) if error.code == "session_location_ambiguous")
        );
        std::fs::remove_dir(foreign.path().join(id.to_string())).unwrap();
        assert!(super::exact_location_claims(&state, id).is_ok());
        drop(foreign);
        assert!(
            matches!(crate::ambiguous_session_location_response(&state, id).await, Some(bcode_ipc::Response::Err(error)) if error.code == "session_location_unverifiable")
        );
        drop(state);
    }

    #[test]
    fn retry_pages_replace_matching_rows_without_losing_other_results() {
        let first = summary(SessionId::new(), None);
        let second = summary(SessionId::new(), None);
        let mut updated = first.clone();
        updated.name = Some("updated".to_owned());
        let mut sessions = vec![first, second.clone()];
        super::merge_catalog_page(&mut sessions, vec![updated.clone()]);
        assert_eq!(sessions, vec![second.clone(), updated.clone()]);
        super::merge_catalog_page(&mut sessions, vec![updated.clone()]);
        assert_eq!(sessions, vec![second, updated]);
    }

    #[tokio::test]
    async fn failed_source_is_observable_and_explicit_refresh_bypasses_backoff() {
        let root = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        ));
        let catalog = &state.session_catalog;
        let session = summary(SessionId::new(), None);
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Err("unavailable".to_owned()),
            )
            .await;
        let revision = catalog.revision();
        catalog
            .ensure_source(&state, super::CatalogSourcePlan::InMemory)
            .await;
        assert_eq!(catalog.revision(), revision);
        let snapshot = {
            let inner = catalog.inner.lock().await;
            super::snapshot_locked(&inner, root.path(), true)
        };
        assert!(matches!(
            snapshot.status,
            bcode_session_models::SessionCatalogStatus::Failed(_)
        ));
        // Display timestamps cannot delay a retry after its monotonic deadline.
        {
            let mut inner = catalog.inner.lock().await;
            let source = inner.sources.get_mut(&super::native_source_key()).unwrap();
            source.updated_at_ms = u64::MAX;
            let super::SourceCacheState::Failed { retry_at, .. } = &mut source.state else {
                panic!("failure must remain visible during backoff");
            };
            *retry_at = std::time::Instant::now();
            drop(inner);
        }
        catalog
            .ensure_source(&state, super::CatalogSourcePlan::InMemory)
            .await;
        let inner = catalog.inner.lock().await;
        assert_eq!(
            inner.sources[&super::native_source_key()].sessions(),
            &[session]
        );
        assert!(matches!(
            inner.sources[&super::native_source_key()].state,
            super::SourceCacheState::Loading { .. }
        ));
        drop(inner);
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Err("still unavailable".to_owned()),
            )
            .await;
        catalog.invalidate_native().await;
        catalog
            .ensure_source(&state, super::CatalogSourcePlan::InMemory)
            .await;
        let inner = catalog.inner.lock().await;
        let source = inner.sources[&super::native_source_key()].clone();
        drop(inner);
        assert!(matches!(
            source.state,
            super::SourceCacheState::Loading { .. }
        ));
        drop(state);
    }

    #[tokio::test]
    async fn loading_snapshot_retains_partial_results_and_mutations_invalidate_them() {
        let catalog = SessionCatalog::default();
        let session = summary(SessionId::new(), None);
        let directory = super::normalize_path(&session.working_directory);
        {
            let mut inner = catalog.inner.lock().await;
            inner.sources.insert(
                super::native_source_key(),
                super::SourceCache {
                    metadata: super::native_metadata(),
                    state: super::SourceCacheState::Loading {
                        sessions: vec![session.clone()],
                    },
                    generation: 1,
                    updated_at_ms: 1,
                },
            );
            let snapshot = super::snapshot_locked(&inner, &directory, true);
            drop(inner);
            assert_eq!(snapshot.sessions, vec![session.clone()]);
            assert!(matches!(
                snapshot.status,
                bcode_session_models::SessionCatalogStatus::Loading
            ));
        }
        catalog
            .publish_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Err("discovery unavailable".to_owned()),
                Some(1),
            )
            .await;
        {
            let inner = catalog.inner.lock().await;
            let snapshot = super::snapshot_locked(&inner, &directory, true);
            drop(inner);
            assert_eq!(snapshot.sessions, vec![session.clone()]);
            assert!(!matches!(
                snapshot.status,
                bcode_session_models::SessionCatalogStatus::Loaded
                    | bcode_session_models::SessionCatalogStatus::Loading
            ));
        }
        catalog.remove_native_session(session.id).await;
        let inner = catalog.inner.lock().await;
        let source = inner.sources[&super::native_source_key()].clone();
        drop(inner);
        assert_eq!(source.generation, 3);
        assert_eq!(source.sessions(), []);
        assert!(matches!(
            source.state,
            super::SourceCacheState::Failed { .. }
        ));
        catalog
            .publish_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session],
                    diagnostics: SourceDiagnostics::default(),
                }),
                Some(1),
            )
            .await;
        let inner = catalog.inner.lock().await;
        assert_eq!(inner.sources[&super::native_source_key()].sessions(), []);
        drop(inner);
    }

    /// A session of another application that can be imported.
    fn importable() -> SessionSummary {
        SessionSummary {
            import: Some(bcode_session_models::SessionImportSummary {
                content_digest: None,
                source_id: "other-app".into(),
                source_display_name: "Other".into(),
                external_session_id: "external".into(),
                imported_at_ms: 0,
            }),
            ..summary(SessionId::new(), None)
        }
    }

    /// Discovery of `importable` sessions in `directory` ended.
    async fn discovered(
        catalog: &SessionCatalog,
        directory: &std::path::Path,
        result: Result<Vec<SessionSummary>, String>,
    ) {
        let key = super::CatalogSourceKey {
            source_id: "other-app".into(),
            scope: super::CatalogSourceScope::WorkingDirectory(super::normalize_path(directory)),
        };
        let result = result.map(|sessions| SourceLoadResult {
            sessions,
            diagnostics: SourceDiagnostics::default(),
        });
        catalog
            .apply_source_result(key, super::native_metadata(), result)
            .await;
    }

    /// Agents write logs also of the conversations that they have for a session here.
    #[tokio::test]
    async fn a_conversation_that_an_agent_has_for_a_session_here_is_listed_once() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().canonicalize().unwrap();
        let sessions = root.path().join("sessions");
        let manager = bcode_session::SessionManager::persistent(&sessions).unwrap();
        let own = manager.create_session(None, project.clone()).await.unwrap();
        manager.flush_catalog_updates().await;
        let state = single_location_state(&sessions);
        let catalog = &state.session_catalog;
        let page = || {
            let scope =
                bcode_session_models::SessionDiscoveryScope::WorkingDirectory(project.clone());
            let query = bcode_session_models::SessionCatalogQuery::default();
            catalog.page_with_scope(&state, scope, query, None, 10)
        };
        let native = SourceLoadResult {
            sessions: vec![own.clone()],
            diagnostics: SourceDiagnostics::default(),
        };
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(native),
            )
            .await;
        let mut run_here = importable();
        run_here.import.as_mut().unwrap().external_session_id = own.id.to_string();
        discovered(catalog, &project, Ok(vec![run_here.clone()])).await;
        assert_eq!(
            page().await.unwrap().catalog_status,
            bcode_session_models::SessionCatalogStatus::Loaded,
            "nothing is missing"
        );
        let other = importable();
        discovered(catalog, &project, Ok(vec![run_here, other.clone()])).await;
        for hide_imported in [true, false] {
            let inner = catalog.inner.lock().await;
            let listed = super::snapshot_locked(&inner, &project, hide_imported).sessions;
            drop(inner);
            let mut listed: Vec<_> = listed.iter().map(|session| session.id).collect();
            listed.sort_unstable();
            let mut expected = [own.id, other.id];
            expected.sort_unstable();
            assert_eq!(listed, expected);
        }
        drop(state);
    }

    #[tokio::test]
    async fn a_directory_page_is_degraded_only_when_sessions_are_missing() {
        use bcode_session_models::{
            SessionCatalogQuery, SessionCatalogStatus, SessionDiscoveryScope, SessionOriginFilter,
        };
        let root = tempfile::tempdir().unwrap();
        let project = root.path().canonicalize().unwrap();
        let sessions = root.path().join("sessions");
        let manager = bcode_session::SessionManager::persistent(&sessions).unwrap();
        let native = manager
            .create_session(None, project.clone())
            .await
            .unwrap()
            .id;
        manager.flush_catalog_updates().await;
        let state = single_location_state(&sessions);
        let page = |query| {
            state.session_catalog.page_with_scope(
                &state,
                SessionDiscoveryScope::WorkingDirectory(project.clone()),
                query,
                None,
                10,
            )
        };
        let of_an_app = || SessionCatalogQuery {
            text: None,
            origin: Some(SessionOriginFilter::app("bcode.code-review")),
        };
        let complete = page(SessionCatalogQuery::default()).await.unwrap();
        assert_eq!(complete.sessions.len(), 1);
        assert_eq!(complete.sessions[0].id, native);
        assert_eq!(complete.catalog_status, SessionCatalogStatus::Loaded);

        discovered(&state.session_catalog, &project, Ok(vec![importable()])).await;
        let partial = page(SessionCatalogQuery::default()).await.unwrap();
        assert!(matches!(
            partial.catalog_status,
            SessionCatalogStatus::Degraded(_)
        ));
        // No session of another application is missing from the sessions of one application.
        let filtered = page(of_an_app()).await.unwrap();
        assert_eq!(filtered.catalog_status, SessionCatalogStatus::Loaded);

        // While the search at daemon start runs, only the page that misses nothing else says so.
        state.session_catalog.begin_native_scan().await;
        let filtered = page(of_an_app()).await.unwrap();
        assert_eq!(filtered.catalog_status, SessionCatalogStatus::Loading);
        let partial = page(SessionCatalogQuery::default()).await.unwrap();
        assert!(matches!(
            partial.catalog_status,
            SessionCatalogStatus::Degraded(_)
        ));
        state.session_catalog.finish_native_scan(Ok(())).await;

        std::fs::write(
            sessions.join(native.to_string()).join("manifest.json"),
            b"damaged",
        )
        .unwrap();
        let damaged = page(of_an_app()).await.unwrap();
        assert!(matches!(
            damaged.catalog_status,
            SessionCatalogStatus::Degraded(_)
        ));
        drop(state);
    }

    #[tokio::test]
    async fn a_directory_page_tells_whether_discovery_failed_or_still_runs() {
        use bcode_session_models::{SessionCatalogStatus, SessionDiscoveryScope};
        let catalog = SessionCatalog::default();
        let root = tempfile::tempdir().unwrap();
        let directory = super::normalize_path(root.path());
        let scope = SessionDiscoveryScope::WorkingDirectory(directory.clone());
        let status = || catalog.page_status(&[], &scope, None, None);
        assert_eq!(status().await, SessionCatalogStatus::Loaded);

        discovered(&catalog, &directory, Ok(vec![importable()])).await;
        assert!(matches!(status().await, SessionCatalogStatus::Degraded(_)));
        // Imported by now, which leaves nothing to miss.
        let mut imported = importable();
        imported.import.as_mut().unwrap().imported_at_ms = 1;
        let native = SourceLoadResult {
            sessions: vec![imported],
            diagnostics: SourceDiagnostics::default(),
        };
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(native),
            )
            .await;
        assert_eq!(status().await, SessionCatalogStatus::Loaded);

        discovered(&catalog, &directory, Err("unreadable".into())).await;
        assert!(matches!(status().await, SessionCatalogStatus::Degraded(_)));
        discovered(&catalog, &directory, Ok(Vec::new())).await;
        assert_eq!(status().await, SessionCatalogStatus::Loaded);

        let mut inner = catalog.inner.lock().await;
        inner.import_plans.insert(directory.clone(), None);
        drop(inner);
        assert_eq!(status().await, SessionCatalogStatus::Loading);
        let mut inner = catalog.inner.lock().await;
        inner
            .import_plans
            .insert(directory.clone(), Some(Vec::new()));
        inner
            .retry_import_plans
            .insert(directory.clone(), std::time::Instant::now());
        drop(inner);
        assert!(matches!(status().await, SessionCatalogStatus::Degraded(_)));
    }

    #[tokio::test]
    async fn imports_known_to_be_missing_are_reported_while_discovery_runs() {
        use bcode_session_models::{SessionCatalogStatus, SessionDiscoveryScope};
        let catalog = SessionCatalog::default();
        let root = tempfile::tempdir().unwrap();
        let directory = super::normalize_path(root.path());
        let scope = SessionDiscoveryScope::WorkingDirectory(directory.clone());
        let status = |text| catalog.page_status(&[], &scope, text, None);
        discovered(&catalog, &directory, Ok(vec![importable()])).await;

        // The sources are being listed again.
        let mut inner = catalog.inner.lock().await;
        inner.import_plans.insert(directory.clone(), None);
        drop(inner);
        assert!(matches!(
            status(None).await,
            SessionCatalogStatus::Degraded(_)
        ));
        // None that is known matches this text.
        assert_eq!(
            status(Some("no such session")).await,
            SessionCatalogStatus::Loading
        );

        // The source itself is being read again.
        let mut inner = catalog.inner.lock().await;
        inner.import_plans.clear();
        for source in inner.sources.values_mut() {
            source.state = super::SourceCacheState::Loading {
                sessions: vec![importable()],
            };
        }
        drop(inner);
        assert!(matches!(
            status(None).await,
            SessionCatalogStatus::Degraded(_)
        ));
        assert_eq!(
            status(Some("no such session")).await,
            SessionCatalogStatus::Loading
        );
    }

    #[tokio::test]
    async fn failed_planning_is_degraded_without_hiding_native_results() {
        let catalog = SessionCatalog::default();
        let session = summary(SessionId::new(), None);
        let directory = super::normalize_path(&session.working_directory);
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        let mut inner = catalog.inner.lock().await;
        inner
            .import_plans
            .insert(directory.clone(), Some(Vec::new()));
        inner
            .retry_import_plans
            .insert(directory.clone(), std::time::Instant::now());
        let snapshot = super::snapshot_locked(&inner, &directory, true);
        assert!(matches!(
            snapshot.status,
            bcode_session_models::SessionCatalogStatus::Degraded(_)
        ));
        assert_eq!(snapshot.sessions, vec![session.clone()]);
        inner.import_plans.insert(directory.clone(), None);
        assert!(matches!(
            super::snapshot_locked(&inner, &directory, true).status,
            bcode_session_models::SessionCatalogStatus::Loading
        ));
        inner
            .import_plans
            .insert(directory.clone(), Some(Vec::new()));
        inner.retry_import_plans.remove(&directory);
        let snapshot = super::snapshot_locked(&inner, &directory, true);
        drop(inner);
        assert!(matches!(
            snapshot.status,
            bcode_session_models::SessionCatalogStatus::Loaded
        ));
        assert_eq!(snapshot.sessions, vec![session]);
    }

    #[tokio::test]
    async fn retry_deadline_notifies_observers_but_rejects_obsolete_generation() {
        let root = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        ));
        let catalog = &state.session_catalog;
        let deadline = std::time::Instant::now();
        catalog
            .inner
            .lock()
            .await
            .retry_import_plans
            .insert(root.path().to_path_buf(), deadline);
        let mut revisions = catalog.subscribe();
        revisions.borrow_and_update();
        super::notify_planning_retry(
            &std::sync::Arc::downgrade(&state),
            root.path().to_path_buf(),
            0,
            deadline,
        )
        .await;
        assert!(revisions.has_changed().unwrap());
        revisions.borrow_and_update();
        catalog.inner.lock().await.planning_generation = 1;
        super::notify_planning_retry(
            &std::sync::Arc::downgrade(&state),
            root.path().to_path_buf(),
            0,
            deadline,
        )
        .await;
        assert!(!revisions.has_changed().unwrap());
        super::notify_planning_retry(
            &std::sync::Arc::downgrade(&state),
            root.path().to_path_buf(),
            1,
            deadline + std::time::Duration::from_millis(1),
        )
        .await;
        assert!(!revisions.has_changed().unwrap());
        let weak = std::sync::Arc::downgrade(&state);
        drop(state);
        assert!(weak.upgrade().is_none());
        super::notify_planning_retry(&weak, root.path().to_path_buf(), 1, deadline).await;
        drop(weak);
    }

    #[tokio::test]
    async fn stale_planning_generation_cannot_install_source() {
        let root = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        ));
        let catalog = &state.session_catalog;
        catalog.inner.lock().await.planning_generation = 1;
        let revision = catalog.revision();
        catalog
            .ensure_source_for_generation(&state, super::CatalogSourcePlan::InMemory, Some(0))
            .await;
        assert_eq!(catalog.revision(), revision);
        assert!(catalog.inner.lock().await.sources.is_empty());
        catalog
            .ensure_source_for_generation(&state, super::CatalogSourcePlan::InMemory, Some(1))
            .await;
        assert!(catalog.revision() > revision);
        assert!(
            catalog
                .inner
                .lock()
                .await
                .sources
                .contains_key(&super::native_source_key())
        );
        drop(state);
    }
    #[tokio::test]
    async fn partial_enumeration_retains_successful_plans_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        ));
        let catalog = &state.session_catalog;
        catalog
            .import_source_ids("failed", async { Err("unavailable".to_owned()) })
            .await;
        let mut revisions = catalog.subscribe();
        catalog
            .ensure_sources_with_imports(&state, root.path().to_path_buf(), async {
                vec![super::CatalogSourcePlan::InMemory]
            })
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let complete = {
                    let inner = catalog.inner.lock().await;
                    inner.retry_import_plans.contains_key(root.path())
                };
                if complete {
                    break;
                }
                revisions.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let inner = catalog.inner.lock().await;
        let plans = inner.import_plans[root.path()].as_ref().unwrap();
        assert_eq!(plans.len(), 1);
        assert!(matches!(plans[0], super::CatalogSourcePlan::InMemory));
        drop(inner);
        catalog
            .ensure_sources_with_imports(&state, root.path().to_path_buf(), async {
                panic!("observation must not retry before backoff expires")
            })
            .await;
        tokio::task::yield_now().await;
        assert!(catalog.inner.lock().await.import_plans[root.path()].is_some());
        catalog
            .inner
            .lock()
            .await
            .retry_import_plans
            .insert(root.path().to_path_buf(), std::time::Instant::now());
        let (started, received) = tokio::sync::oneshot::channel();
        catalog
            .ensure_sources_with_imports(&state, root.path().to_path_buf(), async move {
                started.send(()).unwrap();
                Vec::new()
            })
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(5), received)
            .await
            .unwrap()
            .unwrap();
        drop(state);
    }
    #[tokio::test]
    async fn native_discovery_starts_before_blocked_import_enumeration() {
        let root = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        ));
        {
            let (release, blocked) = tokio::sync::oneshot::channel();
            let planning = state.session_catalog.ensure_sources_with_imports(
                &state,
                root.path().to_path_buf(),
                async move {
                    blocked.await.unwrap();
                    Vec::new()
                },
            );
            tokio::pin!(planning);
            assert!(futures::poll!(&mut planning).is_ready());
            let inner = state.session_catalog.inner.lock().await;
            assert!(matches!(
                inner.sources[&super::native_source_key()].state,
                super::SourceCacheState::Loading { .. }
            ));
            assert_eq!(
                super::snapshot_locked(&inner, root.path(), true).status,
                bcode_session_models::SessionCatalogStatus::Loading
            );
            drop(inner);
            let mut session = summary(SessionId::new(), None);
            session.working_directory = root.path().canonicalize().unwrap();
            // Seed useful metadata while provider planning is deliberately blocked.
            state
                .session_catalog
                .apply_source_result(
                    super::native_source_key(),
                    super::native_metadata(),
                    Ok(SourceLoadResult {
                        sessions: vec![session.clone()],
                        diagnostics: SourceDiagnostics::default(),
                    }),
                )
                .await;
            // Use the same normalized scope as the public listing operation.
            {
                let mut inner = state.session_catalog.inner.lock().await;
                let pending = inner.import_plans.remove(root.path()).unwrap();
                inner
                    .import_plans
                    .insert(session.working_directory.clone(), pending);
            }
            {
                let listing = crate::session_operations::list(&state, &session.working_directory);
                tokio::pin!(listing);
                let std::task::Poll::Ready(result) = futures::poll!(&mut listing) else {
                    panic!("useful application results waited for import enumeration");
                };
                let snapshot = result.unwrap();
                assert_eq!(snapshot.sessions, vec![session.clone()]);
                assert_eq!(
                    snapshot.status,
                    bcode_session_models::SessionCatalogStatus::Loading
                );
            }
            release.send(()).unwrap();
        }
        drop(state);
    }
    #[tokio::test]
    async fn native_mutations_during_discovery_require_fresh_load() {
        for delete in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let state = std::sync::Arc::new(crate::tests::test_server_state(
                bcode_session::SessionManager::persistent_lazy(root.path()),
            ));
            let catalog = &state.session_catalog;
            let session = summary(SessionId::new(), None);
            catalog.inner.lock().await.sources.insert(
                super::native_source_key(),
                super::SourceCache {
                    metadata: super::native_metadata(),
                    state: super::SourceCacheState::Loading {
                        sessions: Vec::new(),
                    },
                    updated_at_ms: 0,
                    generation: 1,
                },
            );
            let revision = catalog.revision();
            if delete {
                catalog.remove_native_session(session.id).await;
            } else {
                catalog.upsert_native_session(session.clone()).await;
            }
            assert!(catalog.revision() > revision);
            catalog
                .publish_source_result(
                    super::native_source_key(),
                    super::native_metadata(),
                    Ok(SourceLoadResult {
                        sessions: vec![session],
                        diagnostics: SourceDiagnostics::default(),
                    }),
                    Some(1),
                )
                .await;
            let inner = catalog.inner.lock().await;
            assert!(matches!(
                inner.sources[&super::native_source_key()].state,
                super::SourceCacheState::Empty
            ));
            assert_eq!(inner.sources[&super::native_source_key()].sessions(), []);
            drop(inner);
            let mut revisions = catalog.subscribe();
            catalog
                .ensure_source(&state, super::CatalogSourcePlan::InMemory)
                .await;
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let loaded = {
                        let inner = catalog.inner.lock().await;
                        matches!(
                            inner.sources[&super::native_source_key()].state,
                            super::SourceCacheState::Loaded { .. }
                        )
                    };
                    if loaded {
                        break;
                    }
                    revisions.changed().await.unwrap();
                }
            })
            .await
            .expect("invalidated discovery must complete a fresh load");
            let inner = catalog.inner.lock().await;
            assert_eq!(inner.sources[&super::native_source_key()].sessions(), []);
            drop(inner);
            drop(state);
        }
    }
    #[tokio::test]
    async fn native_mutations_fence_pending_refresh_publication() {
        let catalog = SessionCatalog::default();
        let original = summary(SessionId::new(), None);
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![original.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        let generation = catalog.inner.lock().await.sources[&super::native_source_key()].generation;
        let mut renamed = original.clone();
        renamed.explicit_name = Some("renamed".to_owned());
        catalog.upsert_native_session(renamed.clone()).await;
        catalog
            .publish_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![original.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
                Some(generation),
            )
            .await;
        assert_eq!(
            catalog.inner.lock().await.sources[&super::native_source_key()].sessions(),
            &[renamed]
        );
        let generation = catalog.inner.lock().await.sources[&super::native_source_key()].generation;
        catalog.remove_native_session(original.id).await;
        catalog
            .publish_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![original],
                    diagnostics: SourceDiagnostics::default(),
                }),
                Some(generation),
            )
            .await;
        assert_eq!(
            catalog.inner.lock().await.sources[&super::native_source_key()].sessions(),
            []
        );
    }
    #[tokio::test]
    async fn invalidated_source_load_cannot_publish_over_fresh_results() {
        let catalog = SessionCatalog::default();
        let session = summary(SessionId::new(), None);
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        let generation = catalog.inner.lock().await.sources[&super::native_source_key()].generation;
        catalog.invalidate_source_id(super::NATIVE_SOURCE_ID).await;
        let revision = catalog.revision();
        catalog
            .publish_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Err("stale failure".to_owned()),
                Some(generation),
            )
            .await;
        assert_eq!(catalog.revision(), revision);
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        let revision = catalog.revision();
        catalog
            .publish_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: Vec::new(),
                    diagnostics: SourceDiagnostics::default(),
                }),
                Some(generation),
            )
            .await;
        assert_eq!(catalog.revision(), revision);
        assert_eq!(
            catalog.inner.lock().await.sources[&super::native_source_key()].sessions(),
            &[session]
        );
    }
    #[tokio::test]
    async fn import_enumeration_coalesces_and_warm_reads_skip_provider_work() {
        let catalog = SessionCatalog::default();
        let (release, blocked) = tokio::sync::oneshot::channel();
        let first = catalog.import_source_ids("provider", async {
            blocked.await.unwrap();
            Ok(vec!["source".to_owned()])
        });
        tokio::pin!(first);
        assert!(futures::poll!(&mut first).is_pending());
        let second = catalog.import_source_ids("provider", async {
            panic!("concurrent enumeration must share initialization")
        });
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_pending());
        release.send(()).unwrap();
        assert_eq!(first.await, vec!["source"]);
        assert_eq!(second.await, vec!["source"]);
        assert_eq!(
            catalog
                .import_source_ids("provider", async {
                    panic!("warm observation must not poll provider")
                })
                .await,
            vec!["source"]
        );
    }

    #[tokio::test]
    async fn import_enumeration_retries_errors_and_cancelled_initialization() {
        let catalog = SessionCatalog::default();
        assert_eq!(
            catalog
                .import_source_ids("provider", async { Err("offline".to_owned()) })
                .await,
            [] as [std::string::String; 0]
        );
        {
            let pending = catalog.import_source_ids("provider", std::future::pending());
            tokio::pin!(pending);
            assert!(futures::poll!(&mut pending).is_pending());
        }
        assert_eq!(
            catalog
                .import_source_ids("provider", async { Ok(vec!["recovered".to_owned()]) })
                .await,
            vec!["recovered"]
        );
        catalog.import_sources.lock().await.clear();
        assert_eq!(
            catalog
                .import_source_ids("provider", async { Ok(vec!["new source".to_owned()]) })
                .await,
            vec!["new source"]
        );
    }

    #[tokio::test]
    async fn import_refresh_does_not_restore_an_in_flight_old_enumeration() {
        let catalog = SessionCatalog::default();
        let (release, blocked) = tokio::sync::oneshot::channel();
        let old = catalog.import_source_ids("provider", async {
            blocked.await.unwrap();
            Ok(vec!["old".to_owned()])
        });
        tokio::pin!(old);
        assert!(futures::poll!(&mut old).is_pending());
        catalog.import_sources.lock().await.clear();
        assert_eq!(
            catalog
                .import_source_ids("provider", async { Ok(vec!["new".to_owned()]) })
                .await,
            vec!["new"]
        );
        release.send(()).unwrap();
        assert_eq!(old.await, vec!["old"]);
        assert_eq!(
            catalog
                .import_source_ids("provider", async {
                    panic!("fresh cache must survive old completion")
                })
                .await,
            vec!["new"]
        );
    }

    /// Every opening of a list looks for the sessions of other programs again.
    #[tokio::test]
    async fn looking_again_for_other_programs_sessions_stops_the_earlier_look() {
        let state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        let catalog = &state.session_catalog;
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        *catalog.discovery_gate.lock().await = Some(gate.clone());
        let directory = super::normalize_path(&std::env::current_dir().unwrap());
        let look = || {
            catalog.ensure_source(
                &state,
                super::CatalogSourcePlan::Import {
                    plugin_id: "other-app-import".into(),
                    source_id: "other-app".into(),
                    working_directory: directory.clone(),
                },
            )
        };
        // The gate is held by the test, the catalog and every look that has not ended.
        let looks = async |count: usize| {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while std::sync::Arc::strong_count(&gate) != 2 + count {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("only the newest look goes on");
        };
        look().await;
        looks(1).await;
        // A look that is needed is not begun twice.
        look().await;
        looks(1).await;
        catalog
            .invalidate_sources(&directory, Some(&["other-app".to_owned()]))
            .await;
        looks(0).await;
        look().await;
        looks(1).await;
        drop(state);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_gate_release_allows_invalidated_generation_to_finish() {
        let state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        let directory = std::env::current_dir().unwrap();
        let expected = state
            .sessions
            .create_session(Some("replacement generation".into()), directory.clone())
            .await
            .unwrap();
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        *state.session_catalog.discovery_gate.lock().await = Some(gate.clone());
        state
            .session_catalog
            .ensure_source(&state, super::CatalogSourcePlan::InMemory)
            .await;
        // Fence the blocked load exactly as a concurrent native mutation does.
        state
            .session_catalog
            .upsert_native_session(expected.clone())
            .await;
        state
            .session_catalog
            .ensure_source(&state, super::CatalogSourcePlan::InMemory)
            .await;
        gate.add_permits(1);
        let mut revisions = state.session_catalog.subscribe();
        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                revisions.borrow_and_update();
                let snapshot = state.session_catalog.snapshot(&state, &directory).await;
                if snapshot.status == bcode_session_models::SessionCatalogStatus::Loaded {
                    break snapshot;
                }
                revisions.changed().await.unwrap();
            }
        })
        .await
        .expect("one release must unblock replacement discovery too");
        assert_eq!(snapshot.sessions.len(), 1);
        assert_eq!(snapshot.sessions[0].id, expected.id);
        drop(state);
    }

    #[tokio::test]
    async fn public_watcher_receives_cold_rows_and_discovery_completion_over_ipc() {
        let root = tempfile::tempdir().unwrap();
        let directory = std::env::current_dir().unwrap();
        let writer = bcode_session::SessionManager::persistent_lazy(root.path());
        let expected = writer
            .create_session(Some("IPC cold row".to_owned()), directory)
            .await
            .unwrap();
        writer.shutdown_catalog_updates().await;
        drop(writer);
        let mut state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        ));
        std::sync::Arc::get_mut(&mut state)
            .unwrap()
            .daemon_status
            .state_location_id = Some(bcode_ipc::state_location_id());
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        *state.session_catalog.discovery_gate.lock().await = Some(gate.clone());
        state.start_catalog_event_forwarder().await;
        let socket_dir = crate::tests::test_socket_dir().unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.path().join("catalog.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            crate::handle_client(stream, server_state).await.unwrap();
        });
        let client = bcode_client::BcodeClient::new(endpoint);
        let mut watcher = client.watch_session_catalog().await.unwrap();
        let initial = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            watcher.initial_snapshot(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(initial.sessions.len(), 1);
        assert_eq!(initial.sessions[0].id, expected.id);
        assert_eq!(
            initial.catalog_status,
            bcode_session_models::SessionCatalogStatus::Loading
        );
        gate.add_permits(1);
        drop(gate);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let next = watcher.next_snapshot().await.unwrap();
                assert_eq!(next.sessions.len(), 1);
                assert_eq!(next.sessions[0].id, expected.id);
                if next.catalog_status == bcode_session_models::SessionCatalogStatus::Loaded {
                    break;
                }
            }
        })
        .await
        .unwrap();
        drop(watcher);
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        state.request_shutdown();
        state.stop_catalog_workers().await.unwrap();
        drop(state);
    }

    #[tokio::test]
    async fn cold_catalog_round_trip_preserves_persisted_metadata() {
        let root = tempfile::tempdir().unwrap();
        let writer = bcode_session::SessionManager::persistent_lazy(root.path());
        let mut expected = std::collections::BTreeMap::new();
        for index in 0..259 {
            let session = writer
                .create_session(
                    Some(format!("cold catalog row {index}")),
                    root.path().to_owned(),
                )
                .await
                .unwrap();
            expected.insert(session.id, session.name);
        }
        writer.flush_catalog_updates().await;
        drop(writer);
        let mut state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        ));
        std::sync::Arc::get_mut(&mut state)
            .unwrap()
            .daemon_status
            .state_location_id = Some("cold-location".to_owned());
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        *state.session_catalog.discovery_gate.lock().await = Some(gate.clone());
        let mut revisions = state.session_catalog.subscribe();
        let started = std::time::Instant::now();
        let snapshot = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::session_operations::list(&state, root.path()),
        )
        .await
        .expect("cold catalog listing must complete")
        .unwrap();
        let first_useful = started.elapsed();
        assert_ne!(
            snapshot.sessions,
            [] as [bcode_session_models::SessionSummary; 0]
        );
        assert!(snapshot.sessions.len() <= expected.len());
        for session in &snapshot.sessions {
            assert_eq!(expected.get(&session.id), Some(&session.name));
        }
        assert_eq!(
            snapshot.status,
            bcode_session_models::SessionCatalogStatus::Loading
        );
        assert!(matches!(
            state.sessions.catalog_status(),
            bcode_session::CatalogLoadStatus::NotStarted
        ));
        gate.add_permits(1);
        drop(gate);
        let completed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                revisions.borrow_and_update();
                let snapshot = state.session_catalog.snapshot(&state, root.path()).await;
                if snapshot.status == bcode_session_models::SessionCatalogStatus::Loaded {
                    break snapshot;
                }
                revisions.changed().await.unwrap();
            }
        })
        .await
        .expect("discovery must finish after release");
        let completion = started.elapsed();
        assert_eq!(completed.sessions.len(), expected.len());
        assert_eq!(
            completed
                .sessions
                .iter()
                .map(|session| (session.id, session.name.clone()))
                .collect::<std::collections::BTreeMap<_, _>>(),
            expected
        );
        let warm_started = std::time::Instant::now();
        let reopened = crate::session_operations::list(&state, root.path())
            .await
            .unwrap();
        let warm = warm_started.elapsed();
        assert_eq!(reopened.sessions, completed.sessions);
        eprintln!(
            "catalog server rows={} first_rows={} first_useful={first_useful:?} completed={completion:?} warm={warm:?}",
            expected.len(),
            snapshot.sessions.len()
        );
        drop(state);
    }

    #[tokio::test]
    async fn available_catalog_results_do_not_wait_for_unstarted_native_discovery() {
        let root = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        ));
        let session = summary(SessionId::new(), None);
        state
            .session_catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        // Keep an additional relevant source loading so aggregate status cannot be
        // mistaken for complete. No task is responsible for completing this source.
        let key = super::CatalogSourceKey {
            source_id: "slow".to_owned(),
            scope: super::CatalogSourceScope::Global,
        };
        state.session_catalog.inner.lock().await.sources.insert(
            key,
            super::SourceCache {
                metadata: super::SourceMetadata {
                    display_name: "Slow source".to_owned(),
                },
                state: super::SourceCacheState::Loading {
                    sessions: Vec::new(),
                },
                updated_at_ms: 0,
                generation: 0,
            },
        );
        let snapshot = {
            let listing = crate::session_operations::list(&state, &session.working_directory);
            tokio::pin!(listing);
            match futures::poll!(&mut listing) {
                std::task::Poll::Ready(result) => result.unwrap(),
                std::task::Poll::Pending => panic!("available results waited for discovery"),
            }
        };
        assert_eq!(snapshot.sessions, vec![session.clone()]);
        assert_eq!(
            snapshot.status,
            bcode_session_models::SessionCatalogStatus::Loading
        );
        assert!(matches!(
            state.sessions.catalog_status(),
            bcode_session::CatalogLoadStatus::NotStarted
        ));
        drop(state);
    }

    #[tokio::test]
    #[ignore = "diagnostic timing run; no machine-dependent latency threshold"]
    async fn available_catalog_listing_timing() {
        for count in [100, 1_000, 10_000] {
            let root = tempfile::tempdir().unwrap();
            let state = std::sync::Arc::new(crate::tests::test_server_state(
                bcode_session::SessionManager::persistent_lazy(root.path()),
            ));
            let sessions = (0..count)
                .map(|_| summary(SessionId::new(), None))
                .collect::<Vec<_>>();
            let directory = sessions[0].working_directory.clone();
            state
                .session_catalog
                .apply_source_result(
                    super::native_source_key(),
                    super::native_metadata(),
                    Ok(SourceLoadResult {
                        sessions,
                        diagnostics: SourceDiagnostics::default(),
                    }),
                )
                .await;
            let start = std::time::Instant::now();
            let initial = crate::session_operations::list(&state, &directory)
                .await
                .unwrap();
            let initial_elapsed = start.elapsed();
            assert_eq!(initial.sessions.len(), count);
            let start = std::time::Instant::now();
            for _ in 0..10 {
                assert_eq!(
                    crate::session_operations::list(&state, &directory)
                        .await
                        .unwrap()
                        .sessions
                        .len(),
                    count
                );
            }
            eprintln!(
                "available catalog count={count} first={initial_elapsed:?} warm_mean={:?}",
                start.elapsed() / 10
            );
            drop(state);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_directory_resolution_observes_symlink_changes() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let catalog = SessionCatalog::default();
        let mut session = summary(SessionId::new(), None);
        session.working_directory = alias.clone();
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        {
            let inner = catalog.inner.lock().await;
            assert_eq!(
                super::snapshot_locked(&inner, &first.canonicalize().unwrap(), true)
                    .sessions
                    .len(),
                1
            );
        }
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&second, &alias).unwrap();
        let inner = catalog.inner.lock().await;
        assert_eq!(
            super::snapshot_locked(&inner, &first.canonicalize().unwrap(), true).sessions,
            [] as [bcode_session_models::SessionSummary; 0]
        );
        assert_eq!(
            super::snapshot_locked(&inner, &second.canonicalize().unwrap(), true)
                .sessions
                .len(),
            1
        );
    }

    #[test]
    fn native_primary_uses_retained_store_and_identity() {
        let root = tempfile::tempdir().expect("store root");
        let mut state = crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(root.path()),
        );
        state.daemon_status.state_location_id = Some("retained-location".to_owned());
        let locations = super::native_locations(&state);
        let primary = locations
            .iter()
            .find(|location| location.primary)
            .expect("primary");
        assert_eq!(primary.sessions_root, root.path());
        assert_eq!(primary.location_id, "retained-location");
        state.daemon_status.state_location_id = None;
        assert_eq!(
            super::native_locations(&state),
            [] as [super::NativeLocation; 0]
        );
        drop(state);
    }

    #[test]
    fn native_readable_locations_come_from_the_daemon_startup_configuration() {
        let primary = tempfile::tempdir().expect("primary root");
        let foreign = tempfile::tempdir().expect("foreign root");
        let mut state = crate::tests::test_server_state(
            bcode_session::SessionManager::persistent_lazy(primary.path()),
        );
        state.daemon_status.state_location_id = Some("retained-location".to_owned());
        state.startup_config.state = bcode_config::StateConfig {
            profile: std::collections::BTreeMap::from([(
                "foreign".into(),
                bcode_config::StateProfileConfig {
                    root: Some(foreign.path().to_path_buf()),
                    sessions_root: Some(foreign.path().to_path_buf()),
                },
            )]),
            readable_profiles: vec!["foreign".into()],
            ..Default::default()
        };
        let locations = super::native_locations(&state);
        assert!(
            locations
                .iter()
                .any(|location| location.primary && location.sessions_root == primary.path())
        );
        assert!(
            locations
                .iter()
                .any(|location| !location.primary && location.sessions_root == foreign.path()),
            "readable profiles resolve from the configuration the daemon started with"
        );
        drop(state);
    }
    use super::{
        CatalogSourcePlan, NativeLocation, SessionCatalog, SourceDiagnostics, SourceLoadResult,
        mark_ambiguous_locations,
    };
    use bcode_session_models::{
        SessionId, SessionLocationSummary, SessionSummary, SessionTitleSource,
    };
    use std::path::PathBuf;

    fn location(location_id: &str, profile: Option<&str>, primary: bool) -> NativeLocation {
        NativeLocation {
            location_id: location_id.to_owned(),
            profile: profile.map(str::to_owned),
            sessions_root: PathBuf::from("/tmp").join(location_id),
            primary,
        }
    }

    fn summary(id: SessionId, location: Option<SessionLocationSummary>) -> SessionSummary {
        SessionSummary {
            origin: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            parent_id: None,
            id,
            name: None,
            explicit_name: None,
            derived_title: None,
            title_source: SessionTitleSource::EmptyDraft,
            client_count: 0,
            created_at_ms: 0,
            updated_at_ms: 0,
            working_directory: PathBuf::from("/tmp/workspace"),
            import: None,
            execution: None,
            location,
        }
    }

    #[tokio::test]
    async fn catalog_mutations_publish_matching_revisions() {
        let catalog = SessionCatalog::default();
        let mut revisions = catalog.subscribe();
        let session = summary(SessionId::new(), None);
        catalog
            .apply_source_result(
                super::native_source_key(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        assert_eq!(*revisions.borrow_and_update(), 1);
        catalog.upsert_native_session(session.clone()).await;
        assert!(!revisions.has_changed().unwrap());
        let mut renamed = session.clone();
        renamed.name = Some("renamed".into());
        catalog.upsert_native_session(renamed).await;
        let inner = catalog.inner.lock().await;
        let snapshot = super::snapshot_locked(&inner, &session.working_directory, true);
        drop(inner);
        assert_eq!(snapshot.revision, 2);
        assert_eq!(snapshot.sessions[0].name.as_deref(), Some("renamed"));
        assert_eq!(*revisions.borrow_and_update(), snapshot.revision);
        catalog.remove_native_session(session.id).await;
        assert_eq!(*revisions.borrow_and_update(), 3);
        catalog.invalidate_native().await;
        assert_eq!(*revisions.borrow_and_update(), 4);
        let inner = catalog.inner.lock().await;
        let snapshot = super::snapshot_locked(&inner, &session.working_directory, true);
        drop(inner);
        assert_eq!(snapshot.revision, 4);
        assert_eq!(
            snapshot.sessions,
            [] as [bcode_session_models::SessionSummary; 0]
        );
    }

    #[tokio::test]
    async fn source_timestamps_change_on_updates_not_observation() {
        let catalog = SessionCatalog::default();
        let key = super::native_source_key();
        let session = summary(SessionId::new(), None);
        catalog
            .apply_source_result(
                key.clone(),
                super::native_metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![session.clone()],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
        {
            let mut inner = catalog.inner.lock().await;
            let source = inner.sources.get_mut(&key).unwrap();
            source.updated_at_ms = 42;
            let first = super::source_status(&key, source);
            let second = super::source_status(&key, source);
            drop(inner);
            assert_eq!(first.updated_at_ms, 42);
            assert_eq!(first, second);
        }
        catalog.upsert_native_session(session.clone()).await;
        catalog.remove_native_session(SessionId::new()).await;
        assert_eq!(catalog.inner.lock().await.sources[&key].updated_at_ms, 42);
        let mut renamed = session.clone();
        renamed.name = Some("renamed".into());
        catalog.upsert_native_session(renamed).await;
        assert!(catalog.inner.lock().await.sources[&key].updated_at_ms > 42);
        catalog
            .inner
            .lock()
            .await
            .sources
            .get_mut(&key)
            .unwrap()
            .updated_at_ms = 42;
        catalog.remove_native_session(session.id).await;
        assert!(catalog.inner.lock().await.sources[&key].updated_at_ms > 42);
        catalog
            .inner
            .lock()
            .await
            .sources
            .get_mut(&key)
            .unwrap()
            .updated_at_ms = 42;
        catalog.invalidate_native().await;
        assert!(catalog.inner.lock().await.sources[&key].updated_at_ms > 42);
        catalog
            .inner
            .lock()
            .await
            .sources
            .get_mut(&key)
            .unwrap()
            .updated_at_ms = 42;
        catalog
            .apply_source_result(
                key.clone(),
                super::native_metadata(),
                Err("unavailable".into()),
            )
            .await;
        assert!(catalog.inner.lock().await.sources[&key].updated_at_ms > 42);
    }

    #[test]
    fn primary_location_keeps_the_stable_native_source_identity() {
        let primary = location("aaaa", None, true);
        let foreign = location("bbbb", Some("big"), false);

        assert_eq!(primary.source_id(), "native");
        assert_eq!(foreign.source_id(), "native:bbbb");
        assert_ne!(primary.source_id(), foreign.source_id());
    }

    #[test]
    fn location_display_names_prefer_profile_labels_without_leaking_paths() {
        assert_eq!(
            location("aaaa", None, true).display_name(),
            "Native Bcode sessions"
        );
        assert_eq!(
            location("bbbb", Some("big"), false).display_name(),
            "Bcode sessions [big]"
        );

        // An unnamed foreign location falls back to its opaque identity, never its root path.
        let unnamed = location("cccc", None, false);
        let display = unnamed.display_name();
        assert!(display.contains("cccc"), "{display}");
        assert!(!display.contains("/tmp"), "{display}");
    }

    #[test]
    fn duplicate_session_ids_across_locations_are_marked_ambiguous_not_merged() {
        let shared = SessionId::new();
        let unique = SessionId::new();
        let mut sessions = vec![
            summary(shared, Some(location("aaaa", None, true).summary())),
            summary(shared, Some(location("bbbb", Some("big"), false).summary())),
            summary(unique, Some(location("aaaa", None, true).summary())),
        ];

        mark_ambiguous_locations(&mut sessions);

        assert_eq!(
            sessions.len(),
            3,
            "duplicate claims must be retained rather than merged"
        );
        let ambiguous = sessions
            .iter()
            .filter(|session| session.id == shared)
            .collect::<Vec<_>>();
        assert_eq!(ambiguous.len(), 2);
        assert!(
            ambiguous
                .iter()
                .all(|session| session.location.as_ref().is_some_and(|l| l.ambiguous)),
            "every claim on a duplicated session ID must be flagged ambiguous"
        );
        let unaffected = sessions
            .iter()
            .find(|session| session.id == unique)
            .expect("unique session");
        assert!(
            !unaffected.location.as_ref().expect("location").ambiguous,
            "an unambiguous session must not be flagged"
        );
    }

    #[test]
    fn one_location_claiming_a_session_is_never_ambiguous() {
        let id = SessionId::new();
        let mut sessions = vec![summary(id, Some(location("aaaa", None, true).summary()))];

        mark_ambiguous_locations(&mut sessions);

        assert!(!sessions[0].location.as_ref().expect("location").ambiguous);
    }

    #[test]
    fn sessions_without_location_metadata_are_left_untouched() {
        let id = SessionId::new();
        let mut sessions = vec![summary(id, None), summary(id, None)];

        mark_ambiguous_locations(&mut sessions);

        assert!(sessions.iter().all(|session| session.location.is_none()));
    }

    /// Populate one loaded catalog source directly, without discovery or storage access.
    ///
    /// Keys and metadata come from the production `CatalogSourcePlan`, so the seeded state
    /// is identical in shape to what real per-location discovery produces.
    async fn seed_source(catalog: &SessionCatalog, location: &NativeLocation, id: SessionId) {
        let plan = CatalogSourcePlan::Native {
            location: location.clone(),
        };
        catalog
            .apply_source_result(
                plan.key(),
                plan.metadata(),
                Ok(SourceLoadResult {
                    sessions: vec![summary(id, Some(location.summary()))],
                    diagnostics: SourceDiagnostics::default(),
                }),
            )
            .await;
    }

    /// The refusal the attach handlers consult must report every claiming location once
    /// more than one readable location claims the same session ID, and must report
    /// nothing when the session is unambiguous.
    #[tokio::test]
    async fn ambiguous_location_ids_reports_conflicting_claims_from_loaded_sources() {
        let catalog = SessionCatalog::default();
        let primary = location("aaaa", None, true);
        let foreign = location("bbbb", Some("big"), false);

        let unique = SessionId::new();
        seed_source(&catalog, &primary, unique).await;
        assert!(
            catalog.ambiguous_location_ids(unique).await.is_empty(),
            "a session claimed by exactly one location must not be reported ambiguous"
        );

        let shared = SessionId::new();
        seed_source(&catalog, &primary, shared).await;
        seed_source(&catalog, &foreign, shared).await;

        let claims = catalog.ambiguous_location_ids(shared).await;
        assert_eq!(
            claims,
            vec!["aaaa".to_owned(), "bbbb".to_owned()],
            "every claiming location must be surfaced so the conflict is actionable"
        );
        assert!(
            catalog.ambiguous_location_ids(unique).await.is_empty(),
            "ambiguity must not leak across session IDs"
        );
    }
}
