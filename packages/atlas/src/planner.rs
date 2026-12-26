//! The residency planner: which data tier each node keeps resident.
//!
//! The planner is a pure function of the camera, the nodes and the budgets. It never performs
//! I/O; the coordinator turns its [`TierPlan`] into subscriptions and requests.
//!
//! # Policy
//!
//! * **Bands.** Every node visible from a camera gets a detail band from its on-screen size
//!   (with the previous plan's band as hysteresis); the band determines the tier it wants.
//! * **Target-aware prefetch.** Nodes visible from the camera's animation *target*, and from
//!   a short prediction along its current velocity, want the tiers their bands will need
//!   there, so data is requested when a flight starts rather than when it lands.
//! * **Budgets.** Grants are made in priority order (drawn before target before predicted,
//!   then larger on-screen area, then nearer the camera centre, then node ID). A node whose
//!   wanted tier is over budget steps down to the best tier still within budget. Budgets are
//!   never exceeded.
//! * **Hysteresis and LRU.** Nodes no longer wanted keep their previous grant, most recently
//!   wanted first, while budget remains and for at most the warm retention time.
//! * **Fallback.** Every drawn node gets a drawable tier: the best of its resident data the
//!   band can use, never less than the catalog row every node has.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use bcode_atlas_models::{BandInput, BandThresholds, DataTier, DetailBand, NodeId, Point, Rect};

/// What a camera shows: a visible rectangle in the plan's frame and its zoom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraView {
    /// Visible region, in frame units.
    pub visible: Rect,
    /// On-screen cells per frame unit.
    pub scale: f64,
}

/// Camera motion, in frame units and natural-log zoom per second.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CameraVelocity {
    /// Horizontal pan speed.
    pub x: f64,
    /// Vertical pan speed.
    pub y: f64,
    /// Zoom speed as `d ln(scale) / dt`.
    pub log_scale: f64,
}

/// One node the planner considers.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    /// Node identity.
    pub id: NodeId,
    /// Rectangle in the plan's frame.
    pub rect: Rect,
    /// Plan-frame units per panel-local cell (1.0 for a top-level panel).
    pub local_scale: f64,
    /// Best tier whose data is already resident.
    pub cached: DataTier,
}

/// Resource budgets. Each tier consumes its own budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResidencyBudgets {
    /// Interactive panels (window plus composer); normally one.
    pub live: usize,
    /// Projection-window follows, including live ones.
    pub windows: usize,
    /// Sessions whose activity is watched.
    pub activity_targets: usize,
    /// Glance-tier grants; sessions granted higher tiers load card data too.
    pub glance: usize,
    /// Outline-tier grants; sessions kept at a higher tier but shown at the outline band load
    /// milestones too.
    pub outline: usize,
    /// Transcript items resident across all window follows.
    pub resident_transcript_items: usize,
    /// Transcript items one window follow keeps.
    pub window_items: usize,
    /// Transcript items one live follow keeps.
    pub live_items: usize,
    /// Parents whose children are discovered and watched.
    pub child_expansions: usize,
    /// How long a node no longer wanted stays warm, in milliseconds.
    pub warm_retention_ms: u64,
}

impl Default for ResidencyBudgets {
    fn default() -> Self {
        Self {
            live: 1,
            windows: 6,
            activity_targets: 128,
            glance: 64,
            outline: 16,
            resident_transcript_items: 1_024,
            window_items: 64,
            live_items: 256,
            child_expansions: 16,
            warm_retention_ms: 30_000,
        }
    }
}

/// Everything one planning pass reads.
#[derive(Debug, Clone)]
pub struct PlannerInput<'a> {
    /// The camera as drawn this frame.
    pub drawn: CameraView,
    /// Where the camera is animating to, if anywhere.
    pub target: Option<CameraView>,
    /// Current camera motion.
    pub velocity: CameraVelocity,
    /// Seconds of motion to predict ahead.
    pub lookahead_s: f64,
    /// Candidate nodes, in any order.
    pub nodes: &'a [PlanNode],
    /// The selected node, the only one that wants to be live. One selected before can keep its
    /// live grant while budget remains.
    pub selected: Option<&'a NodeId>,
    /// Band thresholds.
    pub bands: &'a BandThresholds,
    /// Least detailed band at which children are discovered.
    pub children_band: DetailBand,
    /// Budgets.
    pub budgets: ResidencyBudgets,
    /// The previous plan, for hysteresis and warm retention.
    pub previous: Option<&'a TierPlan>,
    /// Current time in milliseconds (any monotonic origin).
    pub now_ms: u64,
}

