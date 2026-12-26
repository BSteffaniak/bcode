//! An in-memory data source for tests and offline development.
//!
//! [`FakeDataSource`] holds sessions, activity and milestones in memory, enforces the
//! child-page, milestone-page, activity-watch, window and glance-batch bounds of its
//! [`SourceCapabilities`], and records high-water marks of concurrently held resources so
//! tests can assert that budgets are never exceeded.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use bcode_session_models::{
    ProjectionWindowRequest, SessionActivity, SessionActivityCoverage, SessionActivityPage,
    SessionActivityQuery, SessionActivityState, SessionActivityWatchDelivery,
    SessionActivityWatchHandle, SessionActivityWatchScope, SessionActivityWatchSnapshot,
    SessionActivityWatchUpdate, SessionCatalogCursor, SessionCatalogPage, SessionCatalogPosition,
    SessionCatalogQuery, SessionCatalogStatus, SessionChildPage, SessionChildQuery,
    SessionDiscoveryScope, SessionId, SessionMilestoneEntry, SessionMilestonePage,
    SessionMilestoneQuery, SessionSummary,
};

use crate::source::{
    AtlasDataSource, CatalogChange, GlanceBatch, SessionGlance, SourceCapabilities, SourceError,
    SubtreeProbe,
};

/// A window follow opened on the fake source.
#[derive(Debug)]
pub struct FakeWindow {
    /// Followed session.
    pub session_id: SessionId,
    /// The request it was opened with.
    pub request: ProjectionWindowRequest,
    counter: Arc<Mutex<State>>,
}

impl Drop for FakeWindow {
    fn drop(&mut self) {
        lock(&self.counter).open_windows -= 1;
    }
}

/// A catalog subscription on the fake source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FakeCatalogWatch {
    seen: u64,
}

/// High-water marks and counters of what the fake served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FakeStats {
    /// Most window follows held at once.
    pub max_windows: usize,
    /// Most activity watches held at once.
    pub max_watches: usize,
    /// Largest activity watch scope (targets).
    pub max_watch_targets: usize,
    /// Largest activity watch scope (child windows).
    pub max_watch_children: usize,
    /// Catalog pages served.
    pub catalog_pages: usize,
    /// Child pages served.
    pub child_pages: usize,
    /// Milestone pages served.
    pub milestone_pages: usize,
    /// Glance batches served.
    pub glance_batches: usize,
}

#[derive(Debug, Default)]
struct Watch {
    scope: Option<SessionActivityWatchScope>,
    delivered: Option<u64>,
    closed: bool,
}

#[derive(Debug, Default)]
struct State {
    capabilities: Option<SourceCapabilities>,
    sessions: BTreeMap<SessionId, SessionSummary>,
    activity: BTreeMap<SessionId, Vec<SessionActivityState>>,
    milestones: BTreeMap<SessionId, Vec<SessionMilestoneEntry>>,
    revision: u64,
    watches: BTreeMap<SessionId, Watch>,
    open_windows: usize,
    stats: FakeStats,
    wakers: Vec<Waker>,
    failing: BTreeSet<&'static str>,
    damaged: BTreeMap<SessionId, String>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An in-memory [`AtlasDataSource`].
///
/// Catalog scope and filters are ignored. So is [`SessionMilestoneQuery::newest_first`]:
/// milestone pages are always read from the start, in publication order.
#[derive(Debug, Clone, Default)]
pub struct FakeDataSource {
    state: Arc<Mutex<State>>,
}

impl FakeDataSource {
    /// An empty source with [`SourceCapabilities::CURRENT_DAEMON`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_capabilities(SourceCapabilities::CURRENT_DAEMON)
    }

    /// An empty source advertising `capabilities`.
    #[must_use]
    pub fn with_capabilities(capabilities: SourceCapabilities) -> Self {
        let source = Self::default();
        lock(&source.state).capabilities = Some(capabilities);
        source
    }

