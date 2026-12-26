//! Plugin nodes, groupers, decorations and presets driven through the fake plugin host into
//! the graph, layout and planner.

use bcode_atlas::graph::{GraphLimits, WorldGraph};
use bcode_atlas::layout::{LayoutConfig, LayoutEngine, LayoutInput, NoMeasuredSlots};
use bcode_atlas::planner::{
    CameraVelocity, CameraView, PlanNode, PlannerInput, ResidencyBudgets, plan,
};
use bcode_atlas::plugins::{
    AtlasPluginHost as _, AtlasPlugins, FakePluginHost, FakeProvider, PluginLimits,
    PluginNotifications, PluginTask, PluginTaskInput, run_task,
};
use bcode_atlas_models::plugin::{
    AtlasBadge, AtlasContributions, GrouperDeclaration, NodeKindDeclaration, NodeParent,
    NodePresentation, PanelDecoration, PluginNode, ViewPreset, qualified_id,
};
use bcode_atlas_models::{
    BandThresholds, DataTier, DetailBand, FrameId, GroupingStrategy, NamedView, NodeId,
    PluginNodeKey, Rect, ViewSettings, ZoneKey,
};
use bcode_plugin_models::notification::{
    PluginNotificationProvider, PluginNotificationSnapshot, PluginNotificationStatus,
};
use bcode_session_models::{
    SessionCatalogPage, SessionCatalogStatus, SessionId, SessionSummary, SessionTitleSource,
};
use futures::executor::block_on;
use futures::{FutureExt as _, StreamExt as _};

const PLUGIN: &str = "test.worktree";

fn id(n: u128) -> SessionId {
    format!("{n:032x}").parse().unwrap()
}

fn summary(n: u128, directory: &str) -> SessionSummary {
    let created = u64::try_from(n).unwrap() * 1_000;
    SessionSummary {
        parent_id: None,
        id: id(n),
        name: Some(format!("session {n}")),
        explicit_name: None,
        derived_title: None,
        automatic_title: None,
        automatic_title_source_sequence: None,
        title_source: SessionTitleSource::default(),
        client_count: 0,
        created_at_ms: created,
        updated_at_ms: created,
        working_directory: directory.into(),
        import: None,
        execution: None,
        location: None,
        origin: None,
    }
}

fn graph_with(sessions: Vec<SessionSummary>) -> WorldGraph {
    let mut graph = WorldGraph::new(GraphLimits::default());
    graph.apply(bcode_atlas::graph::WorldUpdate::CatalogPage {
        page: Box::new(SessionCatalogPage {
            sessions,
            catalog_status: SessionCatalogStatus::Loaded,
            catalog_sources: Vec::new(),
            catalog_revision: 1,
            next_cursor: None,
            unclassified_origin_count: 0,
        }),
        first: true,
    });
    graph
}

fn contributions() -> AtlasContributions {
    AtlasContributions {
        node_kinds: vec![NodeKindDeclaration {
            kind: "worktree".into(),
            label: "Worktree".into(),
            description: None,
            visual: None,
        }],
        groupers: vec![GrouperDeclaration {
            id: "branch".into(),
            label: "Branch".into(),
            description: None,
        }],
        view_presets: vec![ViewPreset {
            id: "worktrees".into(),
            label: "Worktrees".into(),
            description: None,
            settings: ViewSettings::default(),
        }],
        decorations: true,
    }
}

fn node(key: &str, parent: NodeParent) -> PluginNode {
    PluginNode {
        key: key.into(),
        kind: "worktree".into(),
        parent,
        presentation: NodePresentation::titled(key),
        activation: None,
        visual: None,
    }
}

fn inside(outer: Rect, inner: Rect) -> bool {
    outer.union(inner) == outer
}

fn plugin_key(key: &str) -> PluginNodeKey {
    PluginNodeKey {
        plugin: PLUGIN.into(),
        key: key.into(),
    }
}

struct Harness {
    host: FakePluginHost,
    notifications: Option<PluginNotifications>,
    plugins: AtlasPlugins,
    graph: WorldGraph,
    view: NamedView,
    now_ms: u64,
}

impl Harness {
    fn new(provider: FakeProvider, sessions: Vec<SessionSummary>, limits: PluginLimits) -> Self {
        let host = FakePluginHost::new();
        host.enable(PLUGIN, provider);
        let notifications = Some(block_on(host.subscribe()).unwrap());
        Self {
            host,
            notifications,
            plugins: AtlasPlugins::new(limits),
            graph: graph_with(sessions),
            view: NamedView::new("test"),
            now_ms: 1_000,
        }
    }

