//! The data coordinator: turns tier plans into subscriptions and requests.
//!
//! The coordinator is a synchronous state machine ("sans I/O"). [`Coordinator::reconcile`]
//! compares a [`TierPlan`] with what is open and in flight and returns [`Command`]s;
//! [`Coordinator::complete`] consumes a [`Completion`] and returns the [`WorldUpdate`]s to
//! apply plus any follow-up commands. [`crate::driver::AtlasDriver`] executes commands against
//! an [`crate::source::AtlasDataSource`]; tests can drive the coordinator directly.
//!
//! Every command is bounded and non-mutating: catalog, child, activity, milestone, glance and
//! window reads only. Nothing here repairs, reindexes or replays session history. Failed
//! catalog, catalog-watch, child, milestone, glance and window operations back off rather than
//! being retried in a tight loop. A failed activity watch is reopened by the next
//! reconciliation that wants it. A failed subtree probe is not retried, and a failed re-read
//! of an already loaded catalog's first page waits for the next change.

use std::collections::{BTreeMap, BTreeSet};

use bcode_atlas_models::{DataTier, DetailBand, NodeId};
use bcode_session_models::{
    ProjectionWindowAnchor, ProjectionWindowDirection, ProjectionWindowLimits,
    ProjectionWindowRequest, ProjectionWindowTarget, SessionActivityQuery, SessionActivityScope,
    SessionActivityTarget, SessionActivityWatchDelivery, SessionActivityWatchScope,
    SessionCatalogCursor, SessionCatalogPage, SessionCatalogQuery, SessionChildPage,
    SessionChildQuery, SessionDiscoveryScope, SessionId, SessionMilestonePage,
    SessionMilestoneQuery, SessionProjectionKind,
};

use crate::graph::{WorldGraph, WorldUpdate};
use crate::planner::{ResidencyBudgets, TierPlan};
use crate::source::{CatalogChange, GlanceBatch, SourceCapabilities, SourceError, SubtreeProbe};

/// Identity of one activity watch the coordinator manages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchKey(pub u64);

/// One operation for the driver to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Read a catalog page; no cursor restarts from the most recent sessions.
    ListCatalog {
        /// Continuation cursor.
        cursor: Option<SessionCatalogCursor>,
        /// Page size.
        limit: usize,
        /// Discovery scope.
        scope: SessionDiscoveryScope,
        /// Catalog filter.
        query: SessionCatalogQuery,
    },
    /// Subscribe to catalog changes.
    WatchCatalog {
        /// Discovery scope.
        scope: SessionDiscoveryScope,
    },
    /// Wait for the next catalog change on the open subscription.
    NextCatalogChange,
    /// Read a page of direct children.
    QueryChildren(SessionChildQuery),
    /// Open an activity watch.
    OpenActivityWatch {
        /// Coordinator identity of the watch.
        key: WatchKey,
        /// Watched scope.
        scope: SessionActivityWatchScope,
    },
    /// Wait for a watch's next delivery.
    PullActivityWatch {
        /// Watch to pull.
        key: WatchKey,
    },
    /// Close an activity watch.
    CloseActivityWatch {
        /// Watch to close.
        key: WatchKey,
    },
    /// Read milestones.
    ReadMilestones {
        /// Session.
        session: SessionId,
        /// Page query.
        query: SessionMilestoneQuery,
    },
    /// Read card data for several sessions (only when the source offers glance batches).
    GlanceBatch {
        /// Sessions.
        sessions: Vec<SessionId>,
    },
    /// Probe subtrees (only when the source offers subtree probes).
    ProbeSubtrees {
        /// Sessions.
        sessions: Vec<SessionId>,
    },
    /// Follow a projection window.
    OpenWindow {
        /// Session.
        session: SessionId,
        /// Window request.
        request: ProjectionWindowRequest,
    },
    /// Stop following a projection window.
    CloseWindow {
        /// Session.
        session: SessionId,
    },
}

/// The result of one [`Command`].
#[derive(Debug, Clone, PartialEq)]
pub enum Completion {
    /// A catalog page was read.
    CatalogPage {
        /// Whether the request had no cursor.
        first: bool,
        /// The page or failure.
        result: Result<SessionCatalogPage, SourceError>,
    },
    /// The catalog subscription opened.
    CatalogWatchOpened(Result<(), SourceError>),
    /// The catalog changed (or the subscription failed).
    CatalogChange(Result<CatalogChange, SourceError>),
    /// A child page was read.
    Children {
        /// The query that was read.
        query: SessionChildQuery,
        /// The page or failure.
        result: Result<SessionChildPage, SourceError>,
    },
    /// An activity watch opened.
    ActivityWatchOpened {
        /// Watch.
        key: WatchKey,
        /// Success or failure.
        result: Result<(), SourceError>,
    },
    /// An activity watch delivered.
    ActivityDelivery {
        /// Watch.
        key: WatchKey,
        /// The delivery or failure.
        result: Result<SessionActivityWatchDelivery, SourceError>,
    },
    /// Milestones were read.
    Milestones {
        /// Session.
        session: SessionId,
        /// The requested page size; the coordinator ignores it.
        limit: usize,
        /// The page or failure.
        result: Result<SessionMilestonePage, SourceError>,
    },
    /// Glances were read.
    Glances {
        /// Requested sessions.
        sessions: Vec<SessionId>,
        /// The glances or failure.
        result: Result<GlanceBatch, SourceError>,
    },
    /// Subtree probes were read.
    Probes {
        /// Requested sessions.
        sessions: Vec<SessionId>,
        /// The probes or failure.
        result: Result<Vec<SubtreeProbe>, SourceError>,
    },
    /// A window follow opened.
    WindowOpened {
        /// Session.
        session: SessionId,
        /// Success or failure.
        result: Result<(), SourceError>,
    },
    /// Nothing to apply: an activity watch was closed, or a watch or window that finished
    /// opening after it was closed was discarded.
    Cancelled,
}

