//! Page blocks: agent-authored HTML pages in the transcript (inline `page` fences of
//! messages and pages embedded by plugin visuals).
//!
//! A page block is one asynchronous visual slot ([`VisualSlotRequest::Page`]): host-side
//! workers load the page and lay it out at the block's width outside drawing, and accept a
//! [`PageRendering`] (the `bmux_html` layout snapshot plus rasterized islands) for the slot.
//! The block then paints the snapshot with `bmux_html_view`, so painting, link hit regions
//! and selection come from the one retained snapshot.
//!
//! * **Rows.** A block shows the accepted snapshot at its full height. Until a snapshot for
//!   the current width is accepted it reserves the rows of the last accepted snapshot (after
//!   a resize), or [`PLACEHOLDER_ROWS`] rows, and shows a placeholder. When the snapshot
//!   arrives the unit is re-measured; the transcript re-anchors on stable unit identity.
//! * **Fallback.** Pages without inline HTML, failed layouts and hosts without page
//!   rendering show the page's renderer-neutral fallback text.
//! * **Frame.** A block showing a page in its slot sits between two rules: a top rule with
//!   the page title and a bottom rule ([`paint_frame_rule`]). The rules are muted; the host
//!   repaints them in its focus style while the page holds keyboard focus. The visual slot is
//!   the page content between them, so the rows outside the slot and inside the block region
//!   are the frame.
//! * **Interaction.** The block registers one region for itself
//!   (`page:<contribution>`) and one per link (`page:<contribution>#<link index>`), clipped to
//!   the block. The host resolves them against the accepted snapshot: clicking focuses the
//!   page, links follow the host's link policy.
//! * **Streaming.** A page still being written ([`PageBlock::streaming`]) is one slot for its
//!   whole stream: every update is accepted into it, and until the latest update is laid out
//!   the block keeps showing the last accepted one (rows grow as the page grows, no placeholder
//!   flash). When the fence closes, the complete page's block keeps showing the last streamed
//!   snapshot until its own layout is accepted ([`PageBlock::new`]'s predecessor).
//! * **Resources.** A `page` fence whose external resources wait for the user's approval shows
//!   one line above its page ([`ResourcesNote`]); activating it (a click, or `a` on the unit)
//!   asks for the approval ([`parse_resources_action`]).

use std::sync::Arc;

use bcode_session_view_models::pages::PageRef;

use bmux_html_view::{HtmlView, HtmlViewOptions, HtmlViewState, PageColors};
use bmux_tui::component::ChildLayout;
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalRect,
    LogicalSize,
};
use bmux_tui::composition::TextBlock;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span, Text, TextWrap};

use super::ItemContent;
use super::markdown::{MarkdownVisual, VisualSlot, VisualSlotRequest};
use crate::layout::context::MarkdownOptions;
use crate::layout::geometry::{ItemAction, ItemGeometry, ItemHitRegion, ItemSelectionFragment};

/// Rows a page reserves before any snapshot of it was accepted.
pub const PLACEHOLDER_ROWS: u64 = 3;

/// Hit-region action prefix of page blocks.
pub const PAGE_ACTION_PREFIX: &str = "page:";

/// A laid-out page accepted for one slot.
pub use bmux_html_models::Rendering as PageRendering;

/// The action key of a page block's own region.
#[must_use]
pub fn block_action(contribution_id: &str) -> String {
    format!("{PAGE_ACTION_PREFIX}{contribution_id}")
}

/// Hit-region action prefix of a fence's waiting resources (`page-resources:<key>`).
pub const RESOURCES_ACTION_PREFIX: &str = "page-resources:";

/// The action key of a fence's waiting-resources line.
#[must_use]
pub fn resources_action(page_id: &str, source_digest: &str) -> String {
    format!(
        "{RESOURCES_ACTION_PREFIX}{}",
        bcode_session_view_models::pages::page_resources_key(page_id, source_digest)
    )
}

