//! Painting a graph plane: nodes as plane items, folded clusters as summaries, edges as
//! connectors and clusters as zones, all through BMUX's [`Plane`].

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Instant;

use bcode_workflow_models::{EdgeKind, NodeStatus, StepKey};
use bmux_color::Rgb;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::plane::{
    ActivityClock, ArrangedConnector, ArrangedPlane, CardInterior, ClusterItems, ClusterSummary,
    Connector, ConnectorInk, ItemEmphasis, ItemId, ItemRole, Lineage, OverviewEmphasis, Plane,
    PlaneEditor, PlaneInputContext, PlaneItem, PlaneItems, PlaneOptions, blend,
};

use super::{GraphModel, GraphView};
use crate::styles::{Styles, status_glyph};

/// What one paint of a plane needs besides the view.
#[derive(Debug, Clone, Copy)]
pub struct PlanePaintRequest<'a> {
    /// Where to paint, in the paint context's (screen) coordinates.
    pub viewport: Rect,
    /// Styles.
    pub styles: &'a Styles,
    /// The frame's instant (motion and pulse).
    pub now: Instant,
    /// Hit region prefix: items register `{prefix}.item.{id}`.
    pub prefix: &'a str,
    /// The editor whose ports and connection band to draw, when editing.
    pub editor: Option<&'a PlaneEditor>,
}

/// The nodes of one frame, as plane items.
struct Scene<'a> {
    model: &'a GraphModel,
    plane: &'a ArrangedPlane<StepKey, StepKey>,
    running: &'a BTreeMap<StepKey, Instant>,
    activity: ActivityClock,
    trace: bool,
    styles: &'a Styles,
    lineage: &'a Lineage,
    selected: Option<ItemId>,
    hover: Option<ItemId>,
    now: Instant,
}

impl Scene<'_> {
    fn role(&self, id: ItemId) -> ItemRole {
        if Some(id) == self.selected {
            ItemRole::Selected
        } else if Some(id) == self.hover {
            ItemRole::Hovered
        } else {
            self.lineage.role(id)
        }
    }

    fn faded(&self, id: ItemId) -> bool {
        self.trace && self.selected.is_some() && self.role(id) == ItemRole::Other
    }

    /// The node's status ink (a step blocked on a person in the warning ink); running nodes
    /// pulse toward the canvas.
    fn ink(&self, key: &StepKey, status: NodeStatus) -> Color {
        if self.model.blocked(key).is_some() {
            return self.styles.blocked_ink();
        }
        let base = self.styles.status_ink(status);
        self.running.get(key).copied().map_or(base, |since| {
            self.activity
                .tone(base, self.styles.canvas(), 0.55, since, self.now)
        })
    }
}

impl PlaneItems for Scene<'_> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let placed = self.plane.placement(id)?;
        let node = self.model.node(&placed.id)?;
        // A step blocked on a person carries the marker in its label, so it shows at every
        // zoom, including the compact one that draws no status row.
        let label = if self.model.blocked(&node.step_key).is_some() {
            Cow::Owned(format!("⚠ {}", node.label))
        } else {
            Cow::Borrowed(node.label.as_str())
        };
        let mut item = PlaneItem::new(id, placed.rect, label);
        item.expanded_label = Some(Cow::Borrowed(node.step_key.as_str()));
        item.tone = self.ink(&node.step_key, node.status);
        item.degree = placed.degree;
        let hovered = self.hover == Some(id);
        item.emphasis = ItemEmphasis {
            role: self.role(id),
            hovered,
            faded: self.faded(id),
            folded: placed.folded,
            tone_border: self.model.blocked(&node.step_key).is_some()
                || matches!(
                    node.status,
                    NodeStatus::Running
                        | NodeStatus::Waiting
                        | NodeStatus::Failed
                        | NodeStatus::Faulted
                ),
        };
        Some(item)
    }

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        let Some(node) = self
            .plane
            .placement(id)
            .and_then(|placed| self.model.node(&placed.id))
        else {
            return Vec::new();
        };
        let palette = &self.styles.plane.palette;
        let bg = interior.background;
        let on_card = |style: Style| {
            let style = palette.fade_style(style, interior.emphasis.faded);
            style.bg(bg)
        };
        let name = if interior.emphasis.hovered {
            node.step_key.as_str()
        } else {
            node.label.as_str()
        };
        let mut detail = node.kind.clone();
        if node.attempt > 0 {
            let _ = write!(detail, " · attempt {}", node.attempt + 1);
        }
        if node.restarts > 0 {
            let _ = write!(detail, " · restarted {}×", node.restarts);
        }
        if node.abort_requested {
            detail.push_str(" · aborting");
        }
        let blocked = self.model.blocked(&node.step_key);
        let mut first = Vec::new();
        if blocked.is_some() {
            first.push(Span::styled(
                "⚠ ",
                on_card(
                    Style::new()
                        .fg(self.styles.blocked_ink())
                        .add_modifier(Modifier::BOLD),
                ),
            ));
        }
        first.push(Span::styled(
            name.to_owned(),
            on_card(self.styles.text().add_modifier(Modifier::BOLD)),
        ));
        vec![
            Line::from_spans(first),
            Line::from_spans(vec![Span::styled(
                blocked.map_or_else(
                    || format!("{} {}", status_glyph(node.status), node.status.as_str()),
                    |wait| format!("⚠ {}", wait.needs()),
                ),
                on_card(Style::new().fg(self.ink(&node.step_key, node.status))),
            )]),
            Line::from_spans(vec![Span::styled(detail, on_card(self.styles.muted()))]),
        ]
    }

    fn overview_emphasis(&self, id: ItemId) -> OverviewEmphasis {
        self.role(id).overview_emphasis()
    }

    fn overview_tone(&self, id: ItemId) -> Option<Color> {
        let placed = self.plane.placement(id)?;
        self.model.node(&placed.id).map(|node| {
            if self.model.blocked(&node.step_key).is_some() {
                self.styles.blocked_ink()
            } else {
                self.styles.status_ink(node.status)
            }
        })
    }
}