/// Updates to apply and commands to run after a completion.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Step {
    /// World-graph updates, in order.
    pub updates: Vec<WorldUpdate>,
    /// Follow-up commands.
    pub commands: Vec<Command>,
}

/// Coordinator settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorConfig {
    /// Catalog discovery scope.
    pub scope: SessionDiscoveryScope,
    /// Catalog filter.
    pub query: SessionCatalogQuery,
    /// Catalog page size (clamped to 1..=source maximum).
    pub catalog_page: usize,
    /// Child page size (clamped to 1..=source maximum).
    pub child_page: usize,
    /// Cap on the child pages read while a parent stays expanded, whether or not its listing was
    /// already loaded when it was expanded. Reading the first page again (a child whose summary
    /// is not resident was spawned) starts the count over.
    pub child_pages_per_expansion: usize,
    /// Milestones requested per outline read (clamped to 1..=source maximum).
    pub outline_milestones: usize,
    /// Outline refresh interval.
    pub outline_refresh_ms: u64,
    /// Glance refresh interval (glance-batch sources only).
    pub glance_refresh_ms: u64,
    /// Delay before retrying a failed operation.
    pub retry_after_ms: u64,
    /// Budgets; the coordinator applies the window and activity-target limits and the resident
    /// items per window and live follow.
    pub budgets: ResidencyBudgets,
}

impl CoordinatorConfig {
    /// Defaults for `scope`.
    #[must_use]
    pub fn new(scope: SessionDiscoveryScope) -> Self {
        Self {
            scope,
            query: SessionCatalogQuery::default(),
            catalog_page: 100,
            child_page: 32,
            child_pages_per_expansion: 2,
            outline_milestones: 8,
            outline_refresh_ms: 60_000,
            glance_refresh_ms: 5_000,
            retry_after_ms: 2_000,
            budgets: ResidencyBudgets::default(),
        }
    }
}

