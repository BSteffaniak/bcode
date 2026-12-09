//! The active citation's raised card on diff rows (see [`crate::guide::lift`]).
//!
//! The card is composed from the rows the document already has, without painting over any of
//! their content:
//!
//! * Each lifted diff row is laid out with a BMUX column inset ([`DiffColumnInset`]) the size of
//!   the card's edges, so its gutter, text and lane move inward and the inset cells take the
//!   card's side edges and shadow column ([`RaisedCard::sides`]). In a side-by-side row only the
//!   cited side's column is inset; the split between sides stays, so the other side and the
//!   rows around stay aligned.
//! * The first lifted row of a run carries the card's top edge (number and section title) as a
//!   row of its own above its content, and the last carries the bottom edge and the shadow row
//!   below. They are rows of the item, measured by [`RowContext::height`] like the rest, so the
//!   list's geometry, scrolling and anchoring see them; actions, selection runs and search
//!   highlights are shifted below the top edge, so every hit and selected cell stays on the
//!   text it names.
//! * Rows between lifted rows without a line on the cited side (a removed line inside a cited
//!   new-side range of a unified diff, an added-only pair inside an old-side range) are inside
//!   the card too.
//! * When the column is too narrow for the inset, BMUX grants none and the card has no edges:
//!   only its surface and the fade around it show.
//!
//! Motion is paint-only: the cached rows hold the card at full height, and painting moves the
//! surface tint, the edges, the shadow and the surrounding fade by how far the card is raised,
//! so a rise or settle never re-lays out a row.

use super::{ItemRows, RowContext};
use crate::guide::LiftTarget;
use crate::theme::ReviewTheme;
use bcode_code_review::document::{FileKey, ReviewItem};
use bcode_code_review_models::ReviewLineSide;
use bmux_tui::blend::CellBlend;
use bmux_tui::chrome::BorderSet;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::raised_card::{CardRow, RaisedCard};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::diff_viewer::{DiffColumnInset, DiffRowOptions, DiffSourceSide};
use std::ops::Range;

/// Items at most scanned across rows without a line on the cited side.
const MAX_GAP_SCAN: usize = 256;

/// What rows paint of the raised card this frame.
#[derive(Debug, Clone, Copy)]
pub struct RowLift<'a> {
    /// The lifted lines.
    pub target: &'a LiftTarget,
    /// How far the card is raised (0 flat, 1 raised).
    pub raise: f64,
    /// Identifies the card's rows.
    pub revision: u64,
}

/// The column of a row that lifts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiftColumn {
    /// The one column of a unified row.
    Unified,
    /// One side of a side-by-side row.
    Side(DiffSourceSide),
}

/// How a diff row takes part in the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiftRole {
    /// The column that lifts.
    pub column: LiftColumn,
    /// The first row of a run of lifted rows: it carries the top edge.
    pub first: bool,
    /// The last row of a run: it carries the bottom edge and the shadow.
    pub last: bool,
}

impl LiftRole {
    /// A stamp of this role for row caches.
    #[must_use]
    pub const fn stamp(self) -> u64 {
        let column = match self.column {
            LiftColumn::Unified => 1,
            LiftColumn::Side(DiffSourceSide::Old) => 2,
            LiftColumn::Side(DiffSourceSide::New) => 3,
        };
        (column << 2) | ((self.first as u64) << 1) | self.last as u64
    }
}

/// Where a lifted item's card sits in its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemLift {
    /// Rows above the content (the top edge).
    pub top: u16,
    /// Content rows.
    pub content: u16,
    /// Rows below the content (the bottom edge and the shadow).
    pub bottom: u16,
    /// Cells of the lifted column, edges and shadow included.
    pub cells: Range<u16>,
    /// Whether the card has edges here (the column had room for them).
    pub framed: bool,
    /// Whether the card casts a shadow (its last cell column and last row).
    pub shadow: bool,
    /// Cells of the other side of a side-by-side row.
    pub other: Option<Range<u16>>,
}

/// Whether an item shows a line on the cited side, and whether the card lifts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    /// A diff row whose cited-side line the card lifts.
    In,
    /// A diff row with no line on the cited side.
    Gap,
    /// Anything else.
    Out,
}

const fn side_of(side: ReviewLineSide) -> DiffSourceSide {
    match side {
        ReviewLineSide::Old => DiffSourceSide::Old,
        ReviewLineSide::New => DiffSourceSide::New,
    }
}