    /// Apply every pushed snapshot; a stream that ended reports the gap and is dropped.
    fn sync(&mut self) {
        while let Some(stream) = self.notifications.as_mut() {
            match stream.next().now_or_never() {
                Some(Some(snapshot)) => {
                    self.plugins.apply_notifications(&snapshot, &mut self.graph)
                }
                Some(None) => {
                    self.notifications = None;
                    self.plugins.notifications_lost();
                }
                None => return,
            }
        }
    }

    fn resubscribe(&mut self) {
        self.notifications = Some(block_on(self.host.subscribe()).unwrap());
    }

    /// Apply pushed snapshots, then run tasks until none remain; returns every task that ran.
    fn settle(&mut self) -> Vec<PluginTask> {
        self.sync();
        let mut ran = Vec::new();
        let visible: Vec<SessionId> = self.graph.sessions().map(|node| node.id()).collect();
        for _ in 0..16 {
            let tasks = self.plugins.tasks(
                self.now_ms,
                &PluginTaskInput {
                    graph: &self.graph,
                    grouping: &self.view.settings.grouping,
                    visible: &visible,
                },
            );
            if tasks.is_empty() {
                return ran;
            }
            for task in tasks {
                ran.push(task.clone());
                let completion = block_on(run_task(&self.host, task, self.plugins.limits()));
                self.plugins
                    .complete(completion, self.now_ms, &mut self.graph);
            }
        }
        panic!("plugin tasks did not settle");
    }

    fn layout(&self) -> bcode_atlas::layout::Layout {
        LayoutEngine::new(LayoutConfig::default()).layout(&LayoutInput {
            graph: &self.graph,
            view: &self.view,
            slots: &NoMeasuredSlots,
            plugins: &self.plugins,
            now_ms: self.now_ms,
        })
    }
}

#[test]
fn plugin_nodes_enter_the_graph_layout_and_planner() {
    let provider = FakeProvider {
        contributions: contributions(),
        nodes: vec![
            node(
                "wt:auth",
                NodeParent::Zone {
                    working_directory: Some("/repo/.bcode/worktrees/auth".into()),
                    created_at_ms: Some(5),
                },
            ),
            node(
                "wt:auth/status",
                NodeParent::Node {
                    key: "wt:auth".into(),
                },
            ),
            node("wt:attached", NodeParent::Session { session_id: id(1) }),
        ],
        revision: 1,
        ..FakeProvider::default()
    };
    let mut harness = Harness::new(provider, vec![summary(1, "/repo")], PluginLimits::default());
    harness.settle();
    assert_eq!(harness.graph.plugin_nodes().count(), 3);
    assert!(
        harness
            .graph
            .contains(&NodeId::Plugin(plugin_key("wt:auth")))
    );

    let layout = harness.layout();
    let zone = NodeId::Plugin(plugin_key("wt:auth"));
    let nested = NodeId::Plugin(plugin_key("wt:auth/status"));
    let attached = NodeId::Plugin(plugin_key("wt:attached"));
    // The worktree folds into its repository's project zone beside the session.
    let project = layout.nodes[&NodeId::Zone(ZoneKey::root().child("project:/repo"))].rect;
    assert_eq!(layout.nodes[&zone].frame, FrameId::Root);
    assert!(inside(project, layout.nodes[&zone].rect));
    assert_eq!(layout.nodes[&nested].frame, FrameId::Node(zone.clone()));
    assert_eq!(
        layout.nodes[&attached].frame,
        FrameId::Node(NodeId::Session(id(1)))
    );
    let root_rect = layout.rect_in(&nested, &FrameId::Root).unwrap();
    assert!(inside(layout.nodes[&zone].rect, root_rect));

    // Plugin nodes receive bands and draw from the catalog tier without spending budgets.
    let nodes: Vec<PlanNode> = [zone.clone(), NodeId::Session(id(1))]
        .into_iter()
        .map(|node| PlanNode {
            rect: layout.rect_in(&node, &FrameId::Root).unwrap(),
            id: node,
            local_scale: 1.0,
            cached: DataTier::Catalog,
        })
        .collect();
    let bands = BandThresholds::default();
    let tiers = plan(&PlannerInput {
        drawn: CameraView {
            visible: Rect::new(-1_000.0, -1_000.0, 10_000.0, 10_000.0),
            scale: 1.0,
        },
        target: None,
        velocity: CameraVelocity::default(),
        lookahead_s: 0.0,
        nodes: &nodes,
        selected: None,
        bands: &bands,
        children_band: DetailBand::Condensed,
        budgets: ResidencyBudgets::default(),
        previous: None,
        now_ms: harness.now_ms,
    });
    let plugin_plan = &tiers.nodes[&zone];
    assert!(plugin_plan.band.is_some());
    assert_eq!(plugin_plan.granted, DataTier::Catalog);
    assert_eq!(plugin_plan.draw, Some(DataTier::Catalog));
}

