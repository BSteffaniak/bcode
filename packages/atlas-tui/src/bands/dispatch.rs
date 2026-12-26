//! From a band and its data to plane content: [`band_content`] and, during a crossfade,
//! [`faded_band_content`].

use bcode_atlas_models::DetailBand;
use bcode_session_models::SessionId;
use bmux_tui::blend::CellBlend;
use bmux_tui::component::{Component, ComponentRevision, Constraints, LayoutCx, LayoutNode};
use bmux_tui::geometry::Size;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Color;
use bmux_tui::text::{Line, Span};
use bmux_tui_components::plane::{ContentFrame, ItemContent, ScreenSize};

use super::data::{BandData, BandSubject};
use super::live::widgets::Faded;
use super::parts::{LineRow, Rows, find_child};
use super::plugin::{plugin_band, plugin_label_row, plugin_tone};
use super::session::{self, child_slot_id};
use super::status::session_tone;

/// One band of one item as a component: its row tree is built from the data on demand, for
/// layout and paint alike, so both use one layout.
pub struct BandBody<'a> {
    /// The band drawn.
    pub band: DetailBand,
    /// What it draws.
    pub data: BandData<'a>,
}

impl<'a> BandBody<'a> {
    fn tree(&self) -> Rows<'a> {
        let data = &self.data;
        match &data.subject {
            BandSubject::Session(session) => match self.band {
                DetailBand::Point | DetailBand::Label => session::label(session, data),
                DetailBand::Card => session::card(session, data),
                DetailBand::Outline => session::outline(session, data),
                // `Live` is drawn by `LiveBand`; until a panel has its live state, its
                // condensed transcript stands in.
                DetailBand::Condensed | DetailBand::Live => session::condensed(session, data),
            },
            BandSubject::Plugin(plugin) => plugin_band(self.band, plugin, data),
        }
    }
}

impl Component for BandBody<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.tree().layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.tree().paint(layout, cx);
    }

    fn revision(&self) -> ComponentRevision {
        self.data.revision(self.band)
    }
}

/// The one-row label of `data`, as the plane's label level draws it.
#[must_use]
pub fn label_line(data: &BandData<'_>) -> LineRow {
    match &data.subject {
        BandSubject::Session(session) => session::label_row(session, data, true),
        BandSubject::Plugin(plugin) => plugin_label_row(
            &plugin.node.presentation.at_band(DetailBand::Label),
            data.theme,
            true,
        ),
    }
}

fn paint_label(cx: &mut PaintCx<'_, '_>, frame: &ContentFrame<'_>, data: &BandData<'_>) {
    let row = label_line(data);
    let line = row.fitted(usize::from(frame.size.width));
    let faded = frame.emphasis.faded;
    let line = Line::from_spans(
        line.spans
            .into_iter()
            .map(|span| {
                let style = frame.palette.fade_style(span.style, faded);
                Span::styled(span.content, style)
            })
            .collect::<Vec<_>>(),
    );
    if frame.size.width > 0 && frame.size.height > 0 {
        cx.write_line(
            bmux_tui::paint::LocalRect::new(0, 0, frame.size.width, 1),
            &line,
        );
    }
}

/// The plane content of `data` drawn at `band`.
///
/// * The body is the band's renderer, repainted at whatever size the item has on screen
///   (readable from one cell), and is not interactive: `Live` input goes to `LiveBand`.
/// * The content declares [`BandData::revision`], so the plane records its picture once per
///   revision and size and replays it while panning.
/// * The plane's label level draws [`label_line`] instead of its pill.
/// * `Point` is the plane's dot in [`point_tone`]; the content for it is the label's.
/// * Framed unless [`BandData::framed`] is off; a framed item's title is in its frame.
#[must_use]
pub fn band_content<'a>(band: DetailBand, data: &BandData<'a>) -> ItemContent<'a> {
    faded_band_content(band, data, None)
}

/// [`band_content`] drawn through `blend` (a crossfade in progress), when given.
#[must_use]
pub fn faded_band_content<'a>(
    band: DetailBand,
    data: &BandData<'a>,
    blend: Option<CellBlend>,
) -> ItemContent<'a> {
    let data = *data;
    let body = BandBody { band, data };
    let (content, revision) = match blend {
        Some(blend) => {
            let faded = Faded { child: body, blend };
            let revision = faded.revision();
            (ItemContent::component(faded), revision)
        }
        None => (ItemContent::component(body), data.revision(band)),
    };
    content
        .revision(revision)
        .framed(data.framed)
        .readable(ScreenSize::new(1.0, 1.0))
        .interactive(false)
        .summary(move |cx, frame| paint_label(cx, frame, &data))
}

/// The colour of `data`'s point and frame dot: a session's state, a plugin node's status role.
#[must_use]
pub fn point_tone(data: &BandData<'_>) -> Color {
    match &data.subject {
        BandSubject::Session(session) => session_tone(session, data.theme),
        BandSubject::Plugin(plugin) => plugin_tone(plugin, data.theme),
    }
}

/// Where a child is drawn inside its parent's `Condensed` band.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildSlot {
    /// The child.
    pub child: SessionId,
    /// Column of the slot's left edge, in content cells at [`Self::measured`].
    pub x: u64,
    /// Row of the slot's top edge.
    pub y: u64,
    /// Width in cells.
    pub width: u64,
    /// Height in rows.
    pub height: u64,
    /// The content size the slot was measured at.
    pub measured: Size,
}

impl ChildSlot {
    /// The slot in parent panel cells: scaled from the measured content size onto a content
    /// rectangle of `content` panel cells whose top-left is at `origin` in the panel.
    #[must_use]
    pub fn in_panel(
        &self,
        origin: bcode_atlas_models::Point,
        content: bcode_atlas_models::Size,
    ) -> bcode_atlas_models::Rect {
        #[allow(clippy::cast_precision_loss)]
        let (x, y, width, height) = (
            self.x as f64,
            self.y as f64,
            self.width as f64,
            self.height as f64,
        );
        let sx = if self.measured.width == 0 {
            0.0
        } else {
            content.width / f64::from(self.measured.width)
        };
        let sy = if self.measured.height == 0 {
            0.0
        } else {
            content.height / f64::from(self.measured.height)
        };
        bcode_atlas_models::Rect::new(
            x.mul_add(sx, origin.x),
            y.mul_add(sy, origin.y),
            width * sx,
            height * sy,
        )
    }
}

/// The slots of `data`'s children in its `Condensed` band laid out at `size`.
///
/// `size` is the content rectangle's on-screen size. This is the same layout the band paints, so a nested child panel
/// placed in a slot covers exactly the slot's placeholder card. Children whose slot does not
/// fit (scrolled out of the transcript's tail) have none.
#[must_use]
pub fn condensed_child_slots(data: &BandData<'_>, size: Size) -> Vec<ChildSlot> {
    let BandSubject::Session(session) = &data.subject else {
        return Vec::new();
    };
    let body = BandBody {
        band: DetailBand::Condensed,
        data: *data,
    };
    let mut cx = LayoutCx::new();
    let layout = body.layout(Constraints::tight(size), &mut cx);
    session
        .children
        .iter()
        .filter_map(|child| {
            let (x, y, width, height) = find_child(&layout, &child_slot_id(child.data.id))?;
            (height > 0 && y < u64::from(size.height)).then(|| ChildSlot {
                child: child.data.id,
                x,
                y,
                width,
                height: height.min(u64::from(size.height) - y),
                measured: size,
            })
        })
        .collect()
}