/// How a node relates to the cameras, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Visibility {
    /// Visible in the drawn camera.
    Drawn,
    /// Visible from the target camera.
    Target,
    /// Visible from the predicted camera.
    Predicted,
    /// Not visible; kept warm from an earlier plan.
    Warm,
}

/// The plan for one node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodePlan {
    /// Drawn when drawn; otherwise the target or predicted camera needing the more detailed
    /// band (target on a tie), or warm.
    pub visibility: Visibility,
    /// Band in the drawn camera, when drawn.
    pub band: Option<DetailBand>,
    /// Band the node will need in the target or predicted camera.
    pub upcoming_band: Option<DetailBand>,
    /// Tier its bands want, except that a selected session wants live, other sessions at most
    /// window, and other nodes only catalog.
    pub wanted: DataTier,
    /// Tier granted within budget.
    pub granted: DataTier,
    /// Tier to draw now from resident data; `Some` for every drawn node.
    pub draw: Option<DataTier>,
    /// When the node last wanted more than the catalog tier; if it never has, when it was
    /// first planned.
    pub last_wanted_ms: u64,
}

/// The planner's output.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TierPlan {
    /// Plan per node. Nodes granted only the catalog tier and not visible are omitted.
    pub nodes: BTreeMap<NodeId, NodePlan>,
    /// Parents whose children should be discovered, highest priority first.
    pub expand: Vec<NodeId>,
    /// Resources the plan uses.
    pub usage: BudgetUsage,
}

impl TierPlan {
    /// The granted tier of `node` (catalog when absent).
    #[must_use]
    pub fn granted(&self, node: &NodeId) -> DataTier {
        self.nodes
            .get(node)
            .map_or(DataTier::Catalog, |plan| plan.granted)
    }

    /// Nodes granted at least `tier`, in node order.
    pub fn granted_at_least(&self, tier: DataTier) -> impl Iterator<Item = &NodeId> {
        self.nodes
            .iter()
            .filter(move |(_, plan)| plan.granted >= tier)
            .map(|(id, _)| id)
    }
}

/// Resources consumed by a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BudgetUsage {
    /// Live grants.
    pub live: usize,
    /// Window grants, including live.
    pub windows: usize,
    /// Activity grants.
    pub activity_targets: usize,
    /// Glance grants.
    pub glance: usize,
    /// Outline grants.
    pub outline: usize,
    /// Transcript items across window and live grants.
    pub resident_transcript_items: usize,
    /// Child expansions.
    pub child_expansions: usize,
}

impl BudgetUsage {
    fn try_take(&mut self, tier: DataTier, budgets: &ResidencyBudgets) -> bool {
        let fits = |used: usize, limit: usize| used < limit;
        let items_fit = |items: usize| {
            self.resident_transcript_items
                .checked_add(items)
                .is_some_and(|total| total <= budgets.resident_transcript_items)
        };
        let ok = match tier {
            DataTier::Catalog => true,
            DataTier::Activity => fits(self.activity_targets, budgets.activity_targets),
            DataTier::Glance => fits(self.glance, budgets.glance),
            DataTier::Outline => fits(self.outline, budgets.outline),
            DataTier::Window => {
                fits(self.windows, budgets.windows) && items_fit(budgets.window_items)
            }
            DataTier::Live => {
                fits(self.live, budgets.live)
                    && fits(self.windows, budgets.windows)
                    && items_fit(budgets.live_items)
            }
        };
        if ok {
            match tier {
                DataTier::Catalog => {}
                DataTier::Activity => self.activity_targets += 1,
                DataTier::Glance => self.glance += 1,
                DataTier::Outline => self.outline += 1,
                DataTier::Window => {
                    self.windows += 1;
                    self.resident_transcript_items += budgets.window_items;
                }
                DataTier::Live => {
                    self.live += 1;
                    self.windows += 1;
                    self.resident_transcript_items += budgets.live_items;
                }
            }
        }
        ok
    }

