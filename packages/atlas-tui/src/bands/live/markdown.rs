//! Markdown bodies measured once per width and painted from the measured rows.
//!
//! BMUX's Markdown renderer owns parsing, wrapping and measurement. Atlas renders a body at the
//! width its layout grants, retains those rows with the item's key and revision, and paints
//! exactly those rows: nothing is rewrapped after measurement.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use bmux_markdown::{MarkdownRenderOptions, MarkdownStreamingRenderState, MarkdownTheme};
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::selection::painted_text_fragments;
use bmux_tui::text::Line;

/// Rows of one rendered Markdown body.
#[derive(Debug)]
struct Rendered {
    revision: u64,
    width: u64,
    rows: Rc<Vec<Line>>,
    /// Incremental state for a streaming body; empty once it finished.
    streaming: Option<MarkdownStreamingRenderState>,
}

/// Rendered Markdown rows keyed by transcript item.
///
/// One entry per resident item at the width it was last laid out at; [`Self::retain`] drops
/// entries of items that left the resident window, so the cache stays bounded by the window.
#[derive(Debug, Default)]
pub struct MarkdownCache {
    entries: BTreeMap<String, Rendered>,
}

impl MarkdownCache {
    /// The rows of `source` (item `key` at `revision`) at `width` cells, rendering them when
    /// the cached rows are of another revision or width. Changes to `source`, `streaming` or
    /// `theme` alone are not noticed.
    pub fn rows(
        &mut self,
        key: &str,
        revision: u64,
        width: u64,
        source: &str,
        streaming: bool,
        theme: MarkdownTheme,
    ) -> Rc<Vec<Line>> {
        if let Some(entry) = self.entries.get(key)
            && entry.revision == revision
            && entry.width == width
        {
            return Rc::clone(&entry.rows);
        }
        let options = MarkdownRenderOptions {
            width: u16::try_from(width).unwrap_or(u16::MAX),
            theme,
            streaming,
            ..MarkdownRenderOptions::default()
        }
        .with_document_id(key.to_owned());
        let previous = self.entries.remove(key);
        let (rows, state) = if streaming {
            let mut state = previous
                .and_then(|entry| entry.streaming)
                .unwrap_or_default();
            let rows = state.render(source, &options).lines;
            (rows, Some(state))
        } else {
            (bmux_markdown::render_markdown(source, &options).lines, None)
        };
        let rows = Rc::new(rows);
        self.entries.insert(
            key.to_owned(),
            Rendered {
                revision,
                width,
                rows: Rc::clone(&rows),
                streaming: state,
            },
        );
        rows
    }

    /// Keep only the entries whose key `keep` accepts.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.entries.retain(|key, _| keep(key));
    }

    /// Number of retained bodies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A Markdown body: as tall as its rows at the width it is laid out to.
pub struct MarkdownBody<'a> {
    pub key: &'a str,
    pub revision: u64,
    pub source: &'a str,
    pub streaming: bool,
    pub theme: MarkdownTheme,
    pub cache: &'a RefCell<MarkdownCache>,
    /// Where its painted rows register as selectable text, if anywhere.
    pub select: Option<Selectable<'a>>,
}

/// Where painted text registers as selectable: a selection scope, the content order of its
/// first row, and the text each content stands for (read back to copy a selection).
#[derive(Clone, Copy)]
pub struct Selectable<'a> {
    /// The selection scope.
    pub scope: &'a str,
    /// Content order of the first row.
    pub order: u64,
    /// Content id → its text, filled as rows are painted.
    pub texts: &'a RefCell<BTreeMap<String, String>>,
}

impl Selectable<'_> {
    /// Register painted row `row` (`text`, `width` cells wide at local row `row`) as content
    /// `{key}#{row}`.
    pub fn row(&self, cx: &mut PaintCx<'_, '_>, key: &str, row: u16, width: u16, text: String) {
        let content = format!("{key}#{row}");
        for fragment in painted_text_fragments(
            self.scope,
            content.as_str(),
            Rect::new(0, row, width, 1),
            self.order + u64::from(row),
            &text,
            0,
            0,
        ) {
            cx.push_selection_fragment(fragment);
        }
        self.texts.borrow_mut().insert(content, text);
    }
}

impl MarkdownBody<'_> {
    fn rows(&self, width: u64) -> Rc<Vec<Line>> {
        self.cache.borrow_mut().rows(
            self.key,
            self.revision,
            width,
            self.source,
            self.streaming,
            self.theme,
        )
    }
}

impl Component for MarkdownBody<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let width = constraints.max_width();
        // A zero-width body shows nothing; it does not pretend to have rows.
        let height = if width == 0 {
            0
        } else {
            u64::try_from(self.rows(width).len()).unwrap_or(u64::MAX)
        };
        LayoutNode::leaf(
            LayoutId::new(format!("atlas.markdown.{}", self.key)),
            constraints.constrain(LogicalSize::new(width, height)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = layout.size.width;
        if width == 0 {
            return;
        }
        let rows = self.rows(width);
        let cells = u16::try_from(width).unwrap_or(u16::MAX);
        for (row, line) in rows
            .iter()
            .enumerate()
            .take(usize::try_from(layout.size.height).unwrap_or(usize::MAX))
        {
            cx.write_line(
                LocalRect::new(0, i64::try_from(row).unwrap_or(i64::MAX), cells, 1),
                line,
            );
            if let (Some(select), Ok(row)) = (self.select, u16::try_from(row)) {
                select.row(cx, self.key, row, cells, line.plain_text());
            }
        }
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(self.revision, self.revision)
    }
}
