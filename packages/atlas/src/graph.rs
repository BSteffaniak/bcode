//! The world graph: every session Atlas currently knows about and the data loaded for it.
//!
//! The graph grows incrementally from catalog pages, direct-child pages, spawn notifications
//! and direct summary reads; activity, glances and other data for sessions that are not
//! resident are ignored. Children are discovered lazily, one level and one page at a
//! time. Memory is bounded by [`GraphLimits`]: once the graph holds more sessions than its
//! limit, the least recently touched sessions that are neither protected nor parents of
//! resident children are evicted. Eviction forgets only derived, re-loadable data; node
//! identities stay stable because they derive from session IDs.

use std::collections::{BTreeMap, BTreeSet};

use bcode_atlas_models::plugin::{NodeParent, PluginNode};
use bcode_atlas_models::{DataTier, NodeId, PluginNodeKey};
use bcode_session_models::{
    SessionActivity, SessionActivityPage, SessionActivityState, SessionCatalogCursor,
    SessionCatalogPage, SessionCatalogStatus, SessionChildPage, SessionId, SessionMilestoneEntry,
    SessionMilestonePage, SessionSummary,
};

use crate::source::{SessionGlance, SubtreeProbe};

/// Memory bounds for the world graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphLimits {
    /// Resident sessions to evict down to; protected sessions and parents of resident
    /// children can exceed it.
    pub max_sessions: usize,
    /// Maximum milestones retained per session outline.
    pub max_outline_milestones: usize,
    /// Maximum issues retained per child listing.
    pub max_issues: usize,
}

impl Default for GraphLimits {
    fn default() -> Self {
        Self {
            max_sessions: 4_096,
            max_outline_milestones: 8,
            max_issues: 8,
        }
    }
}

/// Discovery state of one session's direct children.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChildListing {
    /// Whether the first page has been read and need not be read again.
    pub loaded: bool,
    /// Cursor for the next page, when more candidates remain.
    pub next_after: Option<SessionId>,
    /// Whether discovery was trustworthy on the most recent page.
    pub complete: bool,
    /// Bounded reasons discovery could not be fully verified.
    pub issues: Vec<String>,
    /// Rolled-up subtree state, when the source can probe it.
    pub probe: Option<SubtreeProbe>,
}

/// The most recent milestones read for a session.
///
/// The coordinator reads one bounded page of the latest milestones. Applying a page appends
/// the entries newer than those held and keeps only the newest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOutline {
    /// Most recent milestones, oldest first, bounded by [`GraphLimits::max_outline_milestones`].
    pub milestones: Vec<SessionMilestoneEntry>,
    /// Exclusive cursor to continue reading from.
    pub next_after_sequence: Option<u64>,
    /// Whether the last read reached the end of the published milestones.
    pub caught_up: bool,
    /// When the latest page was read, in milliseconds on the coordinator's clock.
    ///
    /// This is the `now_ms` given to
    /// [`Coordinator::complete`](crate::coordinator::Coordinator::complete), which need not be
    /// Unix time.
    pub read_at_ms: u64,
}

/// Everything loaded for one session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionNode {
    /// Latest catalog summary.
    pub summary: SessionSummary,
    /// Latest activity observation.
    pub activity: Option<SessionActivity>,
    /// When `activity` was observed, in Unix milliseconds.
    pub activity_observed_at_ms: Option<u64>,
    /// Latest glance, when the source offers glance batches.
    pub glance: Option<SessionGlance>,
    /// Latest outline.
    pub outline: Option<SessionOutline>,
    /// Direct-child discovery.
    pub children: ChildListing,
    /// Canonical parent event sequence that spawned this session, when known.
    pub spawn_anchor: Option<u64>,
    /// Whether a catalog change reported this summary stale.
    pub stale: bool,
    /// Why the session's state could not be read, when the source reported it damaged or
    /// unreadable. Renderers show it rather than a load that never finishes.
    pub issue: Option<String>,
    last_touched: u64,
}

impl SessionNode {
    fn new(summary: SessionSummary, tick: u64) -> Self {
        Self {
            summary,
            activity: None,
            activity_observed_at_ms: None,
            glance: None,
            outline: None,
            children: ChildListing::default(),
            spawn_anchor: None,
            stale: false,
            issue: None,
            last_touched: tick,
        }
    }