#[test]
fn node_discovery_is_paged_validated_and_bounded() {
    let mut nodes: Vec<PluginNode> = (0..300)
        .map(|n| {
            node(
                &format!("n{n:03}"),
                NodeParent::Zone {
                    working_directory: None,
                    created_at_ms: None,
                },
            )
        })
        .collect();
    nodes[0].kind = "undeclared".into();
    nodes[1].presentation.title = "  ".into();
    let provider = FakeProvider {
        contributions: contributions(),
        nodes,
        revision: 7,
        ..FakeProvider::default()
    };
    let limits = PluginLimits {
        max_nodes_per_plugin: 100,
        page_size: 40,
        ..PluginLimits::default()
    };
    let mut harness = Harness::new(provider, Vec::new(), limits);
    harness.settle();
    assert_eq!(harness.graph.plugin_nodes().count(), 100);
    let pages = harness
        .host
        .calls()
        .iter()
        .filter(|(_, operation)| operation == "list-nodes")
        .count();
    assert_eq!(pages, 3, "stops once the node limit is reached");
    assert_eq!(harness.host.high_water().0, 40);
    let (_, status) = harness.plugins.providers().next().unwrap();
    assert_eq!(status.dropped_nodes, 20);
    assert!(!harness.graph.contains(&NodeId::Plugin(plugin_key("n000"))));
}

#[test]
fn pushed_scopes_trigger_only_the_named_rereads_and_nothing_is_polled() {
    let zone = NodeParent::Zone {
        working_directory: None,
        created_at_ms: None,
    };
    let mut provider = FakeProvider {
        contributions: contributions(),
        nodes: vec![node("a", zone.clone())],
        revision: 1,
        ..FakeProvider::default()
    };
    provider.decorations.insert(
        id(1),
        PanelDecoration {
            session_id: id(1),
            badges: vec![AtlasBadge::new("one", None)],
            status: None,
        },
    );
    let mut harness = Harness::new(provider, vec![summary(1, "/repo")], PluginLimits::default());
    harness.settle();
    let graph_revision = harness.graph.revision();

    // However much time passes, nothing is read again without a notification.
    harness.now_ms += 3_600_000;
    assert!(harness.settle().is_empty());

    // A change the provider does not announce stays invisible.
    harness.host.update(PLUGIN, |provider| {
        provider.nodes.push(node("b", zone.clone()));
        provider.revision = 2;
    });
    assert!(harness.settle().is_empty());
    assert_eq!(harness.graph.revision(), graph_revision);

    // Announced node changes re-read pages only.
    harness.host.notify(PLUGIN, Some(&["nodes"]));
    let ran = harness.settle();
    assert!(matches!(ran.as_slice(), [PluginTask::ReadNodes { .. }]));
    assert!(harness.graph.contains(&NodeId::Plugin(plugin_key("b"))));

    // Announced decoration changes re-read decorations only.
    harness.host.update(PLUGIN, |provider| {
        provider.decorations.get_mut(&id(1)).unwrap().badges[0].label = "two".into();
    });
    harness.host.notify(PLUGIN, Some(&["decorations"]));
    let ran = harness.settle();
    assert!(matches!(ran.as_slice(), [PluginTask::Decorate { .. }]));
    assert_eq!(
        harness.plugins.decorations(id(1))[0].1.badges[0].label,
        "two"
    );

    // An unscoped or unknown-scope notification re-describes and re-reads everything once.
    harness.host.notify(PLUGIN, Some(&["something-new"]));
    let ran = harness.settle();
    assert!(matches!(ran.first(), Some(PluginTask::Describe { .. })));
    assert!(
        ran.iter()
            .any(|task| matches!(task, PluginTask::ReadNodes { .. }))
    );
    assert!(
        ran.iter()
            .any(|task| matches!(task, PluginTask::Decorate { .. }))
    );
    assert!(harness.settle().is_empty());
}

