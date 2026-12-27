//! Complete plugin visual output: rows with their source correspondence, item-local images
//! and action regions, accepted atomically by the host.

use std::collections::{BTreeMap, BTreeSet};

use bcode_plugin_models::tui_selection::PluginTuiSelectionRow;
use bcode_plugin_models::tui_visual::TuiVisualAnchor;
use bmux_tui::image::ImagePlacement;
use bmux_tui::prelude::Line;

use super::action::{MAX_VISUAL_ACTIONS, VisualAction, VisualActionRegion};

/// Most rows one plugin visual may retain.
pub const MAX_VISUAL_ROWS: usize = 8192;
/// Most text bytes of all rows (and, separately, of all selection rows) of one visual.
pub const MAX_VISUAL_TEXT_BYTES: usize = 256 * 1024;
/// Most images one plugin visual may place.
pub const MAX_VISUAL_IMAGES: usize = 32;
/// Most payload bytes (PNG data or raw pixels) of all images of one plugin visual.
pub const MAX_VISUAL_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Adapter rows and the correspondence captured with this exact projection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VisualRows {
    /// Styled rows, one terminal row each; hosts clip them and never reflow them.
    pub rows: Vec<Line>,
    /// Adapter-owned content correspondence (content keys and source ranges) by row.
    pub anchors: Vec<TuiVisualAnchor>,
    /// Source text and cell geometry of rows that copy their source, by row.
    pub selection: BTreeMap<usize, PluginTuiSelectionRow>,
}

impl VisualRows {
    /// Rows without correspondence.
    #[must_use]
    pub const fn rendered(rows: Vec<Line>) -> Self {
        Self {
            rows,
            anchors: Vec::new(),
            selection: BTreeMap::new(),
        }
    }

    /// Rows with adapter anchors.
    #[must_use]
    pub const fn anchored(rows: Vec<Line>, anchors: Vec<TuiVisualAnchor>) -> Self {
        Self {
            rows,
            anchors,
            selection: BTreeMap::new(),
        }
    }

    /// Number of rows.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether there are no rows.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Whether the rows, anchors and selection rows are bounded and consistent.
    #[must_use]
    pub fn supported(&self) -> bool {
        if self.rows.len() > MAX_VISUAL_ROWS
            || bcode_plugin_models::tui_visual::validate_visual_anchors(
                &self.anchors,
                self.rows.len(),
            )
            .is_err()
        {
            return false;
        }
        let bytes = self
            .rows
            .iter()
            .flat_map(|line| &line.spans)
            .try_fold(0usize, |sum, span| sum.checked_add(span.content.len()));
        if bytes.is_none_or(|bytes| bytes > MAX_VISUAL_TEXT_BYTES) {
            return false;
        }
        self.selection.keys().all(|row| *row < self.rows.len())
            && self.selection.values().all(PluginTuiSelectionRow::is_valid)
            && self
                .selection
                .values()
                .map(|row| row.text.len())
                .sum::<usize>()
                <= MAX_VISUAL_TEXT_BYTES
    }
}

impl From<Vec<Line>> for VisualRows {
    fn from(rows: Vec<Line>) -> Self {
        Self::rendered(rows)
    }
}