/// A folded cluster's summary: its producing step's name, member count, and members per
/// status in each status's ink.
fn cluster_summary<'a>(model: &GraphModel, key: &StepKey, styles: &Styles) -> ClusterSummary<'a> {
    let name = model
        .node(key)
        .map_or_else(|| key.to_string(), |node| node.label.clone());
    let Some(cluster) = model.cluster(key) else {
        return ClusterSummary::new(name, 0);
    };
    let count = cluster.members.len();
    let worst = cluster
        .summary
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(status, _)| *status)
        .max_by_key(|status| attention(*status))
        .unwrap_or(NodeStatus::Planned);
    let breakdown = cluster
        .summary
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(status, n)| {
            (
                usize::try_from(*n).unwrap_or(usize::MAX),
                styles.status_ink(*status),
            )
        })
        .collect();
    let status = cluster
        .summary
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(status, n)| format!("{n} {}", status.as_str()))
        .collect::<Vec<_>>()
        .join(" · ");
    ClusterSummary::new(name, count)
        .status(status)
        .ink(styles.status_ink(worst))
        .breakdown(breakdown)
}

/// How much a status needs attention, for a folded cluster's ink.
const fn attention(status: NodeStatus) -> u8 {
    match status {
        NodeStatus::Failed | NodeStatus::Faulted => 9,
        NodeStatus::Waiting => 8,
        NodeStatus::Running | NodeStatus::Completing => 7,
        NodeStatus::Sleeping => 6,
        NodeStatus::Aborted | NodeStatus::Orphaned => 5,
        NodeStatus::Pending => 4,
        NodeStatus::Completed => 3,
        NodeStatus::Planned => 2,
        NodeStatus::Skipped => 1,
    }
}

fn rgb(color: Color) -> Rgb {
    color.approximate_rgb().unwrap_or(Rgb::new(128, 128, 128))
}

/// The ink of an edge: the selection's lineage first, then the hovered node's edges, then
/// live state (into a running node, out of a failed one), ownership edges faint.
fn edge_ink(
    scene: &Scene<'_>,
    owns: &BTreeSet<(ItemId, ItemId)>,
    from: ItemId,
    to: ItemId,
) -> ConnectorInk {
    let palette = &scene.styles.plane.palette;
    let lineage = scene.lineage;
    let sel = scene.selected;
    if sel == Some(to) || (lineage.upstream.contains(&from) && lineage.upstream.contains(&to)) {
        return ConnectorInk::new(if sel == Some(to) { 9 } else { 6 }, rgb(palette.upstream));
    }
    if sel == Some(from) || (lineage.downstream.contains(&from) && lineage.downstream.contains(&to))
    {
        return ConnectorInk::new(
            if sel == Some(from) { 9 } else { 6 },
            rgb(palette.downstream),
        );
    }
    if scene.hover == Some(from) || scene.hover == Some(to) {
        return ConnectorInk::new(5, rgb(palette.text));
    }
    let fade = if scene.trace && sel.is_some() {
        0.7
    } else {
        0.0
    };
    if owns.contains(&(from, to)) {
        return ConnectorInk::new(1, rgb(blend(palette.border, palette.canvas, 0.4))).faded(fade);
    }
    let status = |id: ItemId| {
        scene
            .plane
            .placement(id)
            .and_then(|placed| scene.model.node(&placed.id))
            .map(|node| node.status)
    };
    let base = blend(palette.border, palette.muted, 0.35);
    let ink = match (status(from), status(to)) {
        (Some(NodeStatus::Failed | NodeStatus::Faulted), _) => ConnectorInk::new(
            3,
            rgb(blend(
                base,
                scene.styles.status_ink(NodeStatus::Failed),
                0.55,
            )),
        ),
        (_, Some(NodeStatus::Running)) => ConnectorInk::new(
            3,
            rgb(blend(
                base,
                scene.styles.status_ink(NodeStatus::Running),
                0.5,
            )),
        ),
        _ => ConnectorInk::new(2, rgb(base)),
    };
    ink.faded(fade)
}

