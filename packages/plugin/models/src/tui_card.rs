//! What plugins show of tools, as it crosses from a frontend to its host and from there to a
//! host that links no plugin code, such as a browser.
//!
//! The contract ([`contract`]) is declared in `bpdl/tui-visual.bpdl`. Here are the conversions of
//! its records that need no renderer. Hosts convert the rows, whose styles are BMUX's.

/// The records generated from `bpdl/tui-visual.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/tui_visual.rs"));
}

pub use bpdl::tui_visual as contract;

use std::collections::BTreeSet;

use crate::tui_selection::{PluginTuiSelectionCell, PluginTuiSelectionRow};
use crate::tui_visual::{TuiVisualAnchor, TuiVisualSourceRange, TuiVisualStreamingLive};

/// Most rows of one visual and of each of its sections. Hosts show no more.
pub const MAX_VISUAL_ROWS: usize = 2048;
/// Most cells of the selection of one row ([`PluginTuiSelectionRow::is_valid`]).
const MAX_ROW_CELLS: usize = 4096;

/// Keep the first [`MAX_VISUAL_ROWS`] of `rows`, with what belongs to them. `None` if the anchors
/// or the selection do not fit the rows.
pub fn bound_rows<Row>(
    rows: &mut Vec<Row>,
    anchors: &mut Vec<TuiVisualAnchor>,
    selection: &mut Vec<(usize, PluginTuiSelectionRow)>,
) -> Option<()> {
    crate::tui_visual::validate_visual_anchors(anchors, rows.len()).ok()?;
    let mut selected = BTreeSet::new();
    if selection
        .iter()
        .any(|(row, source)| *row >= rows.len() || !selected.insert(*row) || !source.is_valid())
    {
        return None;
    }
    if rows.len() > MAX_VISUAL_ROWS {
        rows.truncate(MAX_VISUAL_ROWS);
        anchors.retain(|anchor| anchor.row < MAX_VISUAL_ROWS);
        selection.retain(|(row, _)| *row < MAX_VISUAL_ROWS);
    }
    Some(())
}

impl From<TuiVisualStreamingLive> for contract::StreamingLive {
    fn from(live: TuiVisualStreamingLive) -> Self {
        match live {
            TuiVisualStreamingLive::Render => Self::Render,
            TuiVisualStreamingLive::Source => Self::Source,
            TuiVisualStreamingLive::Hidden => Self::Hidden,
        }
    }
}

impl From<contract::StreamingLive> for TuiVisualStreamingLive {
    fn from(live: contract::StreamingLive) -> Self {
        match live {
            contract::StreamingLive::Render => Self::Render,
            contract::StreamingLive::Source => Self::Source,
            contract::StreamingLive::Hidden => Self::Hidden,
        }
    }
}

fn index(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

fn offset(offset: usize) -> u64 {
    u64::try_from(offset).unwrap_or(u64::MAX)
}

/// The records of `anchors`.
#[must_use]
pub fn anchors(anchors: &[TuiVisualAnchor]) -> Vec<contract::VisualAnchor> {
    anchors
        .iter()
        .map(|anchor| contract::VisualAnchor {
            key: anchor.key.clone(),
            row: index(anchor.row),
            source: anchor.source.as_ref().map(|source| contract::VisualSource {
                identity: source.identity.clone(),
                start: offset(source.start),
                end: offset(source.end),
            }),
        })
        .collect()
}

/// The anchors that the records describe. `None` if a position is beyond what this host counts.
#[must_use]
pub fn from_anchors(anchors: Vec<contract::VisualAnchor>) -> Option<Vec<TuiVisualAnchor>> {
    anchors
        .into_iter()
        .map(|anchor| {
            let source = match anchor.source {
                Some(source) => Some(TuiVisualSourceRange {
                    identity: source.identity,
                    start: usize::try_from(source.start).ok()?,
                    end: usize::try_from(source.end).ok()?,
                }),
                None => None,
            };
            Some(TuiVisualAnchor {
                key: anchor.key,
                row: usize::try_from(anchor.row).ok()?,
                source,
            })
        })
        .collect()
}

/// The records of `selection`, the source text of rows by their index.
#[must_use]
pub fn selection(selection: &[(usize, PluginTuiSelectionRow)]) -> Vec<contract::VisualSelection> {
    selection
        .iter()
        .map(|(row, source)| contract::VisualSelection {
            row: index(*row),
            identity: source.identity.clone(),
            revision: source.revision,
            byte_start: offset(source.byte_start),
            text: source.text.clone(),
            cells: cells(&source.cells),
        })
        .collect()
}

/// The source text that the records describe. `None` if a position is beyond what this host
/// counts, a run of cells leaves its row, or a row has too many cells.
#[must_use]
pub fn from_selection(
    selection: Vec<contract::VisualSelection>,
) -> Option<Vec<(usize, PluginTuiSelectionRow)>> {
    selection
        .into_iter()
        .map(|source| {
            Some((
                usize::try_from(source.row).ok()?,
                PluginTuiSelectionRow {
                    identity: source.identity,
                    byte_start: usize::try_from(source.byte_start).ok()?,
                    cells: from_cells(&source.cells)?,
                    text: source.text,
                    revision: source.revision,
                },
            ))
        })
        .collect()
}

/// Runs of cells of one width that follow each other in the row and in the source.
fn cells(cells: &[PluginTuiSelectionCell]) -> Vec<contract::VisualCells> {
    let mut runs: Vec<contract::VisualCells> = Vec::new();
    for cell in cells {
        let (start, bytes) = (offset(cell.bytes.start), index(cell.bytes.len()));
        if let Some(run) = runs.last_mut()
            && (run.width, run.bytes) == (cell.width, bytes)
            && u32::from(cell.column) == u32::from(run.column) + run.count * u32::from(run.width)
            && start == run.start + u64::from(run.count) * u64::from(run.bytes)
        {
            run.count += 1;
        } else {
            runs.push(contract::VisualCells {
                count: 1,
                column: cell.column,
                width: cell.width,
                start,
                bytes,
            });
        }
    }
    runs
}

fn from_cells(runs: &[contract::VisualCells]) -> Option<Vec<PluginTuiSelectionCell>> {
    let mut cells = Vec::new();
    for run in runs {
        let count = usize::try_from(run.count).ok()?;
        if cells.len().checked_add(count)? > MAX_ROW_CELLS {
            return None;
        }
        for cell in 0..run.count {
            let column = u32::from(run.column).checked_add(cell.checked_mul(run.width.into())?)?;
            let start = run
                .start
                .checked_add(u64::from(cell) * u64::from(run.bytes))?;
            let start = usize::try_from(start).ok()?;
            cells.push(PluginTuiSelectionCell {
                column: u16::try_from(column).ok()?,
                width: run.width,
                bytes: start..start.checked_add(usize::try_from(run.bytes).ok()?)?,
            });
        }
    }
    Some(cells)
}