#[test]
fn a_gap_or_restarted_stream_resynchronizes_once() {
    let provider = FakeProvider {
        contributions: contributions(),
        nodes: vec![node("a", NodeParent::Session { session_id: id(1) })],
        revision: 1,
        ..FakeProvider::default()
    };
    let mut harness = Harness::new(provider, vec![summary(1, "/repo")], PluginLimits::default());
    let initial = harness.settle();
    assert!(matches!(initial.first(), Some(PluginTask::Describe { .. })));
    assert!(harness.plugins.is_subscribed());

    // The connection is lost: contributions stay while disconnected.
    harness.host.end_subscriptions();
    assert!(harness.settle().is_empty());
    assert!(!harness.plugins.is_subscribed());
    assert_eq!(harness.graph.plugin_nodes().count(), 1);

    // The first snapshot after resubscribing re-reads every provider exactly once.
    harness.resubscribe();
    let resync = harness.settle();
    assert_eq!(resync, initial);
    assert!(harness.settle().is_empty());

    // A provider whose stream restarted (it failed, or was upgraded) is re-read the same way.
    harness.host.restart_stream(PLUGIN);
    assert_eq!(harness.settle(), initial);
    assert_eq!(harness.host.subscriptions(), 1);
}

#[test]
fn providers_that_cannot_push_are_read_once_and_starting_streams_wait() {
    let provider = FakeProvider {
        contributions: contributions(),
        nodes: vec![node("a", NodeParent::Session { session_id: id(1) })],
        silent: true,
        ..FakeProvider::default()
    };
    let mut harness = Harness::new(provider, vec![summary(1, "/repo")], PluginLimits::default());
    assert!(!harness.settle().is_empty());
    let (_, status) = harness.plugins.providers().next().unwrap();
    assert_eq!(status.stream, Some(&PluginNotificationStatus::Unsupported));
    harness.now_ms += 3_600_000;
    assert!(harness.settle().is_empty());

    // A stream that has not confirmed yet is not read until it does.
    let mut plugins = AtlasPlugins::new(PluginLimits::default());
    let mut graph = graph_with(Vec::new());
    let entry = |status| PluginNotificationSnapshot {
        interface_id: "atlas/v1".into(),
        providers: vec![PluginNotificationProvider {
            plugin_id: PLUGIN.into(),
            stream: 9,
            status,
            sequence: 0,
            revision: None,
            since_sequence: 0,
            scopes: None,
        }],
    };
    let tasks = |plugins: &AtlasPlugins, graph: &WorldGraph| {
        plugins.clone().tasks(
            0,
            &PluginTaskInput {
                graph,
                grouping: &[],
                visible: &[],
            },
        )
    };
    plugins.apply_notifications(&entry(PluginNotificationStatus::Starting), &mut graph);
    assert!(tasks(&plugins, &graph).is_empty());
    plugins.apply_notifications(&entry(PluginNotificationStatus::Live), &mut graph);
    assert_eq!(
        tasks(&plugins, &graph),
        vec![PluginTask::Describe {
            plugin: PLUGIN.into()
        }]
    );
}

#[test]
fn groupers_decorations_and_presets_flow_to_layout_and_renderer() {
    let mut provider = FakeProvider {
        contributions: contributions(),
        ..FakeProvider::default()
    };
    provider
        .groups
        .insert(("branch".into(), id(1)), "feature/auth".into());
    provider.decorations.insert(
        id(1),
        PanelDecoration {
            session_id: id(1),
            badges: vec![AtlasBadge::new("⎇ auth", None)],
            status: None,
        },
    );
    let mut harness = Harness::new(
        provider,
        vec![summary(1, "/repo"), summary(2, "/repo")],
        PluginLimits::default(),
    );
    harness.view.settings.grouping = vec![GroupingStrategy::Plugin(qualified_id(PLUGIN, "branch"))];
    harness.settle();

    let layout = harness.layout();
    let grouped = ZoneKey::root().child(format!("plugin:{PLUGIN}/branch:feature∕auth"));
    assert!(layout.nodes.contains_key(&NodeId::Zone(grouped)));
    assert_eq!(
        harness.plugins.decorations(id(1))[0].1.badges[0].label,
        "⎇ auth"
    );
    assert!(harness.plugins.decorations(id(2)).is_empty());
    assert_eq!(
        harness.plugins.view_presets()[0].0,
        qualified_id(PLUGIN, "worktrees")
    );
    assert_eq!(harness.host.high_water().1, 2);
}