impl GraphView {
    /// Paint the plane into `request.viewport` and keep what was drawn for input.
    // One pass in draw order (index, items, zones, connectors, paint, editor, write-back)
    // reads best as one function.
    #[allow(clippy::too_many_lines)]
    pub fn paint(&mut self, cx: &mut PaintCx<'_, '_>, request: PlanePaintRequest<'_>) {
        let framing = self.take_framing();
        let selected = self.selected_item();
        let PlanePaintRequest {
            viewport,
            styles,
            now,
            prefix,
            editor,
        } = request;
        let Self {
            model,
            plane,
            state,
            scratch,
            transitions,
            controller,
            lineage,
            running_since,
            activity,
            trace,
            ..
        } = self;
        let Some(plane) = plane.as_ref() else {
            return;
        };
        let animating = transitions.is_animating(now);
        let drawn = if animating {
            transitions.index(now)
        } else {
            plane.index.clone()
        };
        let owns: BTreeSet<(ItemId, ItemId)> = model
            .graph
            .iter()
            .flat_map(|graph| graph.edges.iter())
            .filter(|edge| edge.kind == EdgeKind::Owns)
            .filter_map(|edge| Some((plane.item_of(&edge.from)?, plane.item_of(&edge.to)?)))
            .collect();
        let scene = Scene {
            model,
            plane,
            running: running_since,
            activity: *activity,
            trace: *trace,
            styles,
            lineage,
            selected,
            hover: controller.hover(),
            now,
        };
        let clusters: BTreeMap<ItemId, ClusterSummary<'static>> = plane.clusters(|_, fold| {
            fold.zone.last().map_or_else(
                || ClusterSummary::new("cluster", fold.members.len()),
                |key| cluster_summary(model, key, styles),
            )
        });
        let clustered = ClusterItems::new(&scene, &clusters, styles.cluster);
        let moving = transitions.items(&clustered, styles.canvas(), now);
        let zones = plane.zones(|zone| {
            zone.path.last().map_or(Cow::Borrowed(""), |key| {
                let kind = model.cluster(key).map_or("", |c| c.kind.as_str());
                let label = model.node(key).map_or(key.as_str(), |n| n.label.as_str());
                Cow::Owned(format!("{kind} {label}"))
            })
        });
        let bent: Vec<(Vec<(f64, f64)>, &ArrangedConnector)> = if animating {
            plane
                .routes()
                .iter()
                .map(|route| {
                    (
                        transitions.route(&route.points, route.from, route.to, now),
                        route,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let bent_connectors: Vec<Connector<'_>> = bent
            .iter()
            .map(|(points, route)| {
                Connector::new(
                    points,
                    transitions.bounds(route.from, now).unwrap_or(route.source),
                    transitions.bounds(route.to, now).unwrap_or(route.target),
                    edge_ink(&scene, &owns, route.from, route.to),
                )
            })
            .collect();
        let source = plane.connector_source(|route: &ArrangedConnector| {
            edge_ink(&scene, &owns, route.from, route.to)
        });
        let mut plane_paint = Plane::new(&moving, &drawn, styles.plane)
            .zones(&zones)
            .options(plane.options_from(PlaneOptions::DEFAULT))
            .bounds(plane.bounds)
            .hit_prefix(prefix)
            .dragging(controller.is_pressed())
            .grabbing(
                controller
                    .gesture()
                    .is_some_and(|g| g.item.is_none() && !g.modifiers.ctrl),
            );
        plane_paint = if animating {
            plane_paint.connectors(&bent_connectors)
        } else {
            plane_paint.connector_source(&source)
        };
        plane_paint = if framing {
            plane_paint.frame_initially(selected)
        } else {
            plane_paint.keep_in_view(selected)
        };
        let painted = plane_paint.paint_with_scratch(cx, state, viewport, scratch);
        if let Some(editor) = editor {
            let context = PlaneInputContext::new(&drawn)
                .overview(painted.overview.as_ref())
                .selected(selected)
                .expanded(&painted.expanded);
            editor.paint(
                cx,
                state,
                &context,
                controller.hover(),
                &styles.editor,
                prefix,
            );
        }
        self.write_back(drawn, painted.expanded, painted.overview);
    }
}
