//! The plugin contribution state machine: what to ask plugins next, and what they answered.
//!
//! Providers and their changes are pushed: [`AtlasPlugins::apply_notifications`] takes each
//! notification snapshot and marks exactly what must be read again. Nothing is re-read on a
//! timer; the only time-based behaviour is back-off after a failed call and a short settle
//! interval for scope-driven node re-reads.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use bcode_atlas_models::plugin::{
    AtlasContributions, DecorateRequest, GroupAssignment, GroupRequest, GrouperDeclaration,
    MAX_NODE_PAGE, MAX_SCOPE_ENTRIES, MAX_SUBJECTS, NodeKindDeclaration, NodeScope,
    PanelDecoration, PluginNode, SCOPE_CONTRIBUTIONS, SCOPE_DECORATIONS, SCOPE_GROUPS, SCOPE_NODES,
    SessionSubject, ViewPreset, normalize_segment, qualified_id, split_qualified_id,
};
use bcode_atlas_models::{GroupingStrategy, PluginNodeKey};
use bcode_plugin_models::notification::{
    PluginNotificationChange, PluginNotificationSnapshot, PluginNotificationStatus,
};
use bcode_session_models::{SessionId, SessionSummary};

use crate::graph::WorldGraph;
use crate::grouping::PluginGrouper;

use super::host::{self, AtlasPluginHost, PluginCallError};

/// Bounds and timing of plugin contribution work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginLimits {
    /// Nodes kept per plugin; further nodes are not kept, and those already read are counted
    /// as dropped.
    pub max_nodes_per_plugin: usize,
    /// Pages read per node refresh.
    pub max_pages: usize,
    /// Nodes requested per page, at most [`MAX_NODE_PAGE`].
    pub page_size: usize,
    /// Shortest interval between node re-reads caused by the plane's scope changing (its
    /// working directories or visible sessions), in milliseconds. Notifications are never
    /// delayed.
    pub scope_settle_ms: u64,
    /// Sessions per group or decorate request, at most [`MAX_SUBJECTS`].
    pub subject_batch: usize,
    /// First back-off after a failed call, in milliseconds; it doubles per consecutive failure
    /// up to [`Self::max_retry_after_ms`]. Also the wait before resubscribing to notifications.
    pub retry_after_ms: u64,
    /// Longest back-off after consecutive failures, in milliseconds.
    pub max_retry_after_ms: u64,
    /// Cached group assignments kept per grouper.
    ///
    /// Exceeding it clears that grouper's whole cache, so with more top-level sessions than
    /// this, sessions keep losing their groups and being asked for again.
    pub max_group_cache: usize,
    /// Sessions whose decorations are kept.
    pub max_decorated_sessions: usize,
}

impl Default for PluginLimits {
    fn default() -> Self {
        Self {
            max_nodes_per_plugin: 256,
            max_pages: 8,
            page_size: MAX_NODE_PAGE,
            scope_settle_ms: 1_000,
            subject_batch: 64,
            retry_after_ms: 1_000,
            max_retry_after_ms: 60_000,
            max_group_cache: 8_192,
            max_decorated_sessions: 1_024,
        }
    }
}

