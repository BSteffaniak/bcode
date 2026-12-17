//! Drives graph, layout, planner, coordinator and driver together against the fake source.

use std::sync::Arc;

use bcode_atlas::coordinator::{Coordinator, CoordinatorConfig};
use bcode_atlas::driver::AtlasDriver;
use bcode_atlas::fake::FakeDataSource;
use bcode_atlas::graph::{GraphLimits, WorldGraph};
use bcode_atlas::grouping::NoPluginGroupers;
use bcode_atlas::layout::{Layout, LayoutConfig, LayoutEngine, LayoutInput, NoMeasuredSlots};
use bcode_atlas::planner::{
    CameraVelocity, CameraView, PlanNode, PlannerInput, ResidencyBudgets, TierPlan, plan,
};
use bcode_atlas::source::{AtlasDataSource, SourceCapabilities};
use bcode_atlas_models::{BandThresholds, DataTier, DetailBand, FrameId, NamedView, NodeId, Rect};
use bcode_session_models::{
    SessionActivityState, SessionDiscoveryScope, SessionId, SessionMilestone,
    SessionMilestoneEntry, SessionMilestoneProvenance, SessionMilestoneSource, SessionSummary,
    SessionTitleSource,
};
use futures::FutureExt;

fn id(n: u128) -> SessionId {
    format!("{n:032x}").parse().unwrap()
}

fn summary(n: u128, parent: Option<u128>) -> SessionSummary {
    let created = u64::try_from(n).unwrap() * 1_000;
    SessionSummary {
        parent_id: parent.map(id),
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
        working_directory: if n.is_multiple_of(2) {
            "/a".into()
        } else {
            "/b".into()
        },
        import: None,
        execution: None,
        location: None,
        origin: None,
    }
}

struct Harness {
    graph: WorldGraph,
    engine: LayoutEngine,
    view: NamedView,
    coordinator: Coordinator,
    driver: AtlasDriver<FakeDataSource>,
    previous: Option<TierPlan>,
    now_ms: u64,
}

impl Harness {
    fn new(source: FakeDataSource) -> Self {
        let config = CoordinatorConfig::new(SessionDiscoveryScope::AllWorkingDirectories);
        let coordinator = Coordinator::new(config, source.capabilities());
        Self {
            driver: AtlasDriver::new(Arc::new(source)),
            graph: WorldGraph::new(GraphLimits::default()),
            engine: LayoutEngine::new(LayoutConfig::default()),
            view: NamedView::new("all"),
            coordinator,
            previous: None,
            now_ms: 0,
        }
    }

    fn layout(&mut self) -> Layout {
        self.engine.layout(&LayoutInput {
            graph: &self.graph,
            view: &self.view,
            slots: &NoMeasuredSlots,
            plugins: &NoPluginGroupers,
            now_ms: self.now_ms,
        })
    }

    /// One render-loop frame looking at `camera` in the root frame.
    fn frame(&mut self, camera: CameraView, selected: Option<&NodeId>) -> TierPlan {
        self.now_ms += 16;
        // Apply everything that already completed.
        while let Some(Some(completion)) = self.driver.next().now_or_never() {
            let step = self.coordinator.complete(completion, self.now_ms);
            for update in step.updates {
                self.graph.apply(update);
            }
            self.driver.submit(step.commands);
        }
        let layout = self.layout();
        let nodes: Vec<PlanNode> = layout
            .nodes
            .keys()
            .filter_map(|node| {
                let rect = layout.rect_in(node, &FrameId::Root)?;
                let natural = layout
                    .frames
                    .get(&FrameId::Node(node.clone()))
                    .map_or(rect.width, |frame| frame.natural.width);
                Some(PlanNode {
                    id: node.clone(),
                    rect,
                    local_scale: rect.width / natural.max(f64::MIN_POSITIVE),
                    cached: self.graph.cached_tier(node),
                })
            })
            .collect();
        let bands = BandThresholds::default();
        let planned = plan(&PlannerInput {
            drawn: camera,
            target: None,
            velocity: CameraVelocity::default(),
            lookahead_s: 0.25,
            nodes: &nodes,
            selected,
            bands: &bands,
            children_band: DetailBand::Condensed,
            budgets: ResidencyBudgets::default(),
            previous: self.previous.as_ref(),
            now_ms: self.now_ms,
        });
        let commands = self
            .coordinator
            .reconcile(&planned, &self.graph, false, self.now_ms);
        self.driver.submit(commands);
        self.previous = Some(planned.clone());
        planned
    }
}