    fn change(&self, edit: impl FnOnce(&mut State)) {
        let wakers = {
            let mut state = lock(&self.state);
            edit(&mut state);
            state.revision += 1;
            std::mem::take(&mut state.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }

    /// Add or replace a session.
    pub fn upsert(&self, summary: SessionSummary) {
        self.change(|state| {
            state.sessions.insert(summary.id, summary);
        });
    }

    /// Remove a session, as deleting it does.
    pub fn remove(&self, session: SessionId) {
        self.change(|state| {
            state.sessions.remove(&session);
            state.activity.remove(&session);
            state.milestones.remove(&session);
        });
    }

    /// Report a session's state as damaged (`Some(reason)`) or readable again (`None`) in
    /// glance batches.
    pub fn set_damaged(&self, session: SessionId, reason: Option<&str>) {
        self.change(|state| match reason {
            Some(reason) => {
                state.damaged.insert(session, reason.to_owned());
            }
            None => {
                state.damaged.remove(&session);
            }
        });
    }

    /// Set a session's activity states.
    pub fn set_activity(&self, session: SessionId, states: Vec<SessionActivityState>) {
        self.change(|state| {
            state.activity.insert(session, states);
        });
    }

    /// Publish a milestone.
    pub fn publish_milestone(&self, session: SessionId, entry: SessionMilestoneEntry) {
        self.change(|state| state.milestones.entry(session).or_default().push(entry));
    }

    /// Make an operation (by method name) fail until cleared. This affects
    /// `list_catalog_page`, `watch_catalog`, `query_children`, `session_activity`,
    /// `open_activity_watch`, `milestones` and `open_window`; other names have no effect.
    pub fn set_failing(&self, operation: &'static str, failing: bool) {
        let mut state = lock(&self.state);
        if failing {
            state.failing.insert(operation);
        } else {
            state.failing.remove(operation);
        }
    }

    /// What the source has served so far.
    #[must_use]
    pub fn stats(&self) -> FakeStats {
        lock(&self.state).stats
    }

    /// Currently open window follows.
    #[must_use]
    pub fn open_windows(&self) -> usize {
        lock(&self.state).open_windows
    }

    /// Currently open activity watches.
    #[must_use]
    pub fn open_watches(&self) -> usize {
        lock(&self.state)
            .watches
            .values()
            .filter(|watch| !watch.closed)
            .count()
    }

    fn check(&self, operation: &'static str) -> Result<(), SourceError> {
        if lock(&self.state).failing.contains(operation) {
            Err(SourceError::failed("fake_failure", operation))
        } else {
            Ok(())
        }
    }

    fn capabilities_of(state: &State) -> SourceCapabilities {
        state
            .capabilities
            .unwrap_or(SourceCapabilities::CURRENT_DAEMON)
    }

    fn activity_page(state: &State, session_id: SessionId, now: u64) -> SessionActivityPage {
        let states = state
            .activity
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| vec![SessionActivityState::Unknown]);
        SessionActivityPage {
            own: SessionActivity {
                session_id,
                parent_id: state.sessions.get(&session_id).and_then(|s| s.parent_id),
                states,
                evidence: None,
            },
            descendants: Vec::new(),
            next_after: None,
            coverage: SessionActivityCoverage::Complete,
            observed_at_ms: now,
            issues: Vec::new(),
        }
    }

    fn child_page(
        state: &State,
        query: &SessionChildQuery,
    ) -> Result<SessionChildPage, SourceError> {
        let max = Self::capabilities_of(state).max_child_page;
        if query.limit == 0 || query.limit > max {
            return Err(SourceError::failed(
                "invalid_limit",
                "child page limit out of range",
            ));
        }
        let mut candidates = state
            .sessions
            .range((
                query
                    .after
                    .map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded),
                std::ops::Bound::Unbounded,
            ))
            .map(|(id, _)| *id);
        let window: Vec<SessionId> = candidates.by_ref().take(query.limit).collect();
        let more = candidates.next().is_some();
        Ok(SessionChildPage {
            children: window
                .iter()
                .filter_map(|id| state.sessions.get(id))
                .filter(|summary| summary.parent_id == Some(query.parent_id))
                .cloned()
                .collect(),
            next_after: if more { window.last().copied() } else { None },
            complete: true,
            issues: Vec::new(),
        })
    }
}