    /// Whether this usage is within `budgets`.
    #[must_use]
    pub const fn within(&self, budgets: &ResidencyBudgets) -> bool {
        self.live <= budgets.live
            && self.windows <= budgets.windows
            && self.activity_targets <= budgets.activity_targets
            && self.glance <= budgets.glance
            && self.outline <= budgets.outline
            && self.resident_transcript_items <= budgets.resident_transcript_items
            && self.child_expansions <= budgets.child_expansions
    }
}

/// Grant the best tier at or below `wanted` that fits, never below `floor`.
fn grant(
    usage: &mut BudgetUsage,
    budgets: &ResidencyBudgets,
    wanted: DataTier,
    floor: DataTier,
) -> DataTier {
    let mut tier = wanted;
    loop {
        if tier <= floor || usage.try_take(tier, budgets) {
            return tier.max(floor);
        }
        match tier.lower() {
            Some(lower) => tier = lower,
            None => return DataTier::Catalog,
        }
    }
}

fn predicted(drawn: CameraView, velocity: CameraVelocity, lookahead_s: f64) -> Option<CameraView> {
    let moving = velocity.x != 0.0 || velocity.y != 0.0 || velocity.log_scale != 0.0;
    if !moving || lookahead_s <= 0.0 || !lookahead_s.is_finite() {
        return None;
    }
    let factor = (velocity.log_scale * lookahead_s).clamp(-4.0, 4.0).exp();
    let center = drawn.visible.center();
    let center = Point::new(
        velocity.x.mul_add(lookahead_s, center.x),
        velocity.y.mul_add(lookahead_s, center.y),
    );
    let width = drawn.visible.width / factor;
    let height = drawn.visible.height / factor;
    Some(CameraView {
        visible: Rect::new(
            width.mul_add(-0.5, center.x),
            height.mul_add(-0.5, center.y),
            width,
            height,
        ),
        scale: drawn.scale * factor,
    })
}

struct Sighting {
    visibility: Visibility,
    band: DetailBand,
    area: f64,
    distance: f64,
}

fn sight(
    node: &PlanNode,
    camera: CameraView,
    visibility: Visibility,
    bands: &BandThresholds,
    previous: Option<DetailBand>,
) -> Option<Sighting> {
    if !node.rect.intersects(camera.visible) {
        return None;
    }
    let width = node.rect.width * camera.scale;
    let height = node.rect.height * camera.scale;
    let band = bands.select(
        BandInput {
            width,
            height,
            scale: camera.scale * node.local_scale,
        },
        previous,
    );
    let viewport_diagonal = camera
        .visible
        .width
        .hypot(camera.visible.height)
        .max(f64::MIN_POSITIVE);
    Some(Sighting {
        visibility,
        band,
        area: width.max(0.0) * height.max(0.0),
        distance: node.rect.center_distance(camera.visible.center()) / viewport_diagonal,
    })
}

struct Candidate<'a> {
    node: &'a PlanNode,
    visibility: Visibility,
    band: Option<DetailBand>,
    upcoming: Option<DetailBand>,
    wanted: DataTier,
    area: f64,
    distance: f64,
}

fn priority(a: &Candidate<'_>, b: &Candidate<'_>) -> Ordering {
    a.visibility
        .cmp(&b.visibility)
        .then_with(|| b.area.total_cmp(&a.area))
        .then_with(|| a.distance.total_cmp(&b.distance))
        .then_with(|| a.node.id.cmp(&b.node.id))
}

fn candidates<'a>(input: &PlannerInput<'a>) -> Vec<Candidate<'a>> {
    let previous_band = |id: &NodeId| {
        input
            .previous
            .and_then(|plan| plan.nodes.get(id))
            .and_then(|plan| plan.band.or(plan.upcoming_band))
    };
    let predicted = predicted(input.drawn, input.velocity, input.lookahead_s);
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    for node in input.nodes {
        if !seen.insert(&node.id) {
            continue;
        }
        let previous = previous_band(&node.id);
        let drawn = sight(node, input.drawn, Visibility::Drawn, input.bands, previous);
        let upcoming = [
            input.target.map(|camera| (camera, Visibility::Target)),
            predicted.map(|camera| (camera, Visibility::Predicted)),
        ]
        .into_iter()
        .flatten()
        .filter_map(|(camera, visibility)| sight(node, camera, visibility, input.bands, previous))
        .max_by(|a, b| {
            a.band
                .cmp(&b.band)
                .then_with(|| b.visibility.cmp(&a.visibility))
        });
        let Some(best) = drawn.as_ref().or(upcoming.as_ref()) else {
            continue;
        };
        let mut wanted = [drawn.as_ref(), upcoming.as_ref()]
            .into_iter()
            .flatten()
            .map(|sighting| DataTier::for_band(sighting.band))
            .max()
            .unwrap_or(DataTier::Catalog);
        if !node.id.is_session() {
            wanted = DataTier::Catalog;
        } else if input.selected == Some(&node.id) {
            // The selected session takes the keyboard at any zoom (its composer, status and
            // dock are drawn in the floating strip when its band draws none), so it is followed
            // live whatever its band.
            wanted = DataTier::Live;
        } else if wanted == DataTier::Live {
            wanted = DataTier::Window;
        }
        candidates.push(Candidate {
            node,
            visibility: best.visibility,
            band: drawn.as_ref().map(|sighting| sighting.band),
            upcoming: upcoming.as_ref().map(|sighting| sighting.band),
            wanted,
            area: best.area,
            distance: best.distance,
        });
    }
    candidates
}