/// One call to make against a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginTask {
    /// Read a provider's contributions.
    Describe {
        /// Provider.
        plugin: String,
    },
    /// Read a provider's nodes, page by page.
    ReadNodes {
        /// Provider.
        plugin: String,
        /// Scope to list.
        scope: NodeScope,
    },
    /// Assign sessions to zones with a provider's grouper.
    Group {
        /// Provider.
        plugin: String,
        /// Plugin-local grouper ID.
        grouper: String,
        /// Sessions to assign.
        subjects: Vec<SessionSubject>,
    },
    /// Read a provider's panel decorations.
    Decorate {
        /// Provider.
        plugin: String,
        /// Sessions to decorate.
        subjects: Vec<SessionSubject>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TaskKey {
    Describe(String),
    Nodes(String),
    Group(String, String),
    Decorate(String),
}

impl PluginTask {
    fn key(&self) -> TaskKey {
        match self {
            Self::Describe { plugin } => TaskKey::Describe(plugin.clone()),
            Self::ReadNodes { plugin, .. } => TaskKey::Nodes(plugin.clone()),
            Self::Group {
                plugin, grouper, ..
            } => TaskKey::Group(plugin.clone(), grouper.clone()),
            Self::Decorate { plugin, .. } => TaskKey::Decorate(plugin.clone()),
        }
    }

    /// The provider this task calls.
    #[must_use]
    pub fn plugin(&self) -> &str {
        match self {
            Self::Describe { plugin }
            | Self::ReadNodes { plugin, .. }
            | Self::Group { plugin, .. }
            | Self::Decorate { plugin, .. } => plugin,
        }
    }
}

/// Nodes read in one refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSet {
    /// Nodes as sent, across pages.
    pub nodes: Vec<PluginNode>,
    /// The revision the pages were read at, or `None` when pages disagreed.
    pub revision: Option<u64>,
    /// Whether more pages remained when reading stopped.
    pub truncated: bool,
}

/// What a successful task returned.
#[derive(Debug, Clone, PartialEq)]
pub enum PluginOutcome {
    /// A provider's validated contributions.
    Described(Box<AtlasContributions>),
    /// A provider's nodes.
    Nodes(NodeSet),
    /// Group assignments.
    Grouped(Vec<GroupAssignment>),
    /// Panel decorations.
    Decorated(Vec<PanelDecoration>),
}

/// A finished task.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginCompletion {
    /// The task that ran.
    pub task: PluginTask,
    /// Its outcome.
    pub result: Result<PluginOutcome, PluginCallError>,
}

/// Run one task against `host`. Node refreshes read at most [`PluginLimits::max_pages`] pages
/// (at least one) and stop after the page that reaches
/// [`PluginLimits::max_nodes_per_plugin`] nodes.
pub async fn run_task<H: AtlasPluginHost>(
    host: &H,
    task: PluginTask,
    limits: PluginLimits,
) -> PluginCompletion {
    let result = match &task {
        PluginTask::Describe { plugin } => host::describe(host, plugin)
            .await
            .map(|described| PluginOutcome::Described(Box::new(described))),
        PluginTask::ReadNodes { plugin, scope } => read_nodes(host, plugin, scope, limits)
            .await
            .map(PluginOutcome::Nodes),
        PluginTask::Group {
            plugin,
            grouper,
            subjects,
        } => host::group(
            host,
            plugin,
            GroupRequest {
                grouper: grouper.clone(),
                subjects: subjects.clone(),
            },
        )
        .await
        .map(|response| PluginOutcome::Grouped(response.assignments)),
        PluginTask::Decorate { plugin, subjects } => host::decorate(
            host,
            plugin,
            DecorateRequest {
                subjects: subjects.clone(),
            },
        )
        .await
        .map(|response| PluginOutcome::Decorated(response.decorations)),
    };
    PluginCompletion { task, result }
}

async fn read_nodes<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
    scope: &NodeScope,
    limits: PluginLimits,
) -> Result<NodeSet, PluginCallError> {
    let page_size = limits.page_size.clamp(1, MAX_NODE_PAGE);
    let mut nodes = Vec::new();
    let mut cursor = None;
    let mut revision = None;
    let mut consistent = true;
    for _ in 0..limits.max_pages.max(1) {
        let mut page = host::list_nodes(
            host,
            plugin,
            scope.clone(),
            cursor.take(),
            u32::try_from(page_size).unwrap_or(u32::MAX),
        )
        .await?;
        page.nodes.truncate(page_size);
        consistent &= revision.is_none_or(|revision| revision == page.revision);
        revision = Some(page.revision);
        nodes.extend(page.nodes);
        cursor = page.next_cursor;
        if cursor.is_none() || nodes.len() >= limits.max_nodes_per_plugin {
            break;
        }
    }
    Ok(NodeSet {
        nodes,
        revision: revision.filter(|_| consistent),
        truncated: cursor.is_some(),
    })
}