/// The fence (page id and sanitized-HTML digest) a waiting-resources action key names.
#[must_use]
pub fn parse_resources_action(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix(RESOURCES_ACTION_PREFIX)?.split_once('@')
}

/// The line a fence shows while its external resources wait for approval:
/// `⧉ Wants 2 external resources (cdn.jsdelivr.net) · a approve`.
#[derive(Debug, Clone)]
pub struct ResourcesNote {
    action: String,
    text: TextBlock,
}

impl ResourcesNote {
    /// The note of `state`, when resources wait.
    #[must_use]
    pub fn pending(
        state: &bcode_session_view_models::pages::PageResourcesView,
        style: Style,
    ) -> Option<Self> {
        let summary = state.pending_summary()?;
        Some(Self {
            action: resources_action(&state.page_id, &state.source_digest),
            text: TextBlock::new(Text::from_lines(vec![Line::from_spans(vec![
                Span::styled(format!("⧉ {summary} · a approve"), style),
            ])]))
            .wrap(TextWrap::Word),
        })
    }
}

impl Component for ResourcesNote {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.text.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.text.paint(layout, cx);
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::default()
    }
}

impl ItemContent for ResourcesNote {
    fn geometry(&self, layout: &LayoutNode) -> ItemGeometry {
        let mut geometry = ItemGeometry::default();
        let (width, rows) = (layout.size.width, layout.size.height);
        if rows == 0 || width == 0 {
            return geometry;
        }
        geometry.hit_regions.push(ItemHitRegion {
            rect: LogicalRect::new(0, 0, width, rows),
            action: ItemAction::Activate(self.action.clone()),
        });
        geometry.selection_fragments.push(ItemSelectionFragment {
            rows: 0..rows,
            source: None,
            rendered: true,
        });
        geometry
    }
}

/// What a page action key names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageAction<'a> {
    /// The block.
    Block {
        /// Contribution id.
        contribution_id: &'a str,
    },
    /// A link of the block's accepted snapshot.
    Link {
        /// Contribution id.
        contribution_id: &'a str,
        /// Index into the snapshot's links.
        link: u32,
    },
}

/// Parse a page action key.
#[must_use]
pub fn parse_action(key: &str) -> Option<PageAction<'_>> {
    let rest = key.strip_prefix(PAGE_ACTION_PREFIX)?;
    match rest.rsplit_once('#') {
        Some((contribution_id, link)) => Some(PageAction::Link {
            contribution_id,
            link: link.parse().ok()?,
        }),
        None => Some(PageAction::Block {
            contribution_id: rest,
        }),
    }
}

/// The contribution id of a page in a unit's document (`<document id>:page:<render key>`).
#[must_use]
pub fn contribution_id(document_id: &str, page: &PageRef) -> String {
    format!("{document_id}:page:{}", page.render_key())
}

/// The contribution id, and stream key, of the page a unit's tool request draft writes (the
/// `html` argument of a page tool while it streams). The complete page names it as its
/// predecessor.
#[must_use]
pub fn draft_stream_contribution_id(document_id: &str) -> String {
    format!("{document_id}:page-stream:draft")
}

/// The contribution id, and stream key, of a unit's `page` fence still being written
/// (`<document id>:page-stream:<fence ordinal>`). The complete page that replaces it names it
/// as its predecessor.
#[must_use]
pub fn stream_contribution_id(document_id: &str, ordinal: usize) -> String {
    format!("{document_id}:page-stream:{ordinal}")
}

/// What a block shows.
#[derive(Debug, Clone)]
enum Shown {
    /// The accepted snapshot for this width.
    Ready(PageRendering),
    /// A placeholder reserving `rows` while the page lays out.
    Pending { rows: u64 },
    /// The fallback text (with an optional notice line).
    Fallback { notice: Option<Arc<str>> },
}