/// Plan data tiers for one frame.
#[must_use]
pub fn plan(input: &PlannerInput<'_>) -> TierPlan {
    let mut candidates = candidates(input);
    candidates.sort_by(priority);

    let budgets = input.budgets;
    let mut usage = BudgetUsage::default();
    let mut plan = TierPlan::default();
    for candidate in &candidates {
        let granted = grant(&mut usage, &budgets, candidate.wanted, DataTier::Catalog);
        let draw = candidate.band.map(|band| {
            DataTier::for_band(band)
                .min(candidate.node.cached)
                .max(DataTier::Catalog)
        });
        let last_wanted_ms = if candidate.wanted > DataTier::Catalog {
            input.now_ms
        } else {
            input
                .previous
                .and_then(|plan| plan.nodes.get(&candidate.node.id))
                .map_or(input.now_ms, |plan| plan.last_wanted_ms)
        };
        plan.nodes.insert(
            candidate.node.id.clone(),
            NodePlan {
                visibility: candidate.visibility,
                band: candidate.band,
                upcoming_band: candidate.upcoming,
                wanted: candidate.wanted,
                granted,
                draw,
                last_wanted_ms,
            },
        );
    }

    if let Some(previous) = input.previous {
        retain_warm(previous, input.now_ms, &budgets, &mut usage, &mut plan);
    }

    // Child discovery for nodes whose band can show children.
    for candidate in &candidates {
        if usage.child_expansions >= budgets.child_expansions {
            break;
        }
        let band = candidate.band.max(candidate.upcoming);
        if candidate.node.id.is_session()
            && candidate.visibility != Visibility::Warm
            && band.is_some_and(|band| band >= input.children_band)
        {
            usage.child_expansions += 1;
            plan.expand.push(candidate.node.id.clone());
        }
    }

    plan.nodes
        .retain(|_, node| node.granted > DataTier::Catalog || node.visibility != Visibility::Warm);
    plan.usage = usage;
    plan
}

/// Keep earlier grants (most recently wanted first) while budget remains.
fn retain_warm(
    previous: &TierPlan,
    now_ms: u64,
    budgets: &ResidencyBudgets,
    usage: &mut BudgetUsage,
    plan: &mut TierPlan,
) {
    let mut warm: Vec<(&NodeId, &NodePlan)> = previous
        .nodes
        .iter()
        .filter(|(_, prior)| prior.granted > DataTier::Catalog)
        .filter(|(_, prior)| {
            now_ms.saturating_sub(prior.last_wanted_ms) <= budgets.warm_retention_ms
        })
        .filter(|(id, prior)| {
            plan.nodes
                .get(*id)
                .is_none_or(|now| now.granted < prior.granted)
        })
        .collect();
    warm.sort_by(|(a_id, a), (b_id, b)| {
        b.last_wanted_ms
            .cmp(&a.last_wanted_ms)
            .then_with(|| a_id.cmp(b_id))
    });
    for (id, prior) in warm {
        let current = plan.nodes.get(id).map(|now| now.granted);
        let floor = current.unwrap_or(DataTier::Catalog);
        // Release the current grant before re-granting the warmer tier.
        let mut trial = *usage;
        if let Some(current) = current {
            release(&mut trial, current, budgets);
        }
        let granted = grant(&mut trial, budgets, prior.granted, floor);
        if granted > floor {
            *usage = trial;
            let entry = plan.nodes.entry(id.clone()).or_insert(NodePlan {
                visibility: Visibility::Warm,
                band: None,
                upcoming_band: None,
                wanted: DataTier::Catalog,
                granted: DataTier::Catalog,
                draw: None,
                last_wanted_ms: prior.last_wanted_ms,
            });
            entry.granted = granted;
            entry.last_wanted_ms = entry.last_wanted_ms.max(prior.last_wanted_ms);
        }
    }
}