/// What the plane currently shows, for scoping plugin work.
#[derive(Debug, Clone, Copy)]
pub struct PluginTaskInput<'a> {
    /// The world graph.
    pub graph: &'a WorldGraph,
    /// The active view's grouping levels.
    pub grouping: &'a [GroupingStrategy],
    /// Sessions drawn at [`bcode_atlas_models::DetailBand::Label`] or above, nearest first.
    pub visible: &'a [SessionId],
}

/// One provider's state.
#[derive(Debug, Clone, Default)]
struct Provider {
    contributions: Option<AtlasContributions>,
    /// The description must be read again; the current one stays in effect until then.
    describe_due: bool,
    nodes_loaded: bool,
    scope: Option<NodeScope>,
    read_at_ms: Option<u64>,
    /// `(stream, sequence)` of the last applied notification entry.
    applied: Option<(u64, u64)>,
    status: Option<PluginNotificationStatus>,
    retry_at_ms: u64,
    failures: u32,
    issue: Option<String>,
    dropped_nodes: usize,
}

/// A provider's status, for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProviderStatus<'a> {
    /// Its contributions, once described.
    pub contributions: Option<&'a AtlasContributions>,
    /// The state of its notification stream, as last pushed.
    ///
    /// [`PluginNotificationStatus::Starting`] is not recorded; the earlier state stays.
    pub stream: Option<&'a PluginNotificationStatus>,
    /// The last failure, cleared by the next successful description or node read.
    pub issue: Option<&'a str>,
    /// Nodes dropped from the last refresh for being invalid, duplicated or over the limit.
    pub dropped_nodes: usize,
}

/// Every enabled plugin's Atlas contributions, and the work to keep them current.
///
/// A synchronous state machine in the style of [`crate::coordinator::Coordinator`]:
/// [`Self::apply_notifications`] takes the pushed provider list and changes,
/// [`Self::tasks`] says which calls to make (at most one in flight per provider and kind, and
/// per grouper for grouping),
/// [`run_task`] makes one, and [`Self::complete`] applies the answer, writing plugin nodes
/// into the [`WorldGraph`]. A plugin that is no longer listed loses every node, zone
/// assignment and decoration it contributed.
///
/// After [`Self::notifications_lost`] (the subscription ended, or its connection was lost) the
/// current contributions stay in place, and the next snapshot resynchronizes every provider
/// with a single read of each.
#[derive(Debug, Clone, Default)]
pub struct AtlasPlugins {
    limits: PluginLimits,
    providers: BTreeMap<String, Provider>,
    resync: bool,
    subscribed: bool,
    in_flight: BTreeSet<TaskKey>,
    groups: BTreeMap<String, BTreeMap<SessionId, Option<String>>>,
    decorations: BTreeMap<SessionId, BTreeMap<String, PanelDecoration>>,
    /// When each `(plugin, session)` decoration was read; reads are repeated only after a
    /// notification invalidates them, and the oldest are evicted beyond the bound.
    decorated_at: BTreeMap<(String, SessionId), u64>,
    revision: u64,
    roots: RootsMemo,
}

/// Root sessions and their working directories, derived once per graph structure revision so
/// planning a frame never scans the whole graph.
#[derive(Debug, Clone, Default)]
struct RootsMemo {
    /// The graph structure revision these were derived at.
    revision: Option<u64>,
    /// Root sessions in ID order.
    roots: Vec<SessionId>,
    /// The most recently updated roots' distinct working directories, newest first.
    directories: Vec<PathBuf>,
    /// Graph scans so far.
    scans: u64,
    /// Per grouper, the cache size at which every root was found grouped (at `revision`).
    grouped: BTreeMap<String, usize>,
}