/// Whether `images` are bounded, frame-scoped, uniquely keyed placements that lie inside a
/// `width` by `rows` visual and are not pre-clipped.
#[must_use]
pub fn images_supported(images: &[ImagePlacement], width: u16, rows: usize) -> bool {
    use bmux_tui::image::{ImageLifecycle, ImagePayload, ImagePixelFormat};
    if images.len() > MAX_VISUAL_IMAGES {
        return false;
    }
    let mut keys = BTreeSet::new();
    let mut bytes = 0usize;
    images.iter().all(|image| {
        let (payload, w, h, valid) = match &image.payload {
            ImagePayload::Png {
                bytes,
                width,
                height,
            } => (bytes, *width, *height, true),
            ImagePayload::Pixels {
                bytes,
                width,
                height,
                format,
            } => {
                // Every format but RGB has four channels, those of a newer BMUX included. Not a
                // match: its wildcard would stand for one variant where there are only two.
                let channels = if *format == ImagePixelFormat::Rgb8 {
                    3usize
                } else {
                    4usize
                };
                let expected = usize::try_from(*width)
                    .ok()
                    .and_then(|w| usize::try_from(*height).ok().and_then(|h| w.checked_mul(h)))
                    .and_then(|n| n.checked_mul(channels));
                (bytes, *width, *height, expected == Some(bytes.len()))
            }
        };
        bytes = bytes.saturating_add(payload.len());
        valid
            && w > 0
            && h > 0
            && w <= 4096
            && h <= 4096
            && !payload.is_empty()
            && bytes <= MAX_VISUAL_IMAGE_BYTES
            && !image.key.as_str().is_empty()
            && image.key.as_str().len() <= 512
            && keys.insert(image.key.clone())
            && image.lifecycle == ImageLifecycle::Frame
            && image.allocation.is_none()
            && !image.destination.is_empty()
            && image.destination.right() <= width
            && usize::from(image.destination.bottom()) <= rows
            && image.clip == image.destination
    })
}

/// Complete producer output, accepted atomically with source geometry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortableVisualOutput {
    /// Rows and their original source mappings/anchors, never server-made cells.
    pub rows: VisualRows,
    /// Adapter-local image geometry captured with the rows.
    pub images: Vec<ImagePlacement>,
    /// Narrow intents only; registering an adapter does not authorize execution.
    pub actions: Vec<VisualActionRegion>,
}

impl PortableVisualOutput {
    /// Whether the rows, images and actions are bounded and lie inside a `width`-cell visual.
    #[must_use]
    pub fn supported(&self, width: u16) -> bool {
        self.rows.supported()
            && images_supported(&self.images, width, self.rows.len())
            && super::action::supported(&self.actions, width, self.rows.len())
    }

    /// Attach copy intents from the exact retained source-cell geometry: each copies the source
    /// its rows show. Raster text is never used as copy authority. Rows without mapped cells are
    /// inert.
    ///
    /// An action covers one row. A visual with more rows than [`MAX_VISUAL_ACTIONS`] leaves room
    /// for has actions of several rows, so that it stays supported and all of it can be copied.
    #[must_use]
    pub fn with_source_copy_actions(mut self) -> Self {
        let rows = self
            .rows
            .selection
            .iter()
            .filter_map(|(row, source)| CopiedRow::new(*row, source))
            .collect::<Vec<_>>();
        let room = MAX_VISUAL_ACTIONS.saturating_sub(self.actions.len());
        if room == 0 {
            return self;
        }
        for group in rows.chunks(rows.len().div_ceil(room).max(1)) {
            let [first, .., last] = group else {
                self.actions.extend(
                    group
                        .first()
                        .map(|row| row.action(row, row.text.to_owned())),
                );
                continue;
            };
            let mut text = first.text.to_owned();
            for pair in group.windows(2) {
                let [above, below] = pair else { continue };
                // A wrapped line goes on without a break; rows between the two are blank lines.
                if !above.continues_in(below) {
                    text.extend(std::iter::repeat_n('\n', usize::from(below.y - above.y)));
                }
                text.push_str(below.text);
            }
            let left = group.iter().map(|row| row.left).min();
            let right = group.iter().map(|row| row.right).max();
            let bounds = CopiedRow {
                left: left.unwrap_or(first.left),
                right: right.unwrap_or(first.right),
                ..*first
            };
            self.actions.push(bounds.action(last, text));
        }
        self
    }
}

/// The mapped cells of one row and the source they show.
#[derive(Clone, Copy)]
struct CopiedRow<'a> {
    y: u16,
    left: u16,
    right: u16,
    identity: &'a str,
    start: usize,
    end: usize,
    text: &'a str,
}

impl<'a> CopiedRow<'a> {
    fn new(row: usize, source: &'a PluginTuiSelectionRow) -> Option<Self> {
        if !source.is_valid() {
            return None;
        }
        let cells = || source.cells.iter().filter(|cell| !cell.bytes.is_empty());
        let start = cells().map(|cell| cell.bytes.start).min()?;
        let end = cells().map(|cell| cell.bytes.end).max()?;
        Some(Self {
            y: u16::try_from(row).ok()?,
            left: cells().map(|cell| cell.column).min()?,
            right: cells().map(|cell| cell.column + cell.width).max()?,
            identity: &source.identity,
            start,
            end,
            text: source
                .text
                .get(start - source.byte_start..end - source.byte_start)?,
        })
    }