/// One page block of a unit.
#[derive(Debug, Clone)]
pub struct PageBlock {
    contribution_id: String,
    page: Arc<PageRef>,
    /// The stream key of a page still being written.
    stream: Option<String>,
    /// The stream this complete page replaces.
    predecessor: Option<String>,
    width: u64,
    shown: Shown,
    graphics: bool,
    style: Style,
    muted: Style,
    slot: bool,
    fallback: TextBlock,
}

fn width_u16(width: u64) -> u16 {
    u16::try_from(width).unwrap_or(u16::MAX)
}

/// Paint one frame rule of a page block over the row `area`: `glyph` across the row and,
/// when given, `label` written after a two-cell lead (clipped to the row).
pub fn paint_frame_rule(
    cx: &mut PaintCx<'_, '_>,
    area: LocalRect,
    glyph: &str,
    label: Option<&str>,
    style: Style,
) {
    cx.fill(area, glyph, style);
    let lead = 2;
    if let Some(label) = label
        && area.width > lead
    {
        cx.write_line(
            LocalRect::new(
                area.x.saturating_add(i32::from(lead)),
                area.y,
                area.width - lead,
                area.height,
            ),
            &Line::from_spans(vec![Span::styled(format!(" {label} "), style)]),
        );
    }
}

impl PageBlock {
    /// The block of `page` at `width` under the accepted visuals of `markdown`.
    ///
    /// `predecessor` names the streaming block the page replaces (a fence that just closed):
    /// until this page's own layout is accepted, the block keeps showing the predecessor's
    /// last accepted snapshot.
    #[must_use]
    pub fn new(
        contribution_id: String,
        page: Arc<PageRef>,
        width: u64,
        markdown: &MarkdownOptions,
        (style, muted): (Style, Style),
        predecessor: Option<&str>,
    ) -> Self {
        let request = VisualSlotRequest::Page {
            page: Arc::clone(&page),
            width: width_u16(width),
        };
        let accepted = markdown.visuals.accepted(&contribution_id);
        let current = accepted.filter(|accepted| accepted.source_key == request.source_key());
        let streamed = predecessor
            .and_then(|predecessor| markdown.visuals.accepted(predecessor))
            .and_then(|accepted| match &accepted.visual {
                MarkdownVisual::Page(rendering) => Some(rendering.clone()),
                _ => None,
            });
        let slot = markdown.pages && page.html.is_some() && width > 0;
        let shown = if slot {
            match (current.map(|a| &a.visual), accepted.map(|a| &a.visual)) {
                (Some(MarkdownVisual::Page(rendering)), _) => Shown::Ready(rendering.clone()),
                (Some(MarkdownVisual::Notice(notice)), _) => Shown::Fallback {
                    notice: Some(Arc::clone(notice)),
                },
                _ if streamed.is_some() => Shown::Ready(streamed.unwrap_or_default()),
                (_, Some(MarkdownVisual::Page(previous))) => Shown::Pending {
                    rows: u64::from(previous.snapshot.rows).max(1),
                },
                _ => Shown::Pending {
                    rows: PLACEHOLDER_ROWS,
                },
            }
        } else {
            Shown::Fallback { notice: None }
        };
        let fallback = fallback_block(&page, &shown, style, muted);
        Self {
            contribution_id,
            page,
            stream: None,
            predecessor: predecessor.map(str::to_owned),
            width,
            shown,
            graphics: markdown.images,
            style,
            muted,
            slot,
            fallback,
        }
    }