struct Changed {
    state: Arc<Mutex<State>>,
    seen: u64,
    watch: Option<SessionId>,
}

impl Future for Changed {
    type Output = Result<u64, SourceError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.state);
        if let Some(watch) = self.watch
            && state.watches.get(&watch).is_none_or(|watch| watch.closed)
        {
            return Poll::Ready(Err(SourceError::Closed));
        }
        if state.revision > self.seen {
            return Poll::Ready(Ok(state.revision));
        }
        state.wakers.push(context.waker().clone());
        Poll::Pending
    }
}

impl AtlasDataSource for FakeDataSource {
    type Window = FakeWindow;
    type CatalogWatch = FakeCatalogWatch;

    fn capabilities(&self) -> SourceCapabilities {
        Self::capabilities_of(&lock(&self.state))
    }

    fn list_catalog_page(
        &self,
        scope: SessionDiscoveryScope,
        query: SessionCatalogQuery,
        cursor: Option<SessionCatalogCursor>,
        limit: usize,
    ) -> impl Future<Output = Result<SessionCatalogPage, SourceError>> + Send {
        let result = self.check("list_catalog_page").map(|()| {
            let mut state = lock(&self.state);
            state.stats.catalog_pages += 1;
            let mut ordered: Vec<&SessionSummary> = state.sessions.values().collect();
            ordered.sort_by_key(|summary| position(summary).sort_key());
            let after = cursor.as_ref().and_then(|cursor| cursor.after);
            let remaining: Vec<&SessionSummary> = ordered
                .into_iter()
                .filter(|summary| {
                    after.is_none_or(|after| position(summary).sort_key() > after.sort_key())
                })
                .collect();
            let page: Vec<SessionSummary> = remaining
                .iter()
                .take(limit.max(1))
                .map(|s| (*s).clone())
                .collect();
            let next_cursor = (remaining.len() > page.len()).then(|| SessionCatalogCursor {
                scope,
                query,
                revision: state.revision,
                location_index: 0,
                after: page.last().map(position),
            });
            SessionCatalogPage {
                sessions: page,
                catalog_status: SessionCatalogStatus::Loaded,
                catalog_sources: Vec::new(),
                catalog_revision: state.revision,
                next_cursor,
                unclassified_origin_count: 0,
            }
        });
        std::future::ready(result)
    }

    fn watch_catalog(
        &self,
        _scope: SessionDiscoveryScope,
    ) -> impl Future<Output = Result<Self::CatalogWatch, SourceError>> + Send {
        let result = self.check("watch_catalog").map(|()| FakeCatalogWatch {
            seen: lock(&self.state).revision,
        });
        std::future::ready(result)
    }

    fn next_catalog_change(
        &self,
        watch: Self::CatalogWatch,
    ) -> impl Future<Output = (Self::CatalogWatch, Result<CatalogChange, SourceError>)> + Send {
        let changed = Changed {
            state: Arc::clone(&self.state),
            seen: watch.seen,
            watch: None,
        };
        async move {
            match changed.await {
                Ok(revision) => (
                    FakeCatalogWatch { seen: revision },
                    Ok(CatalogChange {
                        revision,
                        changed: None,
                        removed: Vec::new(),
                    }),
                ),
                Err(error) => (watch, Err(error)),
            }
        }
    }

    fn query_children(
        &self,
        query: SessionChildQuery,
    ) -> impl Future<Output = Result<SessionChildPage, SourceError>> + Send {
        let result = self.check("query_children").and_then(|()| {
            let mut state = lock(&self.state);
            let page = Self::child_page(&state, &query);
            state.stats.child_pages += 1;
            drop(state);
            page
        });
        std::future::ready(result)
    }

    fn session_activity(
        &self,
        session_id: SessionId,
        _query: SessionActivityQuery,
    ) -> impl Future<Output = Result<SessionActivityPage, SourceError>> + Send {
        let result = self
            .check("session_activity")
            .map(|()| Self::activity_page(&lock(&self.state), session_id, 0));
        std::future::ready(result)
    }