impl RowContext<'_> {
    fn presence(&self, lift: &RowLift<'_>, index: usize) -> Presence {
        let Some(marks) = self.guide else {
            return Presence::Out;
        };
        let target = lift.target;
        let (file, line): (&FileKey, Option<u32>) = match self.doc.item(index) {
            Some(ReviewItem::Line(line)) => (
                &line.file,
                match target.side {
                    ReviewLineSide::Old => line.old_line,
                    ReviewLineSide::New => line.new_line,
                },
            ),
            Some(ReviewItem::LinePair(pair)) => (
                &pair.file,
                match target.side {
                    ReviewLineSide::Old => pair.old.as_ref(),
                    ReviewLineSide::New => pair.new.as_ref(),
                }
                .map(|side| side.line),
            ),
            _ => return Presence::Out,
        };
        if !target.in_file(marks, file) {
            return Presence::Out;
        }
        match line {
            None => Presence::Gap,
            Some(line) if target.lifts(marks, file, target.side, line) => Presence::In,
            Some(_) => Presence::Out,
        }
    }

    /// Whether the card lifts the item at `index`: a diff row whose cited-side line it lifts,
    /// or a row without a line on that side between two such rows.
    fn lifted(&self, lift: &RowLift<'_>, index: usize) -> bool {
        match self.presence(lift, index) {
            Presence::In => true,
            Presence::Out => false,
            Presence::Gap => {
                let before = (1..=MAX_GAP_SCAN.min(index))
                    .map(|back| self.presence(lift, index - back))
                    .find(|presence| *presence != Presence::Gap);
                let after = (1..=MAX_GAP_SCAN)
                    .map(|ahead| self.presence(lift, index + ahead))
                    .find(|presence| *presence != Presence::Gap);
                before == Some(Presence::In) && after == Some(Presence::In)
            }
        }
    }

    /// How the item at `index` takes part in the card shown, if it does.
    #[must_use]
    pub fn lift_role(&self, index: usize) -> Option<LiftRole> {
        let lift = self.lift.as_ref()?;
        if !self.lifted(lift, index) {
            return None;
        }
        let column = match self.doc.item(index)? {
            ReviewItem::LinePair(_) => LiftColumn::Side(side_of(lift.target.side)),
            _ => LiftColumn::Unified,
        };
        Some(LiftRole {
            column,
            first: index == 0 || !self.lifted(lift, index - 1),
            last: !self.lifted(lift, index + 1),
        })
    }

    /// Stamp of the card on the item at `index` for row caches (zero when it is not lifted).
    #[must_use]
    pub fn lift_stamp(&self, index: usize) -> u64 {
        let (Some(lift), Some(role)) = (self.lift.as_ref(), self.lift_role(index)) else {
            return 0;
        };
        (lift.revision.rotate_left(8) ^ role.stamp()) | 1 << 63
    }

    /// Stamp of how the card paints this frame, for paint revisions (zero without a card).
    #[must_use]
    pub fn lift_paint_stamp(&self) -> u64 {
        self.lift.as_ref().map_or(0, |lift| {
            // Thousandths of the raise: finer steps paint the same cells.
            let raise = (lift.raise.clamp(0.0, 1.0) * 1000.0).round();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let raise = raise as u64;
            (lift.revision << 12) ^ raise ^ 1 << 62
        })
    }

    /// The card shown, as the theme draws it.
    pub(super) fn lift_card(&self) -> Option<RaisedCard> {
        let lift = self.lift.as_ref()?;
        Some(card(lift.target, &self.params.theme))
    }

    /// `options` with the card's inset on the lifted column of `role`.
    pub(super) fn lift_options(
        &self,
        options: DiffRowOptions,
        role: Option<LiftRole>,
    ) -> DiffRowOptions {
        let (Some(role), Some(card)) = (role, self.lift_card()) else {
            return options;
        };
        let inset = DiffColumnInset::new(card.leading_width(), card.trailing_width());
        match role.column {
            LiftColumn::Unified => options
                .with_inset(DiffSourceSide::Old, inset)
                .with_inset(DiffSourceSide::New, inset),
            LiftColumn::Side(side) => options.with_inset(side, inset),
        }
    }

    /// Rows `role`'s card adds around an item's content at `width`, laid out with `options`
    /// (from [`Self::lift_options`]): `(above, below)`.
    pub(super) fn lift_extra_rows(
        &self,
        role: Option<LiftRole>,
        options: DiffRowOptions,
        width: u16,
    ) -> (u64, u64) {
        let (Some(role), Some(card)) = (role, self.lift_card()) else {
            return (0, 0);
        };
        let (side, side_by_side) = match role.column {
            LiftColumn::Unified => (DiffSourceSide::New, false),
            LiftColumn::Side(side) => (side, true),
        };
        let wanted = DiffColumnInset::new(card.leading_width(), card.trailing_width());
        if options.granted_inset(side, side_by_side, width) != wanted {
            return (0, 0);
        }
        let below = 1 + u64::from(card.shadow.is_some());
        (u64::from(role.first), if role.last { below } else { 0 })
    }

    /// Turn `rows` (laid out with [`Self::lift_options`]) into rows of `role`'s card: edges in
    /// the inset cells, the top edge above and the bottom edge and shadow below, with actions
    /// moved below the top edge.
    pub(super) fn lift_rows(&self, rows: &mut ItemRows, role: Option<LiftRole>, width: u16) {
        let (Some(role), Some(card)) = (role, self.lift_card()) else {
            return;
        };
        let Some(layout) = rows.diff.as_ref() else {
            return;
        };
        let column = match role.column {
            LiftColumn::Unified => layout.columns().first(),
            LiftColumn::Side(side) => layout.columns().iter().find(|column| column.side == side),
        };
        let Some(column) = column.cloned() else {
            return;
        };
        let other = match role.column {
            LiftColumn::Unified => None,
            LiftColumn::Side(side) => layout
                .columns()
                .iter()
                .find(|column| column.side != side)
                .map(|column| column.cells.clone()),
        };
        let wanted = DiffColumnInset::new(card.leading_width(), card.trailing_width());
        let framed = column.inset == wanted;
        let cells = column.cells;
        let span = cells.len();
        let geometry = card.geometry(span);
        let theme = &self.params.theme;
        let mut above = Vec::new();
        let mut below = Vec::new();
        if framed {
            for (row, line) in rows.lines.iter_mut().enumerate() {
                let (left, right) = card.sides(
                    CardRow::Content {
                        first: role.first && row == 0,
                    },
                    span,
                );
                *line = overlay(line, cells.start, &left);
                *line = overlay(line, cells.end - right.width(), &right);
            }
            let divider = divider_cells(layout.columns());
            let edge_row = |row: CardRow| {
                edge_line(
                    &card.row(row, span),
                    cells.clone(),
                    usize::from(width),
                    divider.clone(),
                    theme,
                )
            };
            if role.first {
                above.push(edge_row(CardRow::Top));
            }
            if role.last {
                below.push(edge_row(CardRow::Bottom));
                if geometry.shadow > 0 {
                    below.push(edge_row(CardRow::Shadow));
                }
            }
        }
        let top = u16::try_from(above.len()).unwrap_or(0);
        let content = u16::try_from(rows.lines.len()).unwrap_or(u16::MAX);
        for action in &mut rows.actions {
            action.row = action.row.saturating_add(top);
        }
        let bottom = u16::try_from(below.len()).unwrap_or(0);
        above.append(&mut rows.lines);
        above.append(&mut below);
        rows.lines = above;
        rows.height = rows.lines.len().max(1) as u64;
        let to_u16 = |range: Range<usize>| {
            u16::try_from(range.start).unwrap_or(u16::MAX)
                ..u16::try_from(range.end).unwrap_or(u16::MAX)
        };
        rows.lift = Some(ItemLift {
            top,
            content,
            bottom,
            cells: to_u16(cells),
            framed,
            shadow: framed && geometry.shadow > 0,
            other: other.map(to_u16),
        });
    }

    /// Paint the card's motion over an item painted from `rows`: its surface and edges by how
    /// far it is raised, and code outside it faded back by as much.
    pub(super) fn paint_lift(
        &self,
        rows: &ItemRows,
        width: u16,
        height: u16,
        cx: &mut PaintCx<'_, '_>,
    ) {
        let Some(lift) = self.lift.as_ref() else {
            return;
        };
        let styles = self.params.theme.guide.lift;
        let raise = lift.raise.clamp(0.0, 1.0);
        let share = |thousandths: u16| f64::from(thousandths) / 1000.0 * raise;
        let fade = CellBlend::new()
            .fade(share(styles.fade))
            .over(styles.base, styles.ink)
            .fallback(if raise >= 0.5 {
                Modifier::DIM
            } else {
                Modifier::EMPTY
            });
        let Some(item) = rows.lift.as_ref() else {
            if rows.diff.is_some() {
                cx.blend(LocalRect::new(0, 0, width, height), fade);
            }
            return;
        };
        let rect = |cells: &Range<u16>, top: u16, rows: u16| {
            let x = cells.start.min(width);
            LocalRect::new(
                i32::from(x),
                i64::from(top),
                cells.end.min(width).saturating_sub(x),
                rows,
            )
        };
        if let Some(other) = &item.other {
            cx.blend(rect(other, item.top, item.content), fade);
        }
        let shadow_cells = u16::from(item.shadow);
        let card_cells = item.cells.start..item.cells.end.saturating_sub(shadow_cells);
        // The surface lifts the cited rows; the edges stay on the canvas around them, so the
        // tab's number keeps its fill.
        if let Some((color, thousandths)) = styles.surface {
            cx.blend(
                rect(&card_cells, item.top, item.content),
                CellBlend::new()
                    .tint(color, share(thousandths))
                    .over(styles.base, styles.ink),
            );
        }
        if item.framed && raise < 1.0 {
            // Edges, tab and shadow come up out of the canvas as the card rises.
            let mut appear = CellBlend::new()
                .fade(1.0 - raise)
                .over(styles.base, styles.ink);
            if let Some(base) = styles.base {
                appear = appear.tint(base, 1.0 - raise);
            }
            cx.blend(rect(&item.cells, 0, item.top), appear);
            cx.blend(
                rect(&item.cells, item.top + item.content, item.bottom),
                appear,
            );
            let leading = item.cells.start..item.cells.start.saturating_add(1);
            let trailing = item.cells.end.saturating_sub(1 + shadow_cells)..item.cells.end;
            cx.blend(rect(&leading, item.top, item.content), appear);
            cx.blend(rect(&trailing, item.top, item.content), appear);
        }
    }
}