fn whole_world() -> CameraView {
    CameraView {
        visible: Rect::new(-10.0, -10.0, 20_000.0, 6_000.0),
        scale: 0.05,
    }
}

#[test]
fn catalog_children_activity_and_windows_load_within_budgets() {
    let source = FakeDataSource::new();
    for n in 1..=30 {
        source.upsert(summary(n, None));
    }
    for n in 100..105 {
        source.upsert(summary(n, Some(2)));
    }
    source.publish_milestone(
        id(2),
        SessionMilestoneEntry {
            event_sequence: 7,
            timestamp_ms: 1,
            milestone: SessionMilestone {
                evaluation_id: "evaluation".into(),
                provenance: SessionMilestoneProvenance {
                    provider_id: "fake".into(),
                    model_id: "fake".into(),
                    input_truncated: false,
                },
                header: "Planned".into(),
                description: "Wrote the plan".into(),
                source: SessionMilestoneSource {
                    start_sequence: 1,
                    end_sequence: 6,
                    anchor_sequence: 3,
                },
            },
        },
    );
    let mut harness = Harness::new(source.clone());
    for _ in 0..4 {
        harness.frame(whole_world(), None);
    }
    assert_eq!(harness.graph.roots().len(), 30, "catalog loaded");
    assert!(!harness.graph.session(id(2)).unwrap().children.loaded);

    // Zoom onto session 2 so it is legible and its children are discovered.
    let layout = harness.layout();
    let target = layout
        .rect_in(&NodeId::Session(id(2)), &FrameId::Root)
        .unwrap();
    let close = CameraView {
        visible: target,
        scale: 1.0,
    };
    let selected = NodeId::Session(id(2));
    for _ in 0..6 {
        harness.frame(close, Some(&selected));
    }
    assert_eq!(
        harness.graph.children_of(id(2)).len(),
        5,
        "children discovered lazily"
    );
    assert_eq!(
        harness.driver.open_windows().collect::<Vec<_>>(),
        vec![id(2)]
    );
    let window = harness.driver.window_mut(id(2)).unwrap();
    assert_eq!(window.session_id, id(2));

    // A mid zoom shows several sessions at outline level.
    let mid = CameraView {
        visible: Rect::new(target.x - 100.0, target.y - 40.0, 500.0, 150.0),
        scale: 0.3,
    };
    let mut planned = TierPlan::default();
    for _ in 0..6 {
        planned = harness.frame(mid, None);
    }
    assert!(planned.granted(&NodeId::Session(id(2))) >= DataTier::Outline);
    assert!(
        harness
            .graph
            .session(id(2))
            .unwrap()
            .outline
            .as_ref()
            .is_some_and(|outline| outline.milestones.len() == 1)
    );

    // Live changes arrive through the activity watch.
    source.set_activity(id(1), vec![SessionActivityState::Failed]);
    harness.frame(whole_world(), None);
    harness.frame(whole_world(), None);
    assert_eq!(
        harness.graph.session(id(1)).unwrap().states(),
        &[SessionActivityState::Failed]
    );

    let stats = source.stats();
    let caps = SourceCapabilities::CURRENT_DAEMON;
    assert!(stats.max_windows <= caps.max_windows);
    assert!(stats.max_watches <= caps.max_activity_watches);
    assert!(stats.max_watch_targets <= caps.max_watch_targets);
    assert!(stats.max_watch_children <= caps.max_watch_child_windows);
    assert_eq!(source.open_windows(), harness.driver.open_windows().count());
}

#[test]
fn optional_contracts_are_used_when_offered() {
    let source = FakeDataSource::with_capabilities(SourceCapabilities {
        glance_batch: Some(4),
        subtree_probe: Some(8),
        ..SourceCapabilities::CURRENT_DAEMON
    });
    for n in 1..=10 {
        source.upsert(summary(n, None));
    }
    for n in 100..103 {
        source.upsert(summary(n, Some(1)));
    }
    let mut harness = Harness::new(source.clone());
    let card = CameraView {
        visible: Rect::new(-10.0, -10.0, 2_000.0, 600.0),
        scale: 0.3,
    };
    for _ in 0..6 {
        harness.frame(card, None);
    }
    assert!(
        source.stats().glance_batches > 0,
        "glance batches replace activity fallbacks"
    );
    assert!(harness.graph.session(id(1)).unwrap().glance.is_some());
}