    /// The session ID.
    #[must_use]
    pub const fn id(&self) -> SessionId {
        self.summary.id
    }

    /// Activity facts from the freshest source (glance or activity observation).
    #[must_use]
    pub fn states(&self) -> &[SessionActivityState] {
        match (&self.glance, &self.activity) {
            (Some(glance), Some(activity))
                if Some(glance.observed_at_ms) < self.activity_observed_at_ms =>
            {
                &activity.states
            }
            (Some(glance), _) => &glance.states,
            (None, Some(activity)) => &activity.states,
            (None, None) => &[],
        }
    }

    /// The best tier whose data is resident, ignoring window follows (which the coordinator
    /// tracks).
    #[must_use]
    pub fn cached_tier(&self) -> DataTier {
        let glance = self.glance.is_some()
            || self
                .activity
                .as_ref()
                .is_some_and(|activity| activity.evidence.is_some());
        if glance && self.outline.is_some() {
            DataTier::Outline
        } else if glance {
            DataTier::Glance
        } else if self.activity.is_some() {
            DataTier::Activity
        } else {
            DataTier::Catalog
        }
    }
}

/// Catalog discovery progress.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CatalogProgress {
    /// Highest observed catalog revision; a replaced daemon restarts at lower ones.
    pub revision: u64,
    /// Cursor for the next page, when more remain.
    pub next_cursor: Option<SessionCatalogCursor>,
    /// Whether the first page has been read.
    pub loaded: bool,
    /// Latest discovery status.
    pub status: SessionCatalogStatus,
}

/// One change to the world graph.
#[derive(Debug, Clone, PartialEq)]
pub enum WorldUpdate {
    /// A catalog page was read. `first` is true for a page read without a cursor.
    CatalogPage {
        /// The page.
        page: Box<SessionCatalogPage>,
        /// Whether this page restarted the catalog listing.
        first: bool,
    },
    /// The catalog changed; listed sessions (when known) are stale.
    CatalogChanged {
        /// New revision.
        revision: u64,
        /// Changed sessions, when the source reports deltas.
        changed: Option<Vec<SessionId>>,
        /// Sessions that left the catalog.
        removed: Vec<SessionId>,
    },
    /// A page of a session's direct children was read.
    ChildPage {
        /// Parent session.
        parent: SessionId,
        /// Whether the page was read from the start of the listing.
        first: bool,
        /// The page.
        page: SessionChildPage,
    },
    /// A parent's event stream reported a new child.
    ChildSpawned {
        /// Parent session.
        parent: SessionId,
        /// Child summary, when available; otherwise the next child page supplies it.
        child: Option<Box<SessionSummary>>,
        /// Child session.
        child_id: SessionId,
        /// Canonical parent event sequence of the spawn, for inline placement. Discarded when
        /// the child is not resident and `child` is `None`.
        anchor: Option<u64>,
    },
    /// One session's summary was read directly (for example the session a renderer opened),
    /// outside catalog and child paging; it leaves their progress alone.
    Known(Box<SessionSummary>),
    /// An activity observation arrived.
    Activity(SessionActivityPage),
    /// Glances arrived.
    Glances(Vec<SessionGlance>),
    /// Subtree probes arrived.
    Probes(Vec<SubtreeProbe>),
    /// Sessions whose state could not be read (damaged or unreadable), with why. A later
    /// glance of the session clears it.
    Unavailable(Vec<(SessionId, String)>),
    /// A milestone page arrived.
    Outline {
        /// Session.
        session: SessionId,
        /// The page.
        page: SessionMilestonePage,
        /// Read time in milliseconds, on the coordinator's clock.
        read_at_ms: u64,
    },
}

impl WorldUpdate {
    /// Whether the update always changes what a layout reads (sessions, summaries, parent
    /// links or spawn anchors). Activity and glances change it only when activity states
    /// move, which [`WorldGraph::apply`] checks per session.
    #[must_use]
    pub const fn is_structural(&self) -> bool {
        match self {
            Self::CatalogPage { .. }
            | Self::ChildPage { .. }
            | Self::ChildSpawned { .. }
            | Self::Known(_) => true,
            Self::CatalogChanged { removed, .. } => !removed.is_empty(),
            Self::Activity(_)
            | Self::Glances(_)
            | Self::Probes(_)
            | Self::Unavailable(_)
            | Self::Outline { .. } => false,
        }
    }
}