    /// The block of `page`, written so far, of the stream `key` (its contribution id too) at
    /// `width`. It shows the latest accepted update of the stream until a newer one is laid
    /// out.
    #[must_use]
    pub fn streaming(
        key: String,
        page: Arc<PageRef>,
        width: u64,
        markdown: &MarkdownOptions,
        (style, muted): (Style, Style),
    ) -> Self {
        let slot = markdown.pages && page.html.is_some() && width > 0;
        let latest = slot
            .then(|| {
                let request = VisualSlotRequest::StreamingPage {
                    key: key.clone(),
                    page: Arc::clone(&page),
                    width: width_u16(width),
                };
                markdown
                    .visuals
                    .accepted(&key)
                    .filter(|accepted| request.same_stream(&accepted.source_key))
            })
            .flatten();
        let shown = match latest.map(|accepted| &accepted.visual) {
            Some(MarkdownVisual::Page(rendering)) => Shown::Ready(rendering.clone()),
            Some(MarkdownVisual::Notice(notice)) => Shown::Fallback {
                notice: Some(Arc::clone(notice)),
            },
            _ if slot => Shown::Pending {
                rows: PLACEHOLDER_ROWS,
            },
            _ => Shown::Fallback { notice: None },
        };
        let fallback = fallback_block(&page, &shown, style, muted);
        Self {
            contribution_id: key.clone(),
            page,
            stream: Some(key),
            predecessor: None,
            width,
            shown,
            graphics: markdown.images,
            style,
            muted,
            slot,
            fallback,
        }
    }

    /// Whether the block shows a laid-out page.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self.shown, Shown::Ready(_))
    }

    /// Whether the block shows its page in the slot between frame rules.
    const fn framed(&self) -> bool {
        matches!(self.shown, Shown::Ready(_) | Shown::Pending { .. })
    }

    /// The page title of the top frame rule.
    #[must_use]
    pub fn frame_title(page: &PageRef) -> String {
        format!("▤ {}", page.display_title())
    }

    fn slot_request(&self) -> Option<VisualSlotRequest> {
        self.slot.then(|| {
            self.stream.as_ref().map_or_else(
                || VisualSlotRequest::Page {
                    page: Arc::clone(&self.page),
                    width: width_u16(self.width),
                },
                |key| VisualSlotRequest::StreamingPage {
                    key: key.clone(),
                    page: Arc::clone(&self.page),
                    width: width_u16(self.width),
                },
            )
        })
    }

    fn view_options(&self) -> HtmlViewOptions {
        let mut options = HtmlViewOptions::new(self.contribution_id.clone());
        options.graphics = self.graphics;
        options.fallback_hint = Some("open the page in a browser to see it".to_owned());
        options.colors = PageColors::Author;
        options.base = self.style;
        options
    }
}

fn fallback_block(page: &PageRef, shown: &Shown, style: Style, muted: Style) -> TextBlock {
    let mut lines = Vec::new();
    match shown {
        // The title is on the frame's top rule.
        Shown::Pending { .. } => {
            lines.push(Line::from_spans(vec![Span::styled(
                "laying out page…",
                muted,
            )]));
        }
        Shown::Fallback { notice } => {
            lines.push(Line::from_spans(vec![Span::styled(
                PageBlock::frame_title(page),
                muted,
            )]));
            if let Some(notice) = notice {
                lines.push(Line::from_spans(vec![Span::styled(
                    notice.to_string(),
                    muted,
                )]));
            }
            lines.extend(
                page.fallback_text
                    .lines()
                    .map(|line| Line::from_spans(vec![Span::styled(line.to_owned(), style)])),
            );
        }
        Shown::Ready(_) => {}
    }
    TextBlock::new(Text::from_lines(lines)).wrap(TextWrap::Word)
}