    fn continues_in(&self, below: &Self) -> bool {
        (self.identity, self.end) == (below.identity, below.start)
    }

    /// The action that copies `text` from this row to `last`.
    fn action(&self, last: &Self, text: String) -> VisualActionRegion {
        VisualActionRegion {
            id: format!("copy:{}", self.y),
            area: bmux_tui::geometry::Rect::new(
                self.left,
                self.y,
                self.right - self.left,
                last.y - self.y + 1,
            ),
            action: VisualAction::Copy(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_models::tui_selection::PluginTuiSelectionCell;

    /// `rows` rows that show `text` after a two-cell prefix.
    fn copied(rows: usize, text: &str) -> PortableVisualOutput {
        let selection = (0..rows)
            .map(|row| {
                let byte_start = row * text.len();
                let cells = text
                    .char_indices()
                    .enumerate()
                    .map(|(column, (byte, character))| PluginTuiSelectionCell {
                        column: u16::try_from(column + 2).unwrap(),
                        width: 1,
                        bytes: byte_start + byte..byte_start + byte + character.len_utf8(),
                    })
                    .collect();
                (
                    row,
                    PluginTuiSelectionRow {
                        identity: "output".into(),
                        byte_start,
                        text: text.into(),
                        cells,
                        revision: 1,
                    },
                )
            })
            .collect();
        PortableVisualOutput {
            rows: VisualRows {
                rows: vec![Line::from(format!("> {text}")); rows],
                anchors: Vec::new(),
                selection,
            },
            ..PortableVisualOutput::default()
        }
        .with_source_copy_actions()
    }

    #[test]
    fn a_row_is_one_action_that_copies_the_source_it_shows() {
        let output = copied(2, "é = 1");
        assert_eq!(output.actions.len(), 2);
        for (row, action) in (0..).zip(&output.actions) {
            assert_eq!(action.area, bmux_tui::geometry::Rect::new(2, row, 5, 1));
            assert_eq!(action.action, VisualAction::Copy("é = 1".into()));
        }
    }

    #[test]
    fn large_output_stays_supported_and_all_of_it_can_be_copied() {
        for rows in [MAX_VISUAL_ACTIONS, MAX_VISUAL_ACTIONS + 1, 2000] {
            let output = copied(rows, "output");
            assert!(output.supported(80), "{rows}");
            let mut next = 0;
            for action in &output.actions {
                assert_eq!(action.area.y, next, "{rows}");
                next = action.area.bottom();
                // The rows of this source continue one another.
                assert_eq!(
                    action.action,
                    VisualAction::Copy("output".repeat(usize::from(action.area.height)))
                );
            }
            assert_eq!(usize::from(next), rows);
        }
    }

    #[test]
    fn grouped_rows_keep_line_breaks_and_blank_lines() {
        let row = |y, start, end, text| CopiedRow {
            y,
            left: 0,
            right: 1,
            identity: "output",
            start,
            end,
            text,
        };
        assert!(row(0, 0, 1, "a").continues_in(&row(1, 1, 2, "b")));
        assert!(!row(0, 0, 1, "a").continues_in(&row(1, 2, 3, "b")));
        let mut output = copied(MAX_VISUAL_ACTIONS * 3, "x");
        // Lines of one character and a newline each; the second one is blank.
        output.actions.clear();
        output.rows.selection.remove(&1);
        for (row, source) in &mut output.rows.selection {
            source.byte_start = row * 2;
            source.cells[0].bytes = row * 2..row * 2 + 1;
        }
        let output = output.with_source_copy_actions();
        assert!(output.supported(80));
        assert_eq!(
            output.actions[0].action,
            VisualAction::Copy("x\n\nx\nx".into())
        );
        assert_eq!(output.actions[0].area.height, 4);
    }
}