/// The raised card of `target` as `theme` draws it.
///
/// Its edges are the accent, its tab the citation's number on an accent pill and the section's
/// title, and it casts a shadow where the glyph set has half blocks and the theme a shadow tone.
#[must_use]
pub fn card(target: &LiftTarget, theme: &ReviewTheme) -> RaisedCard {
    let styles = theme.guide.lift;
    let blocks = theme.icons.half_upper == "▀";
    let set = if blocks {
        BorderSet::SINGLE
    } else {
        BorderSet::ASCII
    };
    let mut title = Vec::new();
    if let Some(number) = target.number {
        title.push(Span::styled(format!(" {number} "), styles.number));
    }
    if !target.label.is_empty() {
        title.push(Span::styled(format!(" {} ", target.label), styles.label));
    }
    let mut card = RaisedCard::new(set, styles.edge).title(Line::from_spans(title));
    if blocks && let Some(shadow) = styles.shadow {
        card = card.shadow(shadow);
    }
    card
}

/// `line` with `piece` over its cells from `at`.
fn overlay(line: &Line, at: usize, piece: &Line) -> Line {
    let cells = piece.width();
    if cells == 0 {
        return line.clone();
    }
    let width = line.width();
    let mut spans = line.viewport(0, at.min(width)).spans;
    spans.extend(piece.spans.iter().cloned());
    let end = at + cells;
    if end < width {
        spans.extend(line.viewport(end, width - end).spans);
    }
    Line::from_spans(spans)
}