const fn release(usage: &mut BudgetUsage, tier: DataTier, budgets: &ResidencyBudgets) {
    match tier {
        DataTier::Catalog => {}
        DataTier::Activity => usage.activity_targets -= 1,
        DataTier::Glance => usage.glance -= 1,
        DataTier::Outline => usage.outline -= 1,
        DataTier::Window => {
            usage.windows -= 1;
            usage.resident_transcript_items -= budgets.window_items;
        }
        DataTier::Live => {
            usage.live -= 1;
            usage.windows -= 1;
            usage.resident_transcript_items -= budgets.live_items;
        }
    }
}

#[cfg(test)]
mod tests {
    use bcode_atlas_models::ZoneKey;
    use bcode_session_models::SessionId;
    use proptest::prelude::*;

    use super::*;

    fn session(n: u128) -> NodeId {
        NodeId::Session(format!("{n:032x}").parse::<SessionId>().unwrap())
    }

    fn node(n: u128, rect: Rect) -> PlanNode {
        PlanNode {
            id: session(n),
            rect,
            local_scale: 1.0,
            cached: DataTier::Catalog,
        }
    }

    fn camera(x: f64, y: f64, width: f64, height: f64, scale: f64) -> CameraView {
        CameraView {
            visible: Rect::new(x, y, width, height),
            scale,
        }
    }