/// A bounded tail window of a session's transcript holding about `items` items.
#[must_use]
pub fn tail_window_request(items: usize) -> ProjectionWindowRequest {
    let items = items.max(1);
    ProjectionWindowRequest {
        projection: SessionProjectionKind::Transcript,
        anchor: ProjectionWindowAnchor::Latest,
        direction: ProjectionWindowDirection::Backward,
        target: ProjectionWindowTarget {
            min_items: Some(items),
            ..ProjectionWindowTarget::default()
        },
        limits: ProjectionWindowLimits {
            max_items: items,
            max_events_scanned: items.saturating_mul(32).clamp(256, 4_096),
            max_bytes: 512 * 1024,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Opening,
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Shard {
    targets: Vec<SessionId>,
    parents: Vec<SessionId>,
    state: Lifecycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Retry {
    Window,
    Children,
    Milestones,
    Glance,
    CatalogWatch,
    Catalog,
}

/// Sessions glanced again, at most, after one catalog change without a delta.
const MAX_REVALIDATED_SESSIONS: usize = 512;

/// Turns tier plans into bounded subscriptions and requests.
#[derive(Debug)]
pub struct Coordinator {
    config: CoordinatorConfig,
    capabilities: SourceCapabilities,
    started: bool,
    catalog_in_flight: bool,
    catalog_refresh_pending: bool,
    catalog_watch: Option<Lifecycle>,
    windows: BTreeMap<SessionId, Lifecycle>,
    shards: BTreeMap<WatchKey, Shard>,
    next_key: u64,
    children_in_flight: BTreeSet<SessionId>,
    child_pages: BTreeMap<SessionId, usize>,
    milestones_in_flight: BTreeMap<SessionId, usize>,
    glance_in_flight: BTreeSet<SessionId>,
    glance_read_at: BTreeMap<SessionId, u64>,
    /// The revision of a catalog change that arrived without a delta, until the planned
    /// sessions are queued to be glanced again.
    revalidate_pending: Option<u64>,
    /// Planned sessions still to glance again after a change without a delta.
    revalidate: BTreeSet<SessionId>,
    retry_at: BTreeMap<(Retry, Option<SessionId>), u64>,
    now_ms: u64,
}

impl Coordinator {
    /// A coordinator using `capabilities` (from the source or its negotiation).
    #[must_use]
    pub const fn new(config: CoordinatorConfig, capabilities: SourceCapabilities) -> Self {
        Self {
            config,
            capabilities,
            started: false,
            catalog_in_flight: false,
            catalog_refresh_pending: false,
            catalog_watch: None,
            windows: BTreeMap::new(),
            shards: BTreeMap::new(),
            next_key: 0,
            children_in_flight: BTreeSet::new(),
            child_pages: BTreeMap::new(),
            milestones_in_flight: BTreeMap::new(),
            glance_in_flight: BTreeSet::new(),
            glance_read_at: BTreeMap::new(),
            revalidate_pending: None,
            revalidate: BTreeSet::new(),
            retry_at: BTreeMap::new(),
            now_ms: 0,
        }
    }

    /// The configuration.
    #[must_use]
    pub const fn config(&self) -> &CoordinatorConfig {
        &self.config
    }

    /// The capabilities in use.
    #[must_use]
    pub const fn capabilities(&self) -> &SourceCapabilities {
        &self.capabilities
    }

    /// Sessions with an open or opening window follow.
    pub fn windows(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.windows.keys().copied()
    }

    /// Number of open or opening activity watches.
    #[must_use]
    pub fn activity_watch_count(&self) -> usize {
        self.shards.len()
    }

    /// Activity targets across all watches.
    #[must_use]
    pub fn activity_target_count(&self) -> usize {
        self.shards.values().map(|shard| shard.targets.len()).sum()
    }

    /// Report that a window follow ended on its own (for example, its connection dropped).
    /// It is reopened by a later reconciliation after the retry delay, if still wanted. An
    /// [`AtlasDriver`](crate::driver::AtlasDriver) keeps the old window until a new one
    /// replaces it or [`Command::CloseWindow`] is submitted.
    ///
    /// # Panics
    ///
    /// With overflow checks enabled, when the current time plus
    /// [`CoordinatorConfig::retry_after_ms`] overflows.
    pub fn window_lost(&mut self, session: SessionId) {
        if self.windows.remove(&session).is_some() {
            self.back_off(Retry::Window, Some(session));
        }
    }

    fn back_off(&mut self, kind: Retry, session: Option<SessionId>) {
        self.retry_at
            .insert((kind, session), self.now_ms + self.config.retry_after_ms);
    }

    fn ready(&self, kind: Retry, session: Option<SessionId>) -> bool {
        self.retry_at
            .get(&(kind, session))
            .is_none_or(|at| self.now_ms >= *at)
    }

    fn catalog_command(&self, cursor: Option<SessionCatalogCursor>) -> Command {
        Command::ListCatalog {
            cursor,
            limit: self
                .config
                .catalog_page
                .clamp(1, self.capabilities.max_catalog_page.max(1)),
            scope: self.config.scope.clone(),
            query: self.config.query.clone(),
        }
    }

    /// Plan this frame's commands.
    ///
    /// `load_more_catalog` asks for the next catalog page (for example when the renderer shows
    /// the end of the loaded catalog).
    pub fn reconcile(
        &mut self,
        plan: &TierPlan,
        graph: &WorldGraph,
        load_more_catalog: bool,
        now_ms: u64,
    ) -> Vec<Command> {
        self.now_ms = now_ms;
        self.retry_at.retain(|_, at| *at > now_ms);
        let mut commands = Vec::new();
        self.reconcile_catalog(graph, load_more_catalog, &mut commands);
        self.reconcile_windows(plan, &mut commands);
        self.reconcile_watches(plan, &mut commands);
        self.reconcile_children(plan, graph, &mut commands);
        self.reconcile_outlines(plan, graph, &mut commands);
        self.reconcile_glances(plan, &mut commands);
        commands
    }

    fn reconcile_catalog(&mut self, graph: &WorldGraph, more: bool, commands: &mut Vec<Command>) {
        if !self.started {
            self.started = true;
            self.catalog_in_flight = true;
            commands.push(self.catalog_command(None));
        } else if !self.catalog_in_flight && self.ready(Retry::Catalog, None) {
            if !graph.catalog().loaded || self.catalog_refresh_pending {
                self.catalog_refresh_pending = false;
                self.catalog_in_flight = true;
                commands.push(self.catalog_command(None));
            } else if more && let Some(cursor) = graph.catalog().next_cursor.clone() {
                self.catalog_in_flight = true;
                commands.push(self.catalog_command(Some(cursor)));
            }
        }
        if self.catalog_watch.is_none() && self.ready(Retry::CatalogWatch, None) {
            self.catalog_watch = Some(Lifecycle::Opening);
            commands.push(Command::WatchCatalog {
                scope: self.config.scope.clone(),
            });
        }
    }

    fn reconcile_windows(&mut self, plan: &TierPlan, commands: &mut Vec<Command>) {
        let limit = self
            .capabilities
            .max_windows
            .min(self.config.budgets.windows);
        let mut wanted: Vec<(DataTier, SessionId)> = plan
            .nodes
            .iter()
            .filter(|(_, node)| node.granted.follows_window())
            .filter_map(|(id, node)| Some((node.granted, id.session_id()?)))
            .collect();
        wanted.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        wanted.truncate(limit);
        let stale: Vec<SessionId> = self
            .windows
            .keys()
            .filter(|id| !wanted.iter().any(|(_, wanted)| wanted == *id))
            .copied()
            .collect();
        for session in stale {
            self.windows.remove(&session);
            commands.push(Command::CloseWindow { session });
        }
        for (tier, session) in wanted {
            if self.windows.len() >= limit {
                break;
            }
            if self.windows.contains_key(&session) || !self.ready(Retry::Window, Some(session)) {
                continue;
            }
            let items = if tier == DataTier::Live {
                self.config.budgets.live_items
            } else {
                self.config.budgets.window_items
            };
            self.windows.insert(session, Lifecycle::Opening);
            commands.push(Command::OpenWindow {
                session,
                request: tail_window_request(items),
            });
        }
    }

    const fn activity_wanted(&self, tier: DataTier) -> bool {
        match tier {
            DataTier::Activity => true,
            DataTier::Glance | DataTier::Outline => self.capabilities.glance_batch.is_none(),
            DataTier::Catalog | DataTier::Window | DataTier::Live => false,
        }
    }

    fn reconcile_watches(&mut self, plan: &TierPlan, commands: &mut Vec<Command>) {
        let caps = self.capabilities;
        let per_target = caps.max_watch_targets.max(1);
        let per_parent = caps.max_watch_child_windows.max(1);
        let max_watches = caps.max_activity_watches;
        let target_limit = self
            .config
            .budgets
            .activity_targets
            .min(max_watches.saturating_mul(per_target));
        let targets: BTreeSet<SessionId> = plan
            .nodes
            .iter()
            .filter(|(_, node)| self.activity_wanted(node.granted))
            .filter_map(|(id, _)| id.session_id())
            .take(target_limit)
            .collect();
        let parents: BTreeSet<SessionId> = plan
            .expand
            .iter()
            .filter_map(bcode_atlas_models::NodeId::session_id)
            .take(max_watches.saturating_mul(per_parent))
            .collect();

        // Keep shards that are still mostly wanted; reopening changes scope, so tolerate a
        // minority of stale members instead of churning.
        let mut close = Vec::new();
        for (key, shard) in &self.shards {
            let total = shard.targets.len() + shard.parents.len();
            let stale = shard
                .targets
                .iter()
                .filter(|id| !targets.contains(id))
                .count()
                + shard
                    .parents
                    .iter()
                    .filter(|id| !parents.contains(id))
                    .count();
            if total == 0 || stale * 2 > total || stale == total {
                close.push(*key);
            }
        }
        for key in close {
            self.shards.remove(&key);
            commands.push(Command::CloseActivityWatch { key });
        }
        let covered_targets: BTreeSet<SessionId> = self
            .shards
            .values()
            .flat_map(|shard| shard.targets.iter().copied())
            .collect();
        let covered_parents: BTreeSet<SessionId> = self
            .shards
            .values()
            .flat_map(|shard| shard.parents.iter().copied())
            .collect();
        let mut new_targets: Vec<SessionId> =
            targets.difference(&covered_targets).copied().collect();
        let mut new_parents: Vec<SessionId> =
            parents.difference(&covered_parents).copied().collect();
        let held: usize = covered_targets.len();
        new_targets.truncate(target_limit.saturating_sub(held));
        while (!new_targets.is_empty() || !new_parents.is_empty())
            && self.shards.len() < max_watches
        {
            let take_targets = new_targets.len().min(per_target);
            let take_parents = new_parents.len().min(per_parent);
            let shard_targets: Vec<SessionId> = new_targets.drain(..take_targets).collect();
            let shard_parents: Vec<SessionId> = new_parents.drain(..take_parents).collect();
            let key = WatchKey(self.next_key);
            self.next_key += 1;
            let scope = SessionActivityWatchScope {
                activity: shard_targets
                    .iter()
                    .map(|session_id| SessionActivityTarget {
                        session_id: *session_id,
                        query: SessionActivityQuery {
                            scope: SessionActivityScope::Own,
                            after: None,
                            limit: 1,
                        },
                    })
                    .collect(),
                children: shard_parents
                    .iter()
                    .map(|parent_id| self.child_query(*parent_id, None))
                    .collect(),
                glance: Vec::new(),
            };
            self.shards.insert(
                key,
                Shard {
                    targets: shard_targets,
                    parents: shard_parents,
                    state: Lifecycle::Opening,
                },
            );
            commands.push(Command::OpenActivityWatch { key, scope });
        }
    }

    fn child_query(&self, parent_id: SessionId, after: Option<SessionId>) -> SessionChildQuery {
        SessionChildQuery {
            parent_id,
            after,
            limit: self
                .config
                .child_page
                .clamp(1, self.capabilities.max_child_page.max(1)),
        }
    }

    fn reconcile_children(
        &mut self,
        plan: &TierPlan,
        graph: &WorldGraph,
        commands: &mut Vec<Command>,
    ) {
        for parent in plan
            .expand
            .iter()
            .filter_map(bcode_atlas_models::NodeId::session_id)
        {
            let Some(node) = graph.session(parent) else {
                continue;
            };
            // Counted from the expansion on, also for a listing something else loaded.
            let pages = *self.child_pages.entry(parent).or_insert(0);
            if self.children_in_flight.contains(&parent)
                || !self.ready(Retry::Children, Some(parent))
            {
                continue;
            }
            let listing = &node.children;
            let after = if !listing.loaded {
                self.child_pages.insert(parent, 0);
                None
            } else if let Some(next) = listing.next_after
                && pages < self.config.child_pages_per_expansion
            {
                Some(next)
            } else {
                continue;
            };
            self.children_in_flight.insert(parent);
            commands.push(Command::QueryChildren(self.child_query(parent, after)));
        }
        // Forget page counts of parents no longer expanded, so a later expansion reads afresh.
        let expanded: BTreeSet<SessionId> = plan
            .expand
            .iter()
            .filter_map(bcode_atlas_models::NodeId::session_id)
            .collect();
        self.child_pages
            .retain(|parent, _| expanded.contains(parent));
    }

    fn milestone_command(&mut self, session: SessionId) -> Command {
        let limit = self
            .config
            .outline_milestones
            .clamp(1, self.capabilities.max_milestone_page.max(1));
        self.milestones_in_flight.insert(session, 1);
        Command::ReadMilestones {
            session,
            // The latest milestones, newest first: one bounded page is always current, however
            // many were published since the last read.
            query: SessionMilestoneQuery {
                after_sequence: None,
                limit,
                newest_first: true,
            },
        }
    }

    fn reconcile_outlines(
        &mut self,
        plan: &TierPlan,
        graph: &WorldGraph,
        commands: &mut Vec<Command>,
    ) {
        let sessions: Vec<SessionId> = plan
            .nodes
            .iter()
            .filter(|(_, node)| {
                // A node kept warm at a higher tier still needs milestones to draw the
                // outline band it is shown at.
                node.granted == DataTier::Outline
                    || (node.granted > DataTier::Outline
                        && [node.band, node.upcoming_band].contains(&Some(DetailBand::Outline)))
            })
            .filter_map(|(id, _)| id.session_id())
            .collect();
        for session in sessions {
            if self.milestones_in_flight.contains_key(&session)
                || !self.ready(Retry::Milestones, Some(session))
            {
                continue;
            }
            let Some(node) = graph.session(session) else {
                continue;
            };
            let fresh = node.outline.as_ref().is_some_and(|outline| {
                outline.caught_up
                    && self.now_ms.saturating_sub(outline.read_at_ms)
                        < self.config.outline_refresh_ms
            });
            if !fresh {
                let command = self.milestone_command(session);
                commands.push(command);
            }
        }
    }

    fn reconcile_glances(&mut self, plan: &TierPlan, commands: &mut Vec<Command>) {
        let Some(batch) = self.capabilities.glance_batch else {
            return;
        };
        let now = self.now_ms;
        let refresh = self.config.glance_refresh_ms;
        if self.revalidate_pending.take().is_some() {
            // The re-read first page cannot tell whether a session on a later page left the
            // catalog: glance every planned session (visible or granted more than the
            // catalog) again, whatever its tier, and absent ones are removed.
            let planned = plan.nodes.keys().filter_map(NodeId::session_id);
            for id in planned {
                if self.revalidate.len() >= MAX_REVALIDATED_SESSIONS {
                    break;
                }
                self.revalidate.insert(id);
            }
        }
        let revalidated: Vec<SessionId> = self
            .revalidate
            .iter()
            .copied()
            .filter(|id| !self.glance_in_flight.contains(id))
            .filter(|id| self.ready(Retry::Glance, Some(*id)))
            .collect();
        for id in &revalidated {
            self.revalidate.remove(id);
        }
        let due: Vec<SessionId> = plan
            .nodes
            .iter()
            // A followed window does not carry the card's runtime summary (model, usage,
            // children), so windowed nodes keep their glance too.
            .filter(|(_, node)| node.granted >= DataTier::Glance)
            .filter_map(|(id, _)| id.session_id())
            .filter(|id| !self.glance_in_flight.contains(id))
            .filter(|id| self.ready(Retry::Glance, Some(*id)))
            .filter(|id| {
                self.glance_read_at
                    .get(id)
                    .is_none_or(|at| now.saturating_sub(*at) >= refresh)
            })
            .filter(|id| !revalidated.contains(id))
            .chain(revalidated.iter().copied())
            .collect();
        for chunk in due.chunks(batch.max(1)) {
            self.glance_in_flight.extend(chunk.iter().copied());
            commands.push(Command::GlanceBatch {
                sessions: chunk.to_vec(),
            });
        }
    }

    /// Consume one completion. Apply [`Step::updates`] to the world graph in order and submit
    /// [`Step::commands`].
    ///
    /// # Panics
    ///
    /// With overflow checks enabled, when ten times [`CoordinatorConfig::glance_refresh_ms`]
    /// overflows, or a failure's `now_ms` plus [`CoordinatorConfig::retry_after_ms`] does.
    #[allow(clippy::too_many_lines)]
    pub fn complete(&mut self, completion: Completion, now_ms: u64) -> Step {
        self.now_ms = now_ms;
        let mut step = Step::default();
        match completion {
            Completion::Cancelled => {}
            Completion::CatalogPage { first, result } => {
                self.catalog_in_flight = false;
                match result {
                    Ok(page) => step.updates.push(WorldUpdate::CatalogPage {
                        page: Box::new(page),
                        first,
                    }),
                    Err(_) => self.back_off(Retry::Catalog, None),
                }
                if self.catalog_refresh_pending {
                    self.catalog_refresh_pending = false;
                    self.catalog_in_flight = true;
                    step.commands.push(self.catalog_command(None));
                }
            }
            Completion::CatalogWatchOpened(result) => {
                if result.is_ok() {
                    self.catalog_watch = Some(Lifecycle::Open);
                    step.commands.push(Command::NextCatalogChange);
                } else {
                    self.catalog_watch = None;
                    self.back_off(Retry::CatalogWatch, None);
                }
            }
            Completion::CatalogChange(result) => {
                if let Ok(change) = result {
                    if change.changed.is_none() && self.capabilities.glance_batch.is_some() {
                        self.revalidate_pending = Some(change.revision);
                    }
                    step.updates.push(WorldUpdate::CatalogChanged {
                        revision: change.revision,
                        changed: change.changed,
                        removed: change.removed,
                    });
                    if self.catalog_in_flight {
                        self.catalog_refresh_pending = true;
                    } else {
                        self.catalog_in_flight = true;
                        step.commands.push(self.catalog_command(None));
                    }
                    step.commands.push(Command::NextCatalogChange);
                } else {
                    self.catalog_watch = None;
                    self.back_off(Retry::CatalogWatch, None);
                }
            }
            Completion::Children { query, result } => {
                let parent = query.parent_id;
                self.children_in_flight.remove(&parent);
                match result {
                    Ok(page) => {
                        if let Some(pages) = self.child_pages.get_mut(&parent) {
                            *pages += 1;
                        }
                        if let Some(limit) = self.capabilities.subtree_probe
                            && !page.children.is_empty()
                        {
                            let ids: Vec<SessionId> =
                                page.children.iter().map(|child| child.id).collect();
                            for chunk in ids.chunks(limit.max(1)) {
                                step.commands.push(Command::ProbeSubtrees {
                                    sessions: chunk.to_vec(),
                                });
                            }
                        }
                        step.updates.push(WorldUpdate::ChildPage {
                            parent,
                            first: query.after.is_none(),
                            page,
                        });
                    }
                    Err(_) => self.back_off(Retry::Children, Some(parent)),
                }
            }
            Completion::ActivityWatchOpened { key, result } => {
                match (self.shards.get_mut(&key), result) {
                    (Some(shard), Ok(())) => {
                        shard.state = Lifecycle::Open;
                        step.commands.push(Command::PullActivityWatch { key });
                    }
                    (Some(_), Err(_)) => {
                        self.shards.remove(&key);
                    }
                    // Closed while opening; the driver closes the late handle.
                    (None, _) => {}
                }
            }
            Completion::ActivityDelivery { key, result } => {
                let Some(shard) = self.shards.get(&key) else {
                    return step;
                };
                if let Ok(delivery) = result {
                    for page in delivery.snapshot.activity.into_iter().flatten() {
                        step.updates.push(WorldUpdate::Activity(page));
                    }
                    for (parent, page) in shard.parents.iter().zip(delivery.snapshot.children) {
                        if let Ok(page) = page {
                            step.updates.push(WorldUpdate::ChildPage {
                                parent: *parent,
                                first: true,
                                page,
                            });
                        }
                    }
                    step.commands.push(Command::PullActivityWatch { key });
                } else {
                    self.shards.remove(&key);
                    step.commands.push(Command::CloseActivityWatch { key });
                }
            }
            Completion::Milestones {
                session,
                limit,
                result,
            } => {
                self.milestones_in_flight.remove(&session);
                match result {
                    Ok(mut page) => {
                        // Newest first: the graph keeps milestones in publication order, and
                        // this page is the current tail, so the outline is caught up.
                        let _ = limit;
                        page.milestones.reverse();
                        page.next_after_sequence = None;
                        step.updates.push(WorldUpdate::Outline {
                            session,
                            page,
                            read_at_ms: now_ms,
                        });
                    }
                    Err(_) => self.back_off(Retry::Milestones, Some(session)),
                }
            }
            Completion::Glances { sessions, result } => {
                for id in &sessions {
                    self.glance_in_flight.remove(id);
                }
                match result {
                    Ok(batch) => {
                        for id in &sessions {
                            self.glance_read_at.insert(*id, now_ms);
                        }
                        step.updates.push(WorldUpdate::Glances(batch.glances));
                        // An absent session left the catalog; a damaged one is shown as such.
                        if !batch.missing.is_empty() {
                            step.updates.push(WorldUpdate::CatalogChanged {
                                revision: 0,
                                changed: Some(Vec::new()),
                                removed: batch.missing,
                            });
                        }
                        if !batch.unavailable.is_empty() {
                            step.updates
                                .push(WorldUpdate::Unavailable(batch.unavailable));
                        }
                    }
                    Err(_) => {
                        for id in sessions {
                            self.back_off(Retry::Glance, Some(id));
                        }
                    }
                }
            }
            Completion::Probes { result, .. } => {
                if let Ok(probes) = result {
                    step.updates.push(WorldUpdate::Probes(probes));
                }
            }
            Completion::WindowOpened { session, result } => {
                if result.is_ok() {
                    if let Some(state) = self.windows.get_mut(&session) {
                        *state = Lifecycle::Open;
                    }
                } else {
                    self.windows.remove(&session);
                    self.back_off(Retry::Window, Some(session));
                }
            }
        }
        self.glance_read_at
            .retain(|_, at| now_ms.saturating_sub(*at) < 10 * self.config.glance_refresh_ms.max(1));
        step
    }
}

#[cfg(test)]
mod tests {
    use bcode_atlas_models::NodeId;

    use super::*;
    use crate::planner::{NodePlan, Visibility};

    fn id(n: u128) -> SessionId {
        format!("{n:032x}").parse().unwrap()
    }

    fn plan_with(entries: &[(u128, DataTier)], expand: &[u128]) -> TierPlan {
        let mut plan = TierPlan::default();
        for (n, tier) in entries {
            plan.nodes.insert(
                NodeId::Session(id(*n)),
                NodePlan {
                    visibility: Visibility::Drawn,
                    band: None,
                    upcoming_band: None,
                    wanted: *tier,
                    granted: *tier,
                    draw: None,
                    last_wanted_ms: 0,
                },
            );
        }
        plan.expand = expand.iter().map(|n| NodeId::Session(id(*n))).collect();
        plan
    }

    fn coordinator() -> Coordinator {
        Coordinator::new(
            CoordinatorConfig::new(SessionDiscoveryScope::AllWorkingDirectories),
            SourceCapabilities::CURRENT_DAEMON,
        )
    }

    #[test]
    fn first_reconcile_starts_catalog_and_watch() {
        let mut coordinator = coordinator();
        let commands =
            coordinator.reconcile(&TierPlan::default(), &WorldGraph::default(), false, 0);
        assert!(matches!(
            commands[0],
            Command::ListCatalog { cursor: None, .. }
        ));
        assert!(matches!(commands[1], Command::WatchCatalog { .. }));
        // Nothing is repeated while in flight.
        assert_eq!(
            coordinator.reconcile(&TierPlan::default(), &WorldGraph::default(), false, 1),
            Vec::new()
        );
    }

    #[test]
    fn activity_targets_shard_within_watch_limits() {
        let mut coordinator = coordinator();
        let entries: Vec<(u128, DataTier)> = (0..40).map(|n| (n, DataTier::Activity)).collect();
        let plan = plan_with(&entries, &[0, 1]);
        let commands = coordinator.reconcile(&plan, &WorldGraph::default(), false, 0);
        let scopes: Vec<&SessionActivityWatchScope> = commands
            .iter()
            .filter_map(|command| match command {
                Command::OpenActivityWatch { scope, .. } => Some(scope),
                _ => None,
            })
            .collect();
        assert_eq!(scopes.len(), 3);
        assert!(
            scopes
                .iter()
                .all(|scope| scope.activity.len() <= 16 && scope.children.len() <= 8)
        );
        assert_eq!(
            scopes
                .iter()
                .map(|scope| scope.activity.len())
                .sum::<usize>(),
            40
        );
        assert_eq!(coordinator.activity_target_count(), 40);
        // Dropping a few targets keeps shards (tolerated stale minority).
        let fewer: Vec<(u128, DataTier)> = (0..37).map(|n| (n, DataTier::Activity)).collect();
        let commands = coordinator.reconcile(
            &plan_with(&fewer, &[0, 1]),
            &WorldGraph::default(),
            false,
            1,
        );
        assert!(
            !commands
                .iter()
                .any(|c| matches!(c, Command::CloseActivityWatch { .. }))
        );
    }

    #[test]
    fn windows_open_and_close_with_the_plan_and_back_off_on_failure() {
        let mut coordinator = coordinator();
        let plan = plan_with(&[(1, DataTier::Window), (2, DataTier::Live)], &[]);
        let commands = coordinator.reconcile(&plan, &WorldGraph::default(), false, 0);
        let opened: Vec<SessionId> = commands
            .iter()
            .filter_map(|command| match command {
                Command::OpenWindow { session, .. } => Some(*session),
                _ => None,
            })
            .collect();
        assert_eq!(opened, vec![id(2), id(1)]);
        coordinator.complete(
            Completion::WindowOpened {
                session: id(1),
                result: Err(SourceError::Closed),
            },
            10,
        );
        let commands = coordinator.reconcile(&plan, &WorldGraph::default(), false, 100);
        assert!(
            !commands
                .iter()
                .any(|c| matches!(c, Command::OpenWindow { .. }))
        );
        let commands = coordinator.reconcile(&plan, &WorldGraph::default(), false, 5_000);
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, Command::OpenWindow { session, .. } if *session == id(1)))
        );
        let commands =
            coordinator.reconcile(&TierPlan::default(), &WorldGraph::default(), false, 5_001);
        assert_eq!(
            commands
                .iter()
                .filter(|c| matches!(c, Command::CloseWindow { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn window_follows_never_exceed_the_source_limit() {
        let mut coordinator = Coordinator::new(
            CoordinatorConfig {
                budgets: ResidencyBudgets {
                    windows: 100,
                    ..ResidencyBudgets::default()
                },
                ..CoordinatorConfig::new(SessionDiscoveryScope::AllWorkingDirectories)
            },
            SourceCapabilities::CURRENT_DAEMON,
        );
        let entries: Vec<(u128, DataTier)> = (0..20).map(|n| (n, DataTier::Window)).collect();
        let commands =
            coordinator.reconcile(&plan_with(&entries, &[]), &WorldGraph::default(), false, 0);
        assert_eq!(
            commands
                .iter()
                .filter(|c| matches!(c, Command::OpenWindow { .. }))
                .count(),
            8
        );
    }

    /// A page with one child, `n`, and more after it.
    fn endless_page(n: u128) -> SessionChildPage {
        SessionChildPage {
            children: vec![crate::graph::tests::summary(id(n), Some(id(1)), 1)],
            next_after: Some(id(n)),
            complete: true,
            issues: Vec::new(),
        }
    }

    /// Child pages read for parent 1 until the coordinator asks for no more.
    fn read_children(coordinator: &mut Coordinator, graph: &mut WorldGraph) -> usize {
        let plan = plan_with(&[], &[1]);
        for (read, child) in (100..120).enumerate() {
            let query = coordinator
                .reconcile(&plan, graph, false, 0)
                .into_iter()
                .find_map(|command| match command {
                    Command::QueryChildren(query) => Some(query),
                    _ => None,
                });
            let Some(query) = query else {
                return read;
            };
            let step = coordinator.complete(
                Completion::Children {
                    query,
                    result: Ok(endless_page(child)),
                },
                0,
            );
            for update in step.updates {
                graph.apply(update);
            }
        }
        panic!("the child pages are not capped");
    }

    #[test]
    fn the_child_page_cap_holds_for_listings_already_loaded() {
        let mut graph = WorldGraph::default();
        graph.apply(WorldUpdate::Known(Box::new(crate::graph::tests::summary(
            id(1),
            None,
            1,
        ))));
        // An activity watch delivered the first page before the coordinator read any.
        graph.apply(WorldUpdate::ChildPage {
            parent: id(1),
            first: true,
            page: endless_page(50),
        });
        let mut coordinator = coordinator();
        let cap = coordinator.config().child_pages_per_expansion;
        assert_eq!(read_children(&mut coordinator, &mut graph), cap);
        assert_eq!(read_children(&mut coordinator, &mut graph), 0);
        // Collapsed and expanded again: another bounded read, not all pages.
        let _ = coordinator.reconcile(&TierPlan::default(), &graph, false, 0);
        assert_eq!(read_children(&mut coordinator, &mut graph), cap);
    }

    #[test]
    fn a_change_without_a_delta_refreshes_the_catalog() {
        let mut coordinator = coordinator();
        let graph = WorldGraph::default();
        let _ = coordinator.reconcile(&TierPlan::default(), &graph, false, 0);
        let _ = coordinator.complete(
            Completion::CatalogPage {
                first: true,
                result: Err(SourceError::failed("test", "first page lost")),
            },
            1,
        );
        let step = coordinator.complete(
            Completion::CatalogChange(Ok(CatalogChange {
                revision: 9,
                changed: None,
                removed: Vec::new(),
            })),
            2,
        );
        assert!(matches!(
            step.updates.as_slice(),
            [WorldUpdate::CatalogChanged {
                revision: 9,
                changed: None,
                ..
            }]
        ));
        assert!(
            step.commands
                .iter()
                .any(|command| matches!(command, Command::ListCatalog { cursor: None, .. })),
            "the visible pages are read again: {:?}",
            step.commands
        );
        assert!(step.commands.contains(&Command::NextCatalogChange));
    }

    #[test]
    fn a_change_without_a_delta_glances_every_planned_session_again() {
        let mut coordinator = Coordinator::new(
            CoordinatorConfig::new(SessionDiscoveryScope::AllWorkingDirectories),
            SourceCapabilities {
                glance_batch: Some(2),
                ..SourceCapabilities::CURRENT_DAEMON
            },
        );
        // Drawn sessions on later catalog pages, at tiers that are never glanced otherwise.
        let plan = plan_with(
            &[
                (1, DataTier::Catalog),
                (2, DataTier::Catalog),
                (3, DataTier::Catalog),
            ],
            &[],
        );
        let glanced = |commands: &[Command]| -> Vec<SessionId> {
            commands
                .iter()
                .filter_map(|command| match command {
                    Command::GlanceBatch { sessions } => Some(sessions.clone()),
                    _ => None,
                })
                .flatten()
                .collect()
        };
        let graph = WorldGraph::default();
        assert_eq!(
            glanced(&coordinator.reconcile(&plan, &graph, false, 0)),
            Vec::<SessionId>::new()
        );
        let _ = coordinator.complete(
            Completion::CatalogChange(Ok(CatalogChange {
                revision: 4,
                changed: None,
                removed: Vec::new(),
            })),
            1,
        );
        let commands = coordinator.reconcile(&plan, &graph, false, 2);
        let mut sessions = glanced(&commands);
        sessions.sort();
        assert_eq!(sessions, vec![id(1), id(2), id(3)]);
        // Batches stay within the source's limit, and a revalidation is done once.
        assert!(commands.iter().all(|command| match command {
            Command::GlanceBatch { sessions } => sessions.len() <= 2,
            _ => true,
        }));
        assert_eq!(
            glanced(&coordinator.reconcile(&plan, &graph, false, 3)),
            Vec::<SessionId>::new()
        );
        // A change with a delta names what changed: nothing is glanced again.
        let _ = coordinator.complete(
            Completion::CatalogChange(Ok(CatalogChange {
                revision: 5,
                changed: Some(vec![id(9)]),
                removed: Vec::new(),
            })),
            4,
        );
        assert_eq!(
            glanced(&coordinator.reconcile(&plan, &graph, false, 5)),
            Vec::<SessionId>::new()
        );
    }

    #[test]
    fn absent_and_damaged_glances_remove_and_flag_sessions() {
        let mut coordinator = coordinator();
        let step = coordinator.complete(
            Completion::Glances {
                sessions: vec![id(1), id(2), id(3)],
                result: Ok(GlanceBatch {
                    glances: vec![crate::source::SessionGlance {
                        session_id: id(1),
                        ..crate::source::SessionGlance::default()
                    }],
                    missing: vec![id(2)],
                    unavailable: vec![(id(3), "event log damaged".to_owned())],
                }),
            },
            5,
        );
        let mut graph = WorldGraph::default();
        for n in 1..=3 {
            graph.apply(WorldUpdate::Known(Box::new(crate::graph::tests::summary(
                id(n),
                None,
                1,
            ))));
        }
        for update in step.updates {
            graph.apply(update);
        }
        assert!(
            graph
                .session(id(1))
                .is_some_and(|node| node.glance.is_some())
        );
        assert!(graph.session(id(2)).is_none(), "an absent session left");
        assert_eq!(
            graph.session(id(3)).and_then(|node| node.issue.as_deref()),
            Some("event log damaged")
        );
    }
}