impl Component for PageBlock {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let content = match &self.shown {
            Shown::Ready(rendering) => {
                let rows = u64::from(rendering.snapshot.rows).max(1);
                LayoutNode::leaf(
                    LayoutId::new("page-content"),
                    LogicalSize::new(constraints.max_width(), rows),
                )
            }
            Shown::Pending { rows } => {
                let mut node = self.fallback.layout(constraints, cx);
                node.size = LogicalSize::new(constraints.max_width(), (*rows).max(1));
                node
            }
            Shown::Fallback { .. } => return self.fallback.layout(constraints, cx),
        };
        // The page sits between its two frame rules.
        let size = constraints.constrain(LogicalSize::new(
            constraints.max_width(),
            content.size.height.saturating_add(2),
        ));
        LayoutNode::with_children(
            LayoutId::new("page-block"),
            size,
            vec![ChildLayout::new(0, 1, content)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let Some(content) = layout.children.first().filter(|_| self.framed()) else {
            self.fallback.paint(layout, cx);
            return;
        };
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        let title = Self::frame_title(&self.page);
        paint_frame_rule(
            cx,
            LocalRect::new(0, 0, width, 1),
            "─",
            Some(&title),
            self.muted,
        );
        let bottom =
            i64::try_from(content.y.saturating_add(content.node.size.height)).unwrap_or(i64::MAX);
        if layout.size.height > content.y.saturating_add(content.node.size.height) {
            paint_frame_rule(
                cx,
                LocalRect::new(0, bottom, width, 1),
                "─",
                None,
                self.muted,
            );
        }
        let offset = i64::try_from(content.y).unwrap_or(i64::MAX);
        cx.with_child_size(0, offset, content.node.size, |cx| match &self.shown {
            Shown::Ready(rendering) => {
                let state = HtmlViewState::default();
                let options = self.view_options();
                let view = HtmlView::new(&rendering.snapshot, &state, &options)
                    .with_rasters(&rendering.rasters);
                view.paint(&content.node, cx);
            }
            Shown::Pending { .. } | Shown::Fallback { .. } => {
                self.fallback.paint(&content.node, cx);
            }
        });
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::default()
    }
}

impl ItemContent for PageBlock {
    fn geometry(&self, layout: &LayoutNode) -> ItemGeometry {
        let rows = layout.size.height;
        let width = layout.size.width;
        let mut geometry = ItemGeometry::default();
        if rows == 0 || width == 0 {
            return geometry;
        }
        // The page content: between the frame rules when framed, else the whole block.
        let (top, content_rows) =
            layout
                .children
                .first()
                .filter(|_| self.framed())
                .map_or((0, rows), |content| {
                    (
                        content.y.min(rows),
                        content.node.size.height.min(rows.saturating_sub(content.y)),
                    )
                });
        let content = LogicalRect::new(0, top, width, content_rows);
        if let Some(request) = self.slot_request() {
            geometry.visual_slots.push(VisualSlot {
                contribution_id: self.contribution_id.clone(),
                rect: content,
                request,
                predecessor: self.predecessor.clone(),
            });
        }
        geometry.hit_regions.push(ItemHitRegion {
            rect: LogicalRect::new(0, 0, width, rows),
            action: ItemAction::Activate(block_action(&self.contribution_id)),
        });
        if let Shown::Ready(rendering) = &self.shown {
            for (index, link) in rendering.snapshot.links.iter().enumerate() {
                for cells in &link.rects {
                    let clipped = cells.intersection(&bmux_html_models::CellRect::new(
                        0,
                        0,
                        u32::try_from(width).unwrap_or(u32::MAX),
                        u32::try_from(content_rows).unwrap_or(u32::MAX),
                    ));
                    if clipped.is_empty() {
                        continue;
                    }
                    geometry.hit_regions.push(ItemHitRegion {
                        rect: LogicalRect::new(
                            u64::from(clipped.col),
                            top.saturating_add(u64::from(clipped.row)),
                            u64::from(clipped.width),
                            u64::from(clipped.height),
                        ),
                        action: ItemAction::Activate(format!(
                            "{}#{index}",
                            block_action(&self.contribution_id)
                        )),
                    });
                }
            }
        }
        geometry.selection_fragments.push(ItemSelectionFragment {
            rows: top..top.saturating_add(content_rows),
            source: None,
            rendered: true,
        });
        geometry
    }
}

#[cfg(test)]
mod tests;