    fn open_activity_watch(
        &self,
        scope: SessionActivityWatchScope,
    ) -> impl Future<Output = Result<SessionActivityWatchHandle, SourceError>> + Send {
        let result = self.check("open_activity_watch").and_then(|()| {
            let mut state = lock(&self.state);
            let caps = Self::capabilities_of(&state);
            let open = state.watches.values().filter(|watch| !watch.closed).count();
            if open >= caps.max_activity_watches
                || scope.activity.len() > caps.max_watch_targets
                || scope.children.len() > caps.max_watch_child_windows
            {
                return Err(SourceError::failed(
                    "activity_watch_capacity",
                    "over capacity",
                ));
            }
            state.stats.max_watches = state.stats.max_watches.max(open + 1);
            state.stats.max_watch_targets = state.stats.max_watch_targets.max(scope.activity.len());
            state.stats.max_watch_children =
                state.stats.max_watch_children.max(scope.children.len());
            let handle = SessionActivityWatchHandle {
                watch_id: SessionId::new(),
                epoch: SessionId::new(),
            };
            state.watches.insert(
                handle.watch_id,
                Watch {
                    scope: Some(scope),
                    delivered: None,
                    closed: false,
                },
            );
            drop(state);
            Ok(handle)
        });
        std::future::ready(result)
    }

    fn pull_activity_watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> impl Future<Output = Result<SessionActivityWatchDelivery, SourceError>> + Send {
        let state = Arc::clone(&self.state);
        let seen = lock(&state)
            .watches
            .get(&handle.watch_id)
            .and_then(|watch| watch.delivered);
        async move {
            if let Some(seen) = seen {
                Changed {
                    state: Arc::clone(&state),
                    seen,
                    watch: Some(handle.watch_id),
                }
                .await?;
            }
            let mut guard = lock(&state);
            let revision = guard.revision;
            let snapshot = {
                let watch = guard
                    .watches
                    .get(&handle.watch_id)
                    .ok_or(SourceError::Closed)?;
                if watch.closed {
                    return Err(SourceError::Closed);
                }
                let scope = watch.scope.clone().unwrap_or(SessionActivityWatchScope {
                    activity: Vec::new(),
                    children: Vec::new(),
                    glance: Vec::new(),
                });
                SessionActivityWatchSnapshot {
                    activity: scope
                        .activity
                        .iter()
                        .map(|target| Ok(Self::activity_page(&guard, target.session_id, revision)))
                        .collect(),
                    children: scope
                        .children
                        .iter()
                        .map(|query| {
                            Self::child_page(&guard, query).map_err(|error| {
                                bcode_session_models::SessionApplicationFailure {
                                    code: "child_page".into(),
                                    message: error.to_string(),
                                }
                            })
                        })
                        .collect(),
                    glance: Vec::new(),
                }
            };
            let watch = guard
                .watches
                .get_mut(&handle.watch_id)
                .ok_or(SourceError::Closed)?;
            let update = if watch.delivered.is_none() {
                SessionActivityWatchUpdate::Initial
            } else {
                SessionActivityWatchUpdate::Changed
            };
            watch.delivered = Some(revision);
            drop(guard);
            Ok(SessionActivityWatchDelivery {
                handle,
                sequence: revision,
                update,
                snapshot,
            })
        }
    }

    fn close_activity_watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> impl Future<Output = Result<bool, SourceError>> + Send {
        let closed = {
            let mut state = lock(&self.state);
            let closed = state
                .watches
                .get_mut(&handle.watch_id)
                .is_some_and(|watch| !std::mem::replace(&mut watch.closed, true));
            let wakers = std::mem::take(&mut state.wakers);
            drop(state);
            for waker in wakers {
                waker.wake();
            }
            closed
        };
        std::future::ready(Ok(closed))
    }