    fn input<'a>(
        nodes: &'a [PlanNode],
        bands: &'a BandThresholds,
        drawn: CameraView,
    ) -> PlannerInput<'a> {
        PlannerInput {
            drawn,
            target: None,
            velocity: CameraVelocity::default(),
            lookahead_s: 0.25,
            nodes,
            selected: None,
            bands,
            children_band: DetailBand::Condensed,
            budgets: ResidencyBudgets::default(),
            previous: None,
            now_ms: 0,
        }
    }

    #[test]
    fn target_camera_prefetches_before_arrival() {
        let bands = BandThresholds::default();
        let nodes = [node(1, Rect::new(1_000.0, 0.0, 120.0, 40.0))];
        // Drawn camera far away and zoomed out; target fills the screen with the node.
        let mut input = input(&nodes, &bands, camera(0.0, 0.0, 200.0, 60.0, 1.0));
        assert!(plan(&input).nodes.is_empty());
        input.target = Some(camera(1_000.0, 0.0, 120.0, 40.0, 1.0));
        let planned = plan(&input);
        let node = planned.nodes[&session(1)];
        assert_eq!(node.visibility, Visibility::Target);
        assert_eq!(node.band, None);
        assert_eq!(node.wanted, DataTier::Window);
        assert_eq!(node.granted, DataTier::Window);
        assert_eq!(node.draw, None);
    }

    #[test]
    fn velocity_predicts_the_next_view() {
        let bands = BandThresholds::default();
        let nodes = [node(1, Rect::new(300.0, 0.0, 120.0, 40.0))];
        let mut input = input(&nodes, &bands, camera(0.0, 0.0, 200.0, 60.0, 1.0));
        input.velocity = CameraVelocity {
            x: 1_200.0,
            y: 0.0,
            log_scale: 0.0,
        };
        let planned = plan(&input);
        assert_eq!(planned.nodes[&session(1)].visibility, Visibility::Predicted);
    }

    #[test]
    fn only_the_selected_node_goes_live() {
        let bands = BandThresholds::default();
        let nodes = [
            node(1, Rect::new(0.0, 0.0, 120.0, 40.0)),
            node(2, Rect::new(130.0, 0.0, 120.0, 40.0)),
        ];
        let mut input = input(&nodes, &bands, camera(0.0, 0.0, 300.0, 50.0, 1.0));
        let selected = session(2);
        input.selected = Some(&selected);
        let planned = plan(&input);
        assert_eq!(planned.granted(&session(1)), DataTier::Window);
        assert_eq!(planned.granted(&session(2)), DataTier::Live);
    }

    #[test]
    fn the_selected_node_goes_live_even_when_drawn_small() {
        let bands = BandThresholds::default();
        let nodes = [
            node(1, Rect::new(0.0, 0.0, 120.0, 40.0)),
            node(2, Rect::new(130.0, 0.0, 120.0, 40.0)),
        ];
        let mut input = input(&nodes, &bands, camera(0.0, 0.0, 3_000.0, 500.0, 0.05));
        let selected = session(2);
        input.selected = Some(&selected);
        let planned = plan(&input);
        assert_eq!(planned.granted(&session(2)), DataTier::Live);
        assert!(planned.granted(&session(1)) < DataTier::Window);
    }

    #[test]
    fn warm_nodes_are_retained_lru_within_budget_then_expire() {
        let bands = BandThresholds::default();
        let nodes = [node(1, Rect::new(0.0, 0.0, 120.0, 40.0))];
        let mut planner_input = input(&nodes, &bands, camera(0.0, 0.0, 120.0, 40.0, 1.0));
        let first = plan(&planner_input);
        assert_eq!(first.granted(&session(1)), DataTier::Window);
        // Pan away: the node is no longer visible but stays warm.
        planner_input.drawn = camera(5_000.0, 0.0, 120.0, 40.0, 1.0);
        planner_input.previous = Some(&first);
        planner_input.now_ms = 10_000;
        let second = plan(&planner_input);
        let warm = second.nodes[&session(1)];
        assert_eq!(warm.visibility, Visibility::Warm);
        assert_eq!(warm.granted, DataTier::Window);
        assert_eq!(warm.last_wanted_ms, 0);
        // After the retention time it is released.
        planner_input.previous = Some(&second);
        planner_input.now_ms = 40_001;
        let third = plan(&planner_input);
        assert!(!third.nodes.contains_key(&session(1)));
    }

    #[test]
    fn zones_never_take_budget_but_are_drawable() {
        let bands = BandThresholds::default();
        let nodes = [PlanNode {
            id: NodeId::Zone(ZoneKey::root().child("project:/x")),
            rect: Rect::new(0.0, 0.0, 400.0, 100.0),
            local_scale: 1.0,
            cached: DataTier::Catalog,
        }];
        let planned = plan(&input(&nodes, &bands, camera(0.0, 0.0, 200.0, 60.0, 1.0)));
        let zone = planned.nodes.values().next().unwrap();
        assert_eq!(zone.granted, DataTier::Catalog);
        assert_eq!(zone.draw, Some(DataTier::Catalog));
        assert_eq!(planned.usage, BudgetUsage::default());
    }

    #[test]
    fn large_visible_nodes_expand_children() {
        let bands = BandThresholds::default();
        let nodes = [
            node(1, Rect::new(0.0, 0.0, 120.0, 40.0)),
            node(2, Rect::new(130.0, 0.0, 2.0, 1.0)),
        ];
        let planned = plan(&input(&nodes, &bands, camera(0.0, 0.0, 300.0, 50.0, 1.0)));
        assert_eq!(planned.expand, vec![session(1)]);
    }

    fn arbitrary_nodes() -> impl Strategy<Value = Vec<PlanNode>> {
        prop::collection::vec(
            (
                0u128..64,
                -500.0f64..500.0,
                -500.0f64..500.0,
                1.0f64..200.0,
                1.0f64..80.0,
                0usize..6,
            ),
            0..48,
        )
        .prop_map(|entries| {
            let mut seen = BTreeSet::new();
            entries
                .into_iter()
                .filter(|entry| seen.insert(entry.0))
                .map(|(id, x, y, width, height, cached)| PlanNode {
                    id: session(id),
                    rect: Rect::new(x, y, width, height),
                    local_scale: 1.0,
                    cached: DataTier::ALL[cached],
                })
                .collect()
        })
    }

    fn arbitrary_budgets() -> impl Strategy<Value = ResidencyBudgets> {
        (
            0usize..3,
            0usize..8,
            0usize..20,
            0usize..20,
            0usize..10,
            0usize..600,
            0usize..6,
        )
            .prop_map(
                |(live, windows, activity, glance, outline, items, expansions)| ResidencyBudgets {
                    live,
                    windows,
                    activity_targets: activity,
                    glance,
                    outline,
                    resident_transcript_items: items,
                    window_items: 64,
                    live_items: 128,
                    child_expansions: expansions,
                    warm_retention_ms: 1_000,
                },
            )
    }

    fn arbitrary_camera() -> impl Strategy<Value = CameraView> {
        (
            -600.0f64..600.0,
            -600.0f64..600.0,
            10.0f64..1_200.0,
            0.01f64..4.0,
        )
            .prop_map(|(x, y, width, scale)| camera(x, y, width, width / 3.0, scale))
    }

    proptest! {
        #[test]
        fn budgets_hold_and_drawn_nodes_are_drawable(
            nodes in arbitrary_nodes(),
            budgets in arbitrary_budgets(),
            drawn in arbitrary_camera(),
            target in prop::option::of(arbitrary_camera()),
            later in arbitrary_camera(),
            selected in 0u128..64,
        ) {
            let bands = BandThresholds::default();
            let selected = session(selected);
            let mut planner_input = input(&nodes, &bands, drawn);
            planner_input.target = target;
            planner_input.budgets = budgets;
            planner_input.selected = Some(&selected);
            let first = plan(&planner_input);
            prop_assert!(first.usage.within(&budgets));
            // A second pass with warm retention must hold the same budgets.
            planner_input.previous = Some(&first);
            planner_input.drawn = later;
            planner_input.now_ms = 500;
            let second = plan(&planner_input);
            prop_assert!(second.usage.within(&budgets));
            for planned in [&first, &second] {
                let live = planned.nodes.values().filter(|n| n.granted == DataTier::Live).count();
                let windows = planned.nodes.values().filter(|n| n.granted.follows_window()).count();
                prop_assert!(live <= budgets.live);
                prop_assert!(windows <= budgets.windows);
                for (id, node) in &planned.nodes {
                    if node.granted == DataTier::Live {
                        prop_assert_eq!(id, &selected);
                    }
                    prop_assert!(node.granted <= node.wanted.max(DataTier::Window) || node.visibility == Visibility::Warm || node.granted == DataTier::Live);
                }
            }
            for node in &nodes {
                if node.rect.intersects(later.visible) {
                    let planned = second.nodes.get(&node.id);
                    prop_assert!(planned.is_some_and(|p| p.draw.is_some()));
                }
            }
        }

        #[test]
        fn plans_are_deterministic_and_order_independent(
            nodes in arbitrary_nodes(),
            budgets in arbitrary_budgets(),
            drawn in arbitrary_camera(),
        ) {
            let bands = BandThresholds::default();
            let mut planner_input = input(&nodes, &bands, drawn);
            planner_input.budgets = budgets;
            let forward = plan(&planner_input);
            // Duplicates keep their first occurrence, so reverse after deduplicating.
            let mut unique: Vec<PlanNode> = Vec::new();
            for node in &nodes {
                if !unique.iter().any(|seen| seen.id == node.id) {
                    unique.push(node.clone());
                }
            }
            let reversed: Vec<PlanNode> = unique.iter().rev().cloned().collect();
            let mut reversed_input = input(&reversed, &bands, drawn);
            reversed_input.budgets = budgets;
            prop_assert_eq!(&plan(&reversed_input), &forward);
            prop_assert_eq!(&plan(&planner_input), &forward);
        }

        #[test]
        fn larger_nodes_win_contested_budget(
            sizes in prop::collection::vec(1.0f64..100.0, 2..12),
            windows in 0usize..6,
        ) {
            let bands = BandThresholds { condensed: bcode_atlas_models::BandThreshold::new(0.5, 0.25), ..BandThresholds::default() };
            let nodes: Vec<PlanNode> = sizes
                .iter()
                .enumerate()
                .zip(0u32..)
                .map(|((index, size), offset)| node(index as u128, Rect::new(f64::from(offset) * 200.0, 0.0, *size, size / 2.0)))
                .collect();
            let mut planner_input = input(&nodes, &bands, camera(-10.0, -10.0, 4_000.0, 200.0, 0.5));
            planner_input.budgets = ResidencyBudgets { windows, ..ResidencyBudgets::default() };
            let planned = plan(&planner_input);
            for a in &nodes {
                for b in &nodes {
                    let (pa, pb) = (planned.nodes[&a.id], planned.nodes[&b.id]);
                    if a.rect.size().area() > b.rect.size().area() && pa.wanted == pb.wanted {
                        prop_assert!(pa.granted >= pb.granted);
                    }
                }
            }
        }
    }
}