/// Sessions Atlas knows about, with bounded memory and stable identities.
#[derive(Debug, Clone, Default)]
pub struct WorldGraph {
    limits: GraphLimits,
    sessions: BTreeMap<SessionId, SessionNode>,
    children: BTreeMap<SessionId, BTreeSet<SessionId>>,
    catalog: CatalogProgress,
    protected: BTreeSet<SessionId>,
    plugin_nodes: BTreeMap<PluginNodeKey, PluginNode>,
    tick: u64,
    revision: u64,
    structure_revision: u64,
}

impl WorldGraph {
    /// An empty graph with the given limits.
    #[must_use]
    pub fn new(limits: GraphLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// The configured limits.
    #[must_use]
    pub const fn limits(&self) -> GraphLimits {
        self.limits
    }

    /// Incremented on every change; renderers compare it to skip relayout.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Incremented when anything a layout reads changes: the resident sessions, their
    /// summaries and parent links, spawn anchors, plugin nodes, and the activity states view
    /// filters read. Glances, probes, outlines and activity details that leave the states
    /// unchanged do not move it, so renderers lay out again only when the arrangement can
    /// change.
    #[must_use]
    pub const fn structure_revision(&self) -> u64 {
        self.structure_revision
    }

    /// Catalog discovery progress.
    #[must_use]
    pub const fn catalog(&self) -> &CatalogProgress {
        &self.catalog
    }

    /// Number of resident sessions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// Whether no sessions are resident.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// A resident session.
    #[must_use]
    pub fn session(&self, id: SessionId) -> Option<&SessionNode> {
        self.sessions.get(&id)
    }

    /// Every resident session, in ID order.
    pub fn sessions(&self) -> impl Iterator<Item = &SessionNode> {
        self.sessions.values()
    }

    /// Whether a node is resident (zones are always considered resident).
    #[must_use]
    pub fn contains(&self, node: &NodeId) -> bool {
        match node {
            NodeId::Session(id) => self.sessions.contains_key(id),
            NodeId::Zone(_) => true,
            NodeId::Plugin(key) => self.plugin_nodes.contains_key(key),
        }
    }

    /// A resident plugin node.
    #[must_use]
    pub fn plugin_node(&self, key: &PluginNodeKey) -> Option<&PluginNode> {
        self.plugin_nodes.get(key)
    }

    /// Every resident plugin node, in key order.
    pub fn plugin_nodes(&self) -> impl Iterator<Item = (&PluginNodeKey, &PluginNode)> {
        self.plugin_nodes.iter()
    }

    /// Plugin nodes nested directly inside `parent` (a session or a plugin node), in key
    /// order. Plugin nodes nest only inside sessions and nodes of their own plugin.
    #[must_use]
    pub fn plugin_children(&self, parent: &NodeId) -> Vec<PluginNodeKey> {
        self.plugin_nodes
            .iter()
            .filter(|(key, node)| match (&node.parent, parent) {
                (NodeParent::Session { session_id }, NodeId::Session(id)) => session_id == id,
                (NodeParent::Node { key: parent_key }, NodeId::Plugin(owner)) => {
                    owner.plugin == key.plugin && &owner.key == parent_key
                }
                _ => false,
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Replace every node contributed by `plugin`. The caller validates and bounds them.
    pub fn replace_plugin_nodes(&mut self, plugin: &str, nodes: Vec<PluginNode>) {
        let fresh: BTreeMap<PluginNodeKey, PluginNode> = nodes
            .into_iter()
            .map(|node| (node.node_key(plugin), node))
            .collect();
        let previous: Vec<(&PluginNodeKey, &PluginNode)> = self
            .plugin_nodes
            .iter()
            .filter(|(key, _)| key.plugin == plugin)
            .collect();
        if previous.len() == fresh.len() && previous.into_iter().eq(fresh.iter()) {
            return;
        }
        self.plugin_nodes.retain(|key, _| key.plugin != plugin);
        self.plugin_nodes.extend(fresh);
        self.revision += 1;
        self.structure_revision += 1;
    }

    /// Forget every node contributed by `plugin` (for example after it was disabled).
    pub fn remove_plugin(&mut self, plugin: &str) {
        let before = self.plugin_nodes.len();
        self.plugin_nodes.retain(|key, _| key.plugin != plugin);
        if self.plugin_nodes.len() != before {
            self.revision += 1;
            self.structure_revision += 1;
        }
    }

    /// Resident direct children of `parent`, ordered by spawn anchor, creation time and ID.
    #[must_use]
    pub fn children_of(&self, parent: SessionId) -> Vec<SessionId> {
        let mut children: Vec<&SessionNode> = self
            .children
            .get(&parent)
            .into_iter()
            .flatten()
            .filter_map(|id| self.sessions.get(id))
            .collect();
        children.sort_by_key(|node| {
            (
                node.spawn_anchor.unwrap_or(u64::MAX),
                node.summary.created_at_ms,
                node.id(),
            )
        });
        children.into_iter().map(SessionNode::id).collect()
    }

    /// Resident sessions whose parent is absent or not resident.
    #[must_use]
    pub fn roots(&self) -> Vec<SessionId> {
        self.sessions
            .values()
            .filter(|node| {
                node.summary
                    .parent_id
                    .is_none_or(|parent| !self.sessions.contains_key(&parent))
            })
            .map(SessionNode::id)
            .collect()
    }

    /// The best tier resident for `node`; zones and plugin nodes report catalog.
    #[must_use]
    pub fn cached_tier(&self, node: &NodeId) -> DataTier {
        node.session_id()
            .and_then(|id| self.sessions.get(&id))
            .map_or(DataTier::Catalog, SessionNode::cached_tier)
    }

    /// Mark sessions as recently used, which protects them from eviction longest.
    pub fn touch(&mut self, ids: impl IntoIterator<Item = SessionId>) {
        self.tick += 1;
        for id in ids {
            if let Some(node) = self.sessions.get_mut(&id) {
                node.last_touched = self.tick;
            }
        }
    }

    /// Replace the set of sessions that must never be evicted (for example visible, pinned or
    /// selected ones). Ancestors of protected sessions are protected too.
    pub fn set_protected(&mut self, ids: impl IntoIterator<Item = SessionId>) {
        self.protected = ids.into_iter().collect();
    }

    /// Apply one update, then evict toward the session limit, sparing protected sessions and
    /// parents of resident children. Returns evicted sessions.
    pub fn apply(&mut self, update: WorldUpdate) -> Vec<SessionId> {
        self.tick += 1;
        self.revision += 1;
        if update.is_structural() {
            self.structure_revision += 1;
        }
        match update {
            WorldUpdate::CatalogPage { page, first } => self.apply_catalog_page(*page, first),
            WorldUpdate::CatalogChanged {
                revision,
                changed,
                removed,
            } => {
                self.catalog.revision = self.catalog.revision.max(revision);
                for id in changed.into_iter().flatten() {
                    if let Some(node) = self.sessions.get_mut(&id) {
                        node.stale = true;
                    }
                }
                for id in removed {
                    self.remove(id);
                }
            }
            WorldUpdate::ChildPage {
                parent,
                first,
                page,
            } => self.apply_child_page(parent, first, page),
            WorldUpdate::ChildSpawned {
                parent,
                child,
                child_id,
                anchor,
            } => {
                if let Some(summary) = child {
                    self.upsert(*summary);
                }
                if let Some(node) = self.sessions.get_mut(&child_id) {
                    node.spawn_anchor = anchor.or(node.spawn_anchor);
                    self.children.entry(parent).or_default().insert(child_id);
                } else if let Some(parent) = self.sessions.get_mut(&parent) {
                    // The child's summary is not resident yet: re-read the first page.
                    parent.children.loaded = false;
                }
            }
            WorldUpdate::Known(summary) => self.upsert(*summary),
            WorldUpdate::Activity(page) => {
                let observed = page.observed_at_ms;
                for activity in std::iter::once(page.own).chain(page.descendants) {
                    let id = activity.session_id;
                    self.observe(id, |node| {
                        node.activity = Some(activity);
                        node.activity_observed_at_ms = Some(observed);
                    });
                }
            }
            WorldUpdate::Glances(glances) => {
                for glance in glances {
                    self.observe(glance.session_id, |node| {
                        node.glance = Some(glance);
                        node.issue = None;
                    });
                }
            }
            WorldUpdate::Unavailable(sessions) => {
                for (id, reason) in sessions {
                    if let Some(node) = self.sessions.get_mut(&id) {
                        node.issue = Some(reason);
                    }
                }
            }
            WorldUpdate::Probes(probes) => {
                for probe in probes {
                    if let Some(node) = self.sessions.get_mut(&probe.session_id) {
                        node.children.probe = Some(probe);
                    }
                }
            }
            WorldUpdate::Outline {
                session,
                page,
                read_at_ms,
            } => self.apply_outline(session, page, read_at_ms),
        }
        let evicted = self.evict();
        if !evicted.is_empty() {
            self.structure_revision += 1;
        }
        evicted
    }

    fn apply_outline(&mut self, session: SessionId, page: SessionMilestonePage, read_at_ms: u64) {
        let max = self.limits.max_outline_milestones;
        if let Some(node) = self.sessions.get_mut(&session) {
            let outline = node.outline.get_or_insert(SessionOutline {
                milestones: Vec::new(),
                next_after_sequence: None,
                caught_up: false,
                read_at_ms,
            });
            let last = outline.milestones.last().map(|entry| entry.event_sequence);
            outline.milestones.extend(
                page.milestones
                    .into_iter()
                    .filter(|entry| last.is_none_or(|last| entry.event_sequence > last)),
            );
            let excess = outline.milestones.len().saturating_sub(max);
            outline.milestones.drain(..excess);
            outline.caught_up = page.next_after_sequence.is_none();
            if let Some(next) = page.next_after_sequence {
                outline.next_after_sequence = Some(next);
            } else if let Some(last) = outline.milestones.last() {
                outline.next_after_sequence = Some(last.event_sequence);
            }
            outline.read_at_ms = read_at_ms;
        }
    }

    /// Change resident session `id` with `change`, moving the structure revision when its
    /// activity states (which view filters read) changed.
    fn observe(&mut self, id: SessionId, change: impl FnOnce(&mut SessionNode)) {
        if let Some(node) = self.sessions.get_mut(&id) {
            let before = node.states().to_vec();
            change(node);
            if node.states() != before.as_slice() {
                self.structure_revision += 1;
            }
        }
    }

    fn apply_catalog_page(&mut self, page: SessionCatalogPage, first: bool) {
        self.catalog.revision = self.catalog.revision.max(page.catalog_revision);
        self.catalog.status = page.catalog_status;
        // A refreshed first page does not move an existing continuation: later pages stay
        // loaded and the cursor stays where the listing reached.
        if !first || !self.catalog.loaded {
            self.catalog.next_cursor = page.next_cursor;
        }
        self.catalog.loaded = true;
        for summary in page.sessions {
            self.upsert(summary);
        }
    }

    fn apply_child_page(&mut self, parent: SessionId, first: bool, page: SessionChildPage) {
        let max_issues = self.limits.max_issues;
        for summary in page.children {
            let id = summary.id;
            self.upsert(summary);
            self.children.entry(parent).or_default().insert(id);
        }
        if let Some(node) = self.sessions.get_mut(&parent) {
            let listing = &mut node.children;
            if !first || !listing.loaded {
                listing.next_after = page.next_after;
            }
            listing.loaded = true;
            listing.complete = page.complete;
            listing.issues = page.issues.into_iter().take(max_issues).collect();
        }
    }

    fn upsert(&mut self, summary: SessionSummary) {
        let tick = self.tick;
        if let Some(parent) = summary.parent_id {
            self.children.entry(parent).or_default().insert(summary.id);
        }
        match self.sessions.get_mut(&summary.id) {
            Some(node) => {
                node.summary = summary;
                node.stale = false;
                node.last_touched = node.last_touched.max(tick);
            }
            None => {
                self.sessions
                    .insert(summary.id, SessionNode::new(summary, tick));
            }
        }
    }

    fn remove(&mut self, id: SessionId) {
        if let Some(node) = self.sessions.remove(&id)
            && let Some(parent) = node.summary.parent_id
            && let Some(siblings) = self.children.get_mut(&parent)
        {
            siblings.remove(&id);
        }
        self.children.remove(&id);
    }

    fn protected_closure(&self) -> BTreeSet<SessionId> {
        let mut protected = BTreeSet::new();
        for id in &self.protected {
            let mut current = Some(*id);
            while let Some(id) = current {
                if !protected.insert(id) {
                    break;
                }
                current = self
                    .sessions
                    .get(&id)
                    .and_then(|node| node.summary.parent_id);
            }
        }
        protected
    }

    fn evict(&mut self) -> Vec<SessionId> {
        let excess = self.sessions.len().saturating_sub(self.limits.max_sessions);
        if excess == 0 {
            return Vec::new();
        }
        let protected = self.protected_closure();
        let has_resident_children = |id: &SessionId| {
            self.children
                .get(id)
                .is_some_and(|children| children.iter().any(|c| self.sessions.contains_key(c)))
        };
        let mut candidates: Vec<(u64, SessionId)> = self
            .sessions
            .values()
            .filter(|node| !protected.contains(&node.id()) && !has_resident_children(&node.id()))
            .map(|node| (node.last_touched, node.id()))
            .collect();
        candidates.sort_unstable();
        let evicted: Vec<SessionId> = candidates
            .into_iter()
            .take(excess)
            .map(|(_, id)| id)
            .collect();
        for id in &evicted {
            let parent = self
                .sessions
                .get(id)
                .and_then(|node| node.summary.parent_id);
            self.remove(*id);
            // A parent that lost a resident child re-reads its listing when shown again.
            if let Some(parent) = parent.and_then(|parent| self.sessions.get_mut(&parent)) {
                parent.children.loaded = false;
            }
        }
        evicted
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use bcode_session_models::{SessionActivityCoverage, SessionTitleSource};

    use super::*;

    pub fn summary(id: SessionId, parent: Option<SessionId>, created: u64) -> SessionSummary {
        SessionSummary {
            parent_id: parent,
            id,
            name: Some(format!("session {created}")),
            explicit_name: None,
            derived_title: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            title_source: SessionTitleSource::default(),
            client_count: 0,
            created_at_ms: created,
            updated_at_ms: created,
            working_directory: "/repo".into(),
            import: None,
            execution: None,
            location: None,
            origin: None,
        }
    }

    pub fn catalog_page(sessions: Vec<SessionSummary>) -> Box<SessionCatalogPage> {
        Box::new(SessionCatalogPage {
            sessions,
            catalog_status: SessionCatalogStatus::Loaded,
            catalog_sources: Vec::new(),
            catalog_revision: 1,
            next_cursor: None,
            unclassified_origin_count: 0,
        })
    }

    fn ids(count: usize) -> Vec<SessionId> {
        let mut ids: Vec<SessionId> = (0..count).map(|_| SessionId::new()).collect();
        ids.sort();
        ids
    }

    #[test]
    fn children_arrive_lazily_and_order_by_spawn_anchor() {
        let [parent, a, b] = ids(3).try_into().unwrap();
        let mut graph = WorldGraph::new(GraphLimits::default());
        graph.apply(WorldUpdate::CatalogPage {
            page: catalog_page(vec![summary(parent, None, 1)]),
            first: true,
        });
        assert_eq!(graph.children_of(parent), Vec::<SessionId>::new());
        assert!(!graph.session(parent).unwrap().children.loaded);
        graph.apply(WorldUpdate::ChildPage {
            parent,
            first: true,
            page: SessionChildPage {
                children: vec![summary(a, Some(parent), 2), summary(b, Some(parent), 3)],
                next_after: Some(b),
                complete: true,
                issues: Vec::new(),
            },
        });
        assert_eq!(graph.children_of(parent), vec![a, b]);
        graph.apply(WorldUpdate::ChildSpawned {
            parent,
            child: None,
            child_id: b,
            anchor: Some(5),
        });
        graph.apply(WorldUpdate::ChildSpawned {
            parent,
            child: None,
            child_id: a,
            anchor: Some(9),
        });
        assert_eq!(graph.children_of(parent), vec![b, a]);
        let listing = &graph.session(parent).unwrap().children;
        assert!(listing.loaded);
        assert_eq!(listing.next_after, Some(b));
        assert_eq!(graph.roots(), vec![parent]);
    }

    #[test]
    fn unknown_spawned_child_requests_a_reread() {
        let [parent, child] = ids(2).try_into().unwrap();
        let mut graph = WorldGraph::new(GraphLimits::default());
        graph.apply(WorldUpdate::CatalogPage {
            page: catalog_page(vec![summary(parent, None, 1)]),
            first: true,
        });
        graph.apply(WorldUpdate::ChildPage {
            parent,
            first: true,
            page: SessionChildPage {
                children: Vec::new(),
                next_after: None,
                complete: true,
                issues: Vec::new(),
            },
        });
        graph.apply(WorldUpdate::ChildSpawned {
            parent,
            child: None,
            child_id: child,
            anchor: Some(3),
        });
        assert!(!graph.session(parent).unwrap().children.loaded);
    }

    #[test]
    fn eviction_is_bounded_lru_and_spares_protected_and_parents() {
        let all = ids(5);
        let mut graph = WorldGraph::new(GraphLimits {
            max_sessions: 4,
            ..GraphLimits::default()
        });
        graph.set_protected([all[0]]);
        let page = |sessions| WorldUpdate::CatalogPage {
            page: catalog_page(sessions),
            first: false,
        };
        graph.apply(page(vec![
            summary(all[0], None, 0),
            summary(all[1], None, 1),
        ]));
        graph.apply(page(vec![summary(all[2], Some(all[1]), 2)]));
        graph.apply(page(vec![summary(all[3], None, 3)]));
        graph.touch([all[2]]);
        let evicted = graph.apply(page(vec![summary(all[4], None, 4)]));
        assert_eq!(graph.len(), 4);
        // The oldest unprotected leaf goes; the protected session, the parent of a resident
        // child and the recently touched child stay.
        assert_eq!(evicted, vec![all[3]]);
    }

    #[test]
    fn activity_updates_resident_sessions_and_raises_cached_tier() {
        let [id] = ids(1).try_into().unwrap();
        let mut graph = WorldGraph::new(GraphLimits::default());
        graph.apply(WorldUpdate::CatalogPage {
            page: catalog_page(vec![summary(id, None, 1)]),
            first: true,
        });
        assert_eq!(graph.cached_tier(&NodeId::Session(id)), DataTier::Catalog);
        graph.apply(WorldUpdate::Activity(SessionActivityPage {
            own: SessionActivity {
                session_id: id,
                parent_id: None,
                states: vec![SessionActivityState::Running],
                evidence: None,
            },
            descendants: Vec::new(),
            next_after: None,
            coverage: SessionActivityCoverage::Complete,
            observed_at_ms: 10,
            issues: Vec::new(),
        }));
        assert_eq!(graph.cached_tier(&NodeId::Session(id)), DataTier::Activity);
        assert_eq!(
            graph.session(id).unwrap().states(),
            &[SessionActivityState::Running]
        );
    }

    #[test]
    fn only_layout_facts_move_the_structure_revision() {
        let [id] = ids(1).try_into().unwrap();
        let mut graph = WorldGraph::new(GraphLimits::default());
        graph.apply(WorldUpdate::CatalogPage {
            page: catalog_page(vec![summary(id, None, 1)]),
            first: true,
        });
        let activity = |states: Vec<SessionActivityState>, observed_at_ms| {
            WorldUpdate::Activity(SessionActivityPage {
                own: SessionActivity {
                    session_id: id,
                    parent_id: None,
                    states,
                    evidence: None,
                },
                descendants: Vec::new(),
                next_after: None,
                coverage: SessionActivityCoverage::Complete,
                observed_at_ms,
                issues: Vec::new(),
            })
        };
        let structure = graph.structure_revision();
        graph.apply(activity(vec![SessionActivityState::Running], 10));
        assert_eq!(graph.structure_revision(), structure + 1, "states changed");
        let revision = graph.revision();
        graph.apply(activity(vec![SessionActivityState::Running], 20));
        assert_eq!(graph.structure_revision(), structure + 1, "same states");
        assert!(graph.revision() > revision, "the data still changed");
        graph.apply(WorldUpdate::CatalogChanged {
            revision: 2,
            changed: Some(vec![id]),
            removed: Vec::new(),
        });
        assert_eq!(
            graph.structure_revision(),
            structure + 1,
            "only marked stale"
        );
        graph.apply(WorldUpdate::Known(Box::new(summary(id, None, 1))));
        assert_eq!(
            graph.structure_revision(),
            structure + 2,
            "summary replaced"
        );
    }
}