    fn milestones(
        &self,
        session_id: SessionId,
        query: SessionMilestoneQuery,
    ) -> impl Future<Output = Result<SessionMilestonePage, SourceError>> + Send {
        let result = self.check("milestones").and_then(|()| {
            let mut state = lock(&self.state);
            let max = Self::capabilities_of(&state).max_milestone_page;
            if query.limit == 0 || query.limit > max {
                return Err(SourceError::failed(
                    "invalid_limit",
                    "milestone limit out of range",
                ));
            }
            state.stats.milestone_pages += 1;
            let entries: Vec<SessionMilestoneEntry> = state
                .milestones
                .get(&session_id)
                .into_iter()
                .flatten()
                .filter(|entry| {
                    query
                        .after_sequence
                        .is_none_or(|after| entry.event_sequence > after)
                })
                .cloned()
                .collect();
            drop(state);
            let more = entries.len() > query.limit;
            let milestones: Vec<SessionMilestoneEntry> =
                entries.into_iter().take(query.limit).collect();
            Ok(SessionMilestonePage {
                next_after_sequence: if more {
                    milestones.last().map(|entry| entry.event_sequence)
                } else {
                    None
                },
                milestones,
            })
        });
        std::future::ready(result)
    }

    fn open_window(
        &self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
    ) -> impl Future<Output = Result<Self::Window, SourceError>> + Send {
        let result = self.check("open_window").and_then(|()| {
            let mut state = lock(&self.state);
            if state.open_windows >= Self::capabilities_of(&state).max_windows {
                return Err(SourceError::failed(
                    "observation_capacity",
                    "too many windows",
                ));
            }
            state.open_windows += 1;
            state.stats.max_windows = state.stats.max_windows.max(state.open_windows);
            drop(state);
            Ok(FakeWindow {
                session_id,
                request,
                counter: Arc::clone(&self.state),
            })
        });
        std::future::ready(result)
    }

    fn glance_batch(
        &self,
        sessions: Vec<SessionId>,
    ) -> impl Future<Output = Result<GlanceBatch, SourceError>> + Send {
        let mut state = lock(&self.state);
        let result = match Self::capabilities_of(&state).glance_batch {
            Some(max) if sessions.len() <= max => {
                let mut batch = GlanceBatch::default();
                for id in &sessions {
                    if !state.sessions.contains_key(id) {
                        batch.missing.push(*id);
                    } else if let Some(reason) = state.damaged.get(id) {
                        batch.unavailable.push((*id, reason.clone()));
                    } else {
                        batch.glances.push(SessionGlance {
                            session_id: *id,
                            states: state.activity.get(id).cloned().unwrap_or_default(),
                            ..SessionGlance::default()
                        });
                    }
                }
                state.stats.glance_batches += 1;
                Ok(batch)
            }
            Some(_) => Err(SourceError::failed("glance_capacity", "batch too large")),
            None => Err(SourceError::unsupported("glance_batch")),
        };
        drop(state);
        std::future::ready(result)
    }

    fn probe_subtrees(
        &self,
        sessions: Vec<SessionId>,
    ) -> impl Future<Output = Result<Vec<SubtreeProbe>, SourceError>> + Send {
        let result = {
            let state = lock(&self.state);
            if Self::capabilities_of(&state).subtree_probe.is_none() {
                Err(SourceError::unsupported("probe_subtrees"))
            } else {
                Ok(sessions
                    .iter()
                    .map(|id| {
                        let children = state
                            .sessions
                            .values()
                            .filter(|summary| summary.parent_id == Some(*id))
                            .count();
                        SubtreeProbe {
                            session_id: *id,
                            child_count: Some(children as u64),
                            has_descendants: Some(children > 0),
                            aggregate_states: Vec::new(),
                            complete: true,
                        }
                    })
                    .collect())
            }
        };
        std::future::ready(result)
    }
}

const fn position(summary: &SessionSummary) -> SessionCatalogPosition {
    SessionCatalogPosition {
        updated_at_ms: summary.updated_at_ms,
        created_at_ms: summary.created_at_ms,
        id: summary.id,
    }
}