/// The cells between the two columns of a side-by-side row (its divider), if any.
fn divider_cells(
    columns: &[bmux_tui_components::diff_viewer::DiffRowColumn],
) -> Option<Range<usize>> {
    let [old, new] = columns else {
        return None;
    };
    (old.cells.end < new.cells.start).then_some(old.cells.end..new.cells.start)
}

/// A row of `width` cells with the card's edge row `edge` over `cells`, the divider of a
/// side-by-side row at `divider`, and the canvas elsewhere.
fn edge_line(
    edge: &Line,
    cells: Range<usize>,
    width: usize,
    divider: Option<Range<usize>>,
    theme: &ReviewTheme,
) -> Line {
    let blank = theme.canvas;
    let mut line = Line::from_spans([Span::styled(" ".repeat(width), blank)]);
    if let Some(divider) = divider.filter(|divider| divider.end <= width) {
        let glyph = Line::from_spans([Span::styled(
            "│".repeat(divider.len()),
            theme
                .muted
                .patch(Style::new().bg(blank.bg.unwrap_or(Color::Default))),
        )]);
        line = overlay(&line, divider.start, &glyph);
    }
    let edge = if edge.width() > cells.len() {
        edge.viewport(0, cells.len())
    } else {
        edge.clone()
    };
    overlay(&line, cells.start, &edge)
}