impl AtlasPlugins {
    /// Empty state with `limits`.
    #[must_use]
    pub fn new(limits: PluginLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// The configured limits.
    #[must_use]
    pub const fn limits(&self) -> PluginLimits {
        self.limits
    }

    /// Incremented whenever groupings, decorations or provider descriptions change, so a
    /// renderer knows to relayout or repaint. Node changes also bump the graph's revision.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether a notification snapshot was applied since the subscription last ended.
    #[must_use]
    pub const fn is_subscribed(&self) -> bool {
        self.subscribed
    }

    /// Known providers, in ID order.
    pub fn providers(&self) -> impl Iterator<Item = (&str, ProviderStatus<'_>)> {
        self.providers.iter().map(|(plugin, provider)| {
            (
                plugin.as_str(),
                ProviderStatus {
                    contributions: provider.contributions.as_ref(),
                    stream: provider.status.as_ref(),
                    issue: provider.issue.as_deref(),
                    dropped_nodes: provider.dropped_nodes,
                },
            )
        })
    }

    /// A provider's contributions, once described.
    #[must_use]
    pub fn contributions(&self, plugin: &str) -> Option<&AtlasContributions> {
        self.providers.get(plugin)?.contributions.as_ref()
    }

    /// The declaration of a plugin node's kind.
    #[must_use]
    pub fn node_kind(&self, key: &PluginNodeKey, kind: &str) -> Option<&NodeKindDeclaration> {
        self.contributions(&key.plugin)?.node_kind(kind)
    }

    /// Every grouper, keyed by the qualified ID a view selects with
    /// [`GroupingStrategy::Plugin`].
    #[must_use]
    pub fn groupers(&self) -> Vec<(String, &GrouperDeclaration)> {
        self.described()
            .flat_map(|(plugin, contributions)| {
                contributions
                    .groupers
                    .iter()
                    .map(move |grouper| (qualified_id(plugin, &grouper.id), grouper))
            })
            .collect()
    }

    /// Every view preset, keyed by its qualified ID.
    #[must_use]
    pub fn view_presets(&self) -> Vec<(String, &ViewPreset)> {
        self.described()
            .flat_map(|(plugin, contributions)| {
                contributions
                    .view_presets
                    .iter()
                    .map(move |preset| (qualified_id(plugin, &preset.id), preset))
            })
            .collect()
    }

    /// Decorations of `session`'s panel, by contributing plugin.
    #[must_use]
    pub fn decorations(&self, session: SessionId) -> Vec<(&str, &PanelDecoration)> {
        self.decorations
            .get(&session)
            .into_iter()
            .flatten()
            .map(|(plugin, decoration)| (plugin.as_str(), decoration))
            .collect()
    }

    fn described(&self) -> impl Iterator<Item = (&str, &AtlasContributions)> {
        self.providers.iter().filter_map(|(plugin, provider)| {
            Some((plugin.as_str(), provider.contributions.as_ref()?))
        })
    }

    /// Apply one pushed notification snapshot: add newly listed providers, remove unlisted
    /// ones with everything they contributed, and mark exactly what changed for re-reading.
    ///
    /// A provider whose stream is still starting is left alone until it confirms the stream
    /// (or reports that it cannot push), so its data is read once rather than twice.
    pub fn apply_notifications(
        &mut self,
        snapshot: &PluginNotificationSnapshot,
        graph: &mut WorldGraph,
    ) {
        let resync = std::mem::take(&mut self.resync);
        self.subscribed = true;
        let listed: BTreeSet<&str> = snapshot
            .providers
            .iter()
            .map(|provider| provider.plugin_id.as_str())
            .collect();
        let gone: Vec<String> = self
            .providers
            .keys()
            .filter(|plugin| !listed.contains(plugin.as_str()))
            .cloned()
            .collect();
        for plugin in gone {
            self.remove_provider(&plugin, graph);
        }
        for entry in &snapshot.providers {
            if entry.status == PluginNotificationStatus::Starting {
                continue;
            }
            let provider = self.providers.entry(entry.plugin_id.clone()).or_default();
            if provider.status.as_ref() != Some(&entry.status) {
                provider.status = Some(entry.status.clone());
            }
            let applied = if resync { None } else { provider.applied };
            provider.applied = Some((entry.stream, entry.sequence));
            match entry.change_since(applied) {
                PluginNotificationChange::None => {}
                PluginNotificationChange::Everything => {
                    self.invalidate(&entry.plugin_id, None);
                }
                PluginNotificationChange::Scopes(scopes) => {
                    self.invalidate(&entry.plugin_id, Some(&scopes));
                }
            }
        }
    }

    /// The notification subscription ended (a gap, or a lost connection). Contributions stay
    /// as they are; the next applied snapshot re-reads every provider once.
    pub const fn notifications_lost(&mut self) {
        self.resync = true;
        self.subscribed = false;
    }

    /// Mark `scopes` of `plugin` (everything for `None`) to be read again.
    fn invalidate(&mut self, plugin: &str, scopes: Option<&[String]>) {
        let known = [
            SCOPE_CONTRIBUTIONS,
            SCOPE_NODES,
            SCOPE_GROUPS,
            SCOPE_DECORATIONS,
        ];
        let everything = scopes.is_none_or(|scopes| {
            scopes
                .iter()
                .any(|scope| scope == SCOPE_CONTRIBUTIONS || !known.contains(&scope.as_str()))
        });
        let has = |wanted: &str| {
            everything || scopes.is_some_and(|scopes| scopes.iter().any(|scope| scope == wanted))
        };
        let Some(provider) = self.providers.get_mut(plugin) else {
            return;
        };
        if everything {
            provider.describe_due = true;
            // A changed provider deserves a prompt retry of anything that failed before.
            provider.retry_at_ms = 0;
        }
        if has(SCOPE_NODES) {
            provider.nodes_loaded = false;
        }
        if has(SCOPE_GROUPS) {
            self.groups.retain(|qualified, _| {
                split_qualified_id(qualified).is_none_or(|(owner, _)| owner != plugin)
            });
            self.roots.grouped.clear();
            self.revision += 1;
        }
        if has(SCOPE_DECORATIONS) {
            // Shown decorations stay until their re-read replaces them.
            self.decorated_at.retain(|(owner, _), _| owner != plugin);
        }
    }

    fn start(&mut self, tasks: &mut Vec<PluginTask>, task: PluginTask) {
        if self.in_flight.insert(task.key()) {
            tasks.push(task);
        }
    }

    /// The calls to make now. Each returned task is in flight until its completion is passed
    /// to [`Self::complete`].
    pub fn tasks(&mut self, now_ms: u64, input: &PluginTaskInput<'_>) -> Vec<PluginTask> {
        let mut tasks = Vec::new();
        let limits = self.limits;
        self.refresh_roots(input.graph);
        let scope = node_scope(&self.roots.directories, input);
        let plugins: Vec<String> = self.providers.keys().cloned().collect();
        for plugin in plugins {
            let provider = &self.providers[&plugin];
            if now_ms < provider.retry_at_ms {
                continue;
            }
            let Some(contributions) = provider
                .contributions
                .as_ref()
                .filter(|_| !provider.describe_due)
            else {
                self.start(&mut tasks, PluginTask::Describe { plugin });
                continue;
            };
            let decorations = contributions.decorations;
            let groupers: Vec<String> = contributions
                .groupers
                .iter()
                .map(|grouper| grouper.id.clone())
                .collect();
            if !contributions.node_kinds.is_empty() {
                let settled = provider
                    .read_at_ms
                    .is_none_or(|at| now_ms >= at.saturating_add(limits.scope_settle_ms));
                let scope_changed = provider.scope.as_ref() != Some(&scope);
                if !provider.nodes_loaded || (scope_changed && settled) {
                    self.start(
                        &mut tasks,
                        PluginTask::ReadNodes {
                            plugin: plugin.clone(),
                            scope: scope.clone(),
                        },
                    );
                }
            }
            for grouper in groupers {
                let qualified = qualified_id(&plugin, &grouper);
                if !input
                    .grouping
                    .iter()
                    .any(|strategy| strategy == &GroupingStrategy::Plugin(qualified.clone()))
                {
                    continue;
                }
                let subjects = self.group_subjects(&qualified, input);
                if subjects.is_empty() {
                    let cached = self.groups.get(&qualified).map_or(0, BTreeMap::len);
                    self.roots.grouped.insert(qualified, cached);
                }
                if !subjects.is_empty() {
                    self.start(
                        &mut tasks,
                        PluginTask::Group {
                            plugin: plugin.clone(),
                            grouper,
                            subjects,
                        },
                    );
                }
            }
            if decorations {
                let subjects = self.decoration_subjects(&plugin, input);
                if !subjects.is_empty() {
                    self.start(&mut tasks, PluginTask::Decorate { plugin, subjects });
                }
            }
        }
        tasks
    }

    /// Whole-graph scans made to plan tasks (at most one per graph structure revision).
    #[must_use]
    pub const fn graph_scans(&self) -> u64 {
        self.roots.scans
    }

    fn refresh_roots(&mut self, graph: &WorldGraph) {
        let revision = graph.structure_revision();
        if self.roots.revision == Some(revision) {
            return;
        }
        let roots = graph.roots();
        let mut recent: Vec<(u64, &PathBuf)> = roots
            .iter()
            .filter_map(|id| graph.session(*id))
            .map(|node| (node.summary.updated_at_ms, &node.summary.working_directory))
            .collect();
        recent.sort_unstable_by(|left, right| right.cmp(left));
        let mut directories = Vec::new();
        let mut seen = BTreeSet::new();
        for (_, directory) in recent {
            if directories.len() == MAX_SCOPE_ENTRIES {
                break;
            }
            if seen.insert(directory) {
                directories.push(directory.clone());
            }
        }
        self.roots.revision = Some(revision);
        self.roots.roots = roots;
        self.roots.directories = directories;
        self.roots.grouped.clear();
        self.roots.scans += 1;
    }

    fn group_subjects(&self, qualified: &str, input: &PluginTaskInput<'_>) -> Vec<SessionSubject> {
        let cached = self.groups.get(qualified);
        let batch = self.limits.subject_batch.clamp(1, MAX_SUBJECTS);
        let roots = &self.roots.roots;
        // Every root was grouped at this structure revision and nothing left the cache since:
        // only visible sessions can need a group, and they are roots already grouped.
        if self.roots.grouped.get(qualified).copied() == Some(cached.map_or(0, BTreeMap::len)) {
            return Vec::new();
        }
        let mut seen = BTreeSet::new();
        input
            .visible
            .iter()
            .copied()
            .filter(|id| roots.binary_search(id).is_ok())
            .chain(roots.iter().copied())
            .filter(|id| seen.insert(*id))
            .filter(|id| cached.is_none_or(|cached| !cached.contains_key(id)))
            .filter_map(|id| input.graph.session(id).map(|node| subject(&node.summary)))
            .take(batch)
            .collect()
    }

    fn decoration_subjects(
        &self,
        plugin: &str,
        input: &PluginTaskInput<'_>,
    ) -> Vec<SessionSubject> {
        let batch = self
            .limits
            .subject_batch
            .clamp(1, MAX_SUBJECTS)
            .min(self.limits.max_decorated_sessions.max(1));
        let mut seen = BTreeSet::new();
        input
            .visible
            .iter()
            .filter(|id| seen.insert(**id))
            .filter(|id| !self.decorated_at.contains_key(&(plugin.to_owned(), **id)))
            .filter_map(|id| input.graph.session(*id).map(|node| subject(&node.summary)))
            .take(batch)
            .collect()
    }

    /// Apply a finished task. Node results are validated against the provider's description,
    /// bounded, and written into `graph`. A task no longer in flight (its provider was removed
    /// meanwhile) is ignored, also when the provider is listed again.
    pub fn complete(&mut self, completion: PluginCompletion, now_ms: u64, graph: &mut WorldGraph) {
        let PluginCompletion { task, result } = completion;
        if !self.in_flight.remove(&task.key()) {
            return;
        }
        let result = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.fail(&task, &error, now_ms);
                return;
            }
        };
        if let Some(provider) = self.providers.get_mut(task.plugin()) {
            provider.failures = 0;
        }
        match (task, result) {
            (PluginTask::Describe { plugin }, PluginOutcome::Described(contributions)) => {
                self.describe(&plugin, *contributions, graph);
            }
            (PluginTask::ReadNodes { plugin, scope }, PluginOutcome::Nodes(set)) => {
                self.apply_nodes(&plugin, scope, set, now_ms, graph);
            }
            (
                PluginTask::Group {
                    plugin,
                    grouper,
                    subjects,
                },
                PluginOutcome::Grouped(assignments),
            ) => {
                self.apply_groups(&qualified_id(&plugin, &grouper), &subjects, assignments);
            }
            (PluginTask::Decorate { plugin, subjects }, PluginOutcome::Decorated(decorations)) => {
                self.apply_decorations(&plugin, &subjects, decorations, now_ms);
            }
            (task, _) => {
                let error = PluginCallError::Malformed("outcome does not match its task".into());
                self.fail(&task, &error, now_ms);
            }
        }
    }

    fn fail(&mut self, task: &PluginTask, error: &PluginCallError, now_ms: u64) {
        let limits = self.limits;
        if let Some(provider) = self.providers.get_mut(task.plugin()) {
            let backoff = limits
                .retry_after_ms
                .saturating_mul(1 << provider.failures.min(16))
                .min(limits.max_retry_after_ms.max(limits.retry_after_ms));
            provider.failures = provider.failures.saturating_add(1);
            provider.retry_at_ms = now_ms.saturating_add(backoff);
            provider.issue = Some(error.to_string());
        }
    }

    fn describe(
        &mut self,
        plugin: &str,
        contributions: AtlasContributions,
        graph: &mut WorldGraph,
    ) {
        let Some(provider) = self.providers.get_mut(plugin) else {
            return;
        };
        if contributions.node_kinds.is_empty() {
            graph.remove_plugin(plugin);
        }
        provider.contributions = Some(contributions);
        provider.describe_due = false;
        provider.nodes_loaded = false;
        provider.issue = None;
        // A new description invalidates everything read under the previous one.
        self.groups.retain(|qualified, _| {
            split_qualified_id(qualified).is_none_or(|(owner, _)| owner != plugin)
        });
        self.decorated_at.retain(|(owner, _), _| owner != plugin);
        if !self
            .contributions(plugin)
            .is_some_and(|described| described.decorations)
        {
            for decorations in self.decorations.values_mut() {
                decorations.remove(plugin);
            }
            self.decorations
                .retain(|_, decorations| !decorations.is_empty());
        }
        self.revision += 1;
    }

    fn apply_nodes(
        &mut self,
        plugin: &str,
        scope: NodeScope,
        set: NodeSet,
        now_ms: u64,
        graph: &mut WorldGraph,
    ) {
        let Some(provider) = self.providers.get_mut(plugin) else {
            return;
        };
        let Some(contributions) = &provider.contributions else {
            return;
        };
        let mut keys = BTreeSet::new();
        let mut accepted = Vec::new();
        let mut dropped = 0;
        for mut node in set.nodes {
            node.normalize();
            if accepted.len() < self.limits.max_nodes_per_plugin
                && node.validate(contributions).is_ok()
                && keys.insert(node.key.clone())
            {
                accepted.push(node);
            } else {
                dropped += 1;
            }
        }
        graph.replace_plugin_nodes(plugin, accepted);
        // Pages read at different revisions raced a change; that change's notification
        // triggers the next read.
        provider.nodes_loaded = true;
        provider.scope = Some(scope);
        provider.read_at_ms = Some(now_ms);
        provider.dropped_nodes = dropped;
        provider.issue = None;
    }

    fn apply_groups(
        &mut self,
        qualified: &str,
        subjects: &[SessionSubject],
        assignments: Vec<GroupAssignment>,
    ) {
        let assigned: BTreeMap<SessionId, Option<String>> = assignments
            .into_iter()
            .map(|assignment| {
                (
                    assignment.session_id,
                    normalize_segment(assignment.segment.as_deref()),
                )
            })
            .collect();
        let max = self.limits.max_group_cache;
        let cache = self.groups.entry(qualified.to_owned()).or_default();
        if cache.len().saturating_add(subjects.len()) > max {
            cache.clear();
        }
        let mut changed = false;
        for subject in subjects {
            let segment = assigned.get(&subject.session_id).cloned().flatten();
            changed |= cache.insert(subject.session_id, segment.clone()) != Some(segment);
        }
        if changed {
            self.revision += 1;
        }
    }

    fn apply_decorations(
        &mut self,
        plugin: &str,
        subjects: &[SessionSubject],
        decorations: Vec<PanelDecoration>,
        now_ms: u64,
    ) {
        let requested: BTreeSet<SessionId> =
            subjects.iter().map(|subject| subject.session_id).collect();
        let mut received: BTreeMap<SessionId, PanelDecoration> = BTreeMap::new();
        for mut decoration in decorations {
            decoration.normalize();
            if requested.contains(&decoration.session_id) && !decoration.is_empty() {
                received.entry(decoration.session_id).or_insert(decoration);
            }
        }
        let mut changed = false;
        for session in requested {
            self.decorated_at
                .insert((plugin.to_owned(), session), now_ms);
            let entry = self.decorations.entry(session).or_default();
            let previous = match received.remove(&session) {
                Some(decoration) => {
                    let same = entry.get(plugin) == Some(&decoration);
                    entry.insert(plugin.to_owned(), decoration);
                    same
                }
                None => entry.remove(plugin).is_none(),
            };
            changed |= !previous;
            if entry.is_empty() {
                self.decorations.remove(&session);
            }
        }
        self.bound_decorations();
        if changed {
            self.revision += 1;
        }
    }

    fn bound_decorations(&mut self) {
        let max = self.limits.max_decorated_sessions;
        let sessions: BTreeSet<SessionId> = self
            .decorated_at
            .keys()
            .map(|(_, session)| *session)
            .collect();
        let excess = sessions.len().saturating_sub(max);
        if excess == 0 {
            return;
        }
        let mut latest: BTreeMap<SessionId, u64> = BTreeMap::new();
        for ((_, session), at) in &self.decorated_at {
            let entry = latest.entry(*session).or_insert(*at);
            *entry = (*entry).max(*at);
        }
        let mut by_age: Vec<(u64, SessionId)> = latest
            .into_iter()
            .map(|(session, at)| (at, session))
            .collect();
        by_age.sort_unstable();
        let evicted: BTreeSet<SessionId> =
            by_age.into_iter().take(excess).map(|(_, id)| id).collect();
        self.decorated_at
            .retain(|(_, session), _| !evicted.contains(session));
        self.decorations
            .retain(|session, _| !evicted.contains(session));
    }

    /// Forget everything `plugin` contributed: its nodes in `graph`, its zone assignments and
    /// its decorations.
    pub fn remove_provider(&mut self, plugin: &str, graph: &mut WorldGraph) {
        self.providers.remove(plugin);
        graph.remove_plugin(plugin);
        self.groups.retain(|qualified, _| {
            split_qualified_id(qualified).is_none_or(|(owner, _)| owner != plugin)
        });
        for decorations in self.decorations.values_mut() {
            decorations.remove(plugin);
        }
        self.decorations
            .retain(|_, decorations| !decorations.is_empty());
        self.decorated_at.retain(|(owner, _), _| owner != plugin);
        self.in_flight.retain(|key| match key {
            TaskKey::Describe(owner)
            | TaskKey::Nodes(owner)
            | TaskKey::Group(owner, _)
            | TaskKey::Decorate(owner) => owner != plugin,
        });
        self.revision += 1;
    }
}

impl PluginGrouper for AtlasPlugins {
    fn segment(&self, strategy: &str, summary: &SessionSummary) -> Option<String> {
        self.groups.get(strategy)?.get(&summary.id)?.clone()
    }
}

fn subject(summary: &SessionSummary) -> SessionSubject {
    SessionSubject {
        session_id: summary.id,
        working_directory: summary.working_directory.clone(),
        parent_id: summary.parent_id,
        created_at_ms: summary.created_at_ms,
    }
}

/// The scope plugins list nodes for: the most recently updated working directories of
/// top-level sessions and the visible sessions, each bounded.
fn node_scope(directories: &[PathBuf], input: &PluginTaskInput<'_>) -> NodeScope {
    let mut scope = NodeScope {
        working_directories: directories.to_vec(),
        sessions: input
            .visible
            .iter()
            .copied()
            .take(MAX_SCOPE_ENTRIES)
            .collect(),
    };
    scope.normalize();
    scope
}