#[test]
fn disabling_a_plugin_removes_every_contribution() {
    let mut provider = FakeProvider {
        contributions: contributions(),
        nodes: vec![node("a", NodeParent::Session { session_id: id(1) })],
        revision: 1,
        ..FakeProvider::default()
    };
    provider
        .groups
        .insert(("branch".into(), id(1)), "main".into());
    provider.decorations.insert(
        id(1),
        PanelDecoration {
            session_id: id(1),
            badges: Vec::new(),
            status: Some("attached".into()),
        },
    );
    let mut harness = Harness::new(provider, vec![summary(1, "/repo")], PluginLimits::default());
    harness.view.settings.grouping = vec![GroupingStrategy::Plugin(qualified_id(PLUGIN, "branch"))];
    harness.settle();
    assert_eq!(harness.graph.plugin_nodes().count(), 1);
    assert_eq!(harness.plugins.decorations(id(1)).len(), 1);

    // Disabling is pushed: no discovery interval passes.
    harness.host.disable(PLUGIN);
    harness.settle();
    assert_eq!(harness.graph.plugin_nodes().count(), 0);
    assert!(harness.plugins.decorations(id(1)).is_empty());
    assert!(harness.plugins.view_presets().is_empty());
    assert_eq!(harness.plugins.providers().count(), 0);
    let layout = harness.layout();
    assert!(
        layout
            .nodes
            .keys()
            .all(|node| !matches!(node, NodeId::Plugin(_)))
    );
    // Without the grouper the session falls back to the root zone.
    assert_eq!(layout.nodes[&NodeId::Session(id(1))].frame, FrameId::Root);
    assert!(
        !layout
            .nodes
            .keys()
            .any(|node| matches!(node, NodeId::Zone(zone) if zone.depth() > 0))
    );
}

#[test]
fn late_answers_of_a_removed_provider_are_ignored() {
    let mut provider = FakeProvider {
        contributions: contributions(),
        revision: 1,
        ..FakeProvider::default()
    };
    provider
        .groups
        .insert(("branch".into(), id(1)), "main".into());
    provider.decorations.insert(
        id(1),
        PanelDecoration {
            session_id: id(1),
            badges: Vec::new(),
            status: Some("attached".into()),
        },
    );
    let relisted = provider.clone();
    let mut harness = Harness::new(provider, vec![summary(1, "/repo")], PluginLimits::default());
    harness.view.settings.grouping = vec![GroupingStrategy::Plugin(qualified_id(PLUGIN, "branch"))];
    harness.sync();
    let start = |harness: &mut Harness| {
        harness.plugins.tasks(
            harness.now_ms,
            &PluginTaskInput {
                graph: &harness.graph,
                grouping: &harness.view.settings.grouping,
                visible: &[id(1)],
            },
        )
    };
    // The description is answered; the group and decorate calls are still running when the
    // provider goes away.
    for task in start(&mut harness) {
        let completion = block_on(run_task(&harness.host, task, harness.plugins.limits()));
        harness
            .plugins
            .complete(completion, harness.now_ms, &mut harness.graph);
    }
    let late: Vec<_> = start(&mut harness)
        .into_iter()
        .filter(|task| matches!(task, PluginTask::Group { .. } | PluginTask::Decorate { .. }))
        .map(|task| block_on(run_task(&harness.host, task, harness.plugins.limits())))
        .collect();
    assert_eq!(late.len(), 2);
    assert!(late.iter().all(|completion| completion.result.is_ok()));
    harness.host.disable(PLUGIN);
    harness.sync();
    for relist in [false, true] {
        if relist {
            harness.host.enable(PLUGIN, relisted.clone());
            harness.sync();
        }
        let revision = harness.plugins.revision();
        for completion in late.clone() {
            harness
                .plugins
                .complete(completion, harness.now_ms, &mut harness.graph);
        }
        assert!(harness.plugins.decorations(id(1)).is_empty());
        assert_eq!(
            harness.layout().nodes[&NodeId::Session(id(1))].frame,
            FrameId::Root
        );
        assert_eq!(harness.plugins.revision(), revision);
    }
}

#[test]
fn invalid_descriptions_and_failures_back_off_without_contributions() {
    let mut invalid = contributions();
    invalid.groupers.push(invalid.groupers[0].clone());
    let provider = FakeProvider {
        contributions: invalid,
        ..FakeProvider::default()
    };
    let mut harness = Harness::new(provider, Vec::new(), PluginLimits::default());
    let ran = harness.settle();
    assert_eq!(ran.len(), 1, "one describe, then back off");
    let (_, status) = harness.plugins.providers().next().unwrap();
    assert!(status.contributions.is_none());
    assert!(status.issue.unwrap().contains("repeated"));

    harness.host.update(PLUGIN, |provider| {
        provider.contributions = contributions();
        provider.failing = vec!["list-nodes".into()];
    });
    harness.now_ms += PluginLimits::default().retry_after_ms;
    harness.settle();
    let (_, status) = harness.plugins.providers().next().unwrap();
    assert!(status.contributions.is_some());
    assert!(status.issue.is_some());
    assert_eq!(harness.graph.plugin_nodes().count(), 0);
}
