//! Visuals of `tui-frontend/v9`: what a visual adapter shows, crossing as declared types.

use super::Bindings;
use super::codec::{json, value};
use super::contract;
use crate::definition::PluginResult;
use crate::tui::{
    PluginTuiArtifactReferences, PluginTuiDiffLayout, PluginTuiHost, PluginTuiSelectionCell,
    PluginTuiSelectionRow, PluginTuiTextInputResolver as _, PluginTuiToolPresentation,
    PluginTuiToolSection, PluginTuiTranscriptHeader, PluginTuiVisual, PluginTuiVisualProjection,
    PluginTuiVisualRenderContext, PluginTuiVisualRenderMode,
};
use crate::tui_visual::{TuiVisualAnchor, TuiVisualSourceRange, TuiVisualStreamingLive};
use bmux_keyboard::KeyStroke;
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span};
use std::collections::HashMap;
use std::sync::Arc;

/// Most cells of the selection of one row ([`PluginTuiSelectionRow::is_valid`]).
const MAX_ROW_CELLS: usize = 4096;

/// One payload that the transcript shows, and how it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualRequest {
    /// The visual adapter.
    pub adapter: String,
    /// Schema of the payload.
    pub schema: String,
    pub payload: Arc<serde_json::Value>,
    pub context: PluginTuiVisualRenderContext,
    /// Effective shortcuts; only their labels cross.
    pub bindings: Bindings,
}

/// What a visual adapter showed.
#[derive(Debug, Clone)]
pub struct RenderedVisual {
    /// Revision of the adapters' state that all of `visual` shows.
    pub revision: u64,
    pub visual: PluginTuiVisual,
}

/// The host that an author's visual adapter sees: the shortcuts, and nothing it could start.
pub(super) struct VisualHost<'a>(pub(super) &'a Bindings);

impl PluginTuiHost for VisualHost<'_> {
    fn spawn(&self, _task: crate::tui::PluginTask) {}

    fn spawn_blocking(&self, _task: Box<dyn FnOnce() + Send + 'static>) {}

    fn request_redraw(&self) {}

    fn keymap_action(&self, scope: &str, stroke: KeyStroke) -> Option<String> {
        self.0.action(scope, stroke)
    }

    fn keymap_is_overridden(&self, scope: &str, stroke: KeyStroke) -> bool {
        self.0.is_overridden(scope, stroke)
    }

    fn keymap_keys(&self, scope: &str, action: &str) -> Vec<String> {
        self.0.keys(scope, action)
    }
}

pub(super) fn references(references: &PluginTuiArtifactReferences) -> contract::ArtifactReferences {
    contract::ArtifactReferences {
        schemas: references.kinds.clone(),
        keys: references.keys.clone(),
        media_type: references.media_type.clone(),
    }
}

pub(super) fn from_references(
    references: contract::ArtifactReferences,
) -> PluginTuiArtifactReferences {
    PluginTuiArtifactReferences {
        kinds: references.schemas,
        keys: references.keys,
        media_type: references.media_type,
    }
}

pub(super) fn request(request: &VisualRequest) -> PluginResult<contract::VisualRequest> {
    let context = &request.context;
    Ok(contract::VisualRequest {
        adapter: request.adapter.clone(),
        schema: request.schema.clone(),
        payload: request.payload.as_ref().clone(),
        width: context.width(),
        diff_layout: match context.diff_layout() {
            PluginTuiDiffLayout::Auto { breakpoint } => contract::DiffLayout::Auto(breakpoint),
            PluginTuiDiffLayout::Unified => contract::DiffLayout::Unified,
            PluginTuiDiffLayout::SideBySide => contract::DiffLayout::SideBySide,
        },
        working_directory: context
            .working_directory()
            .map(|directory| directory.to_string_lossy().into_owned()),
        theme: context.theme().as_ref().map(json).transpose()?,
        presentation: context.presentation().map(json).transpose()?,
        streaming_live: context.streaming_live().map(|live| match live {
            TuiVisualStreamingLive::Render => contract::StreamingLive::Render,
            TuiVisualStreamingLive::Source => contract::StreamingLive::Source,
            TuiVisualStreamingLive::Hidden => contract::StreamingLive::Hidden,
        }),
        labels: request.bindings.labels.clone(),
    })
}

pub(super) fn from_request(request: contract::VisualRequest) -> Option<VisualRequest> {
    let mut context = PluginTuiVisualRenderContext::new(
        request.width,
        match request.diff_layout {
            contract::DiffLayout::Auto(breakpoint) => PluginTuiDiffLayout::Auto { breakpoint },
            contract::DiffLayout::Unified => PluginTuiDiffLayout::Unified,
            contract::DiffLayout::SideBySide => PluginTuiDiffLayout::SideBySide,
        },
        request.working_directory.map(Into::into),
    );
    if let Some(theme) = request.theme {
        context = context.with_theme(value(theme)?);
    }
    if let Some(presentation) = request.presentation {
        context = context.with_presentation(value(presentation)?);
    }
    if let Some(live) = request.streaming_live {
        context = context.with_streaming_live(match live {
            contract::StreamingLive::Render => TuiVisualStreamingLive::Render,
            contract::StreamingLive::Source => TuiVisualStreamingLive::Source,
            contract::StreamingLive::Hidden => TuiVisualStreamingLive::Hidden,
        });
    }
    Some(VisualRequest {
        adapter: request.adapter,
        schema: request.schema,
        payload: Arc::new(request.payload),
        context,
        bindings: Bindings {
            labels: request.labels,
            ..Bindings::default()
        },
    })
}

/// The styles of a visual, each once.
#[derive(Default)]
struct Styles {
    styles: Vec<Style>,
    indexes: HashMap<Style, u32>,
}

impl Styles {
    fn rows(&mut self, rows: &[Line]) -> Vec<Vec<contract::VisualSpan>> {
        rows.iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| contract::VisualSpan {
                        text: span.content.clone(),
                        style: *self.indexes.entry(span.style).or_insert_with(|| {
                            self.styles.push(span.style);
                            index(self.styles.len() - 1)
                        }),
                    })
                    .collect()
            })
            .collect()
    }
}

fn index(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

fn offset(offset: usize) -> u64 {
    u64::try_from(offset).unwrap_or(u64::MAX)
}

fn from_rows(rows: Vec<Vec<contract::VisualSpan>>, styles: &[Style]) -> Option<Vec<Line>> {
    rows.into_iter()
        .map(|row| {
            let spans = row
                .into_iter()
                .map(|span| {
                    let style = styles.get(usize::try_from(span.style).ok()?)?;
                    Some(Span::styled(span.text, *style))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Line::from_spans(spans))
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

/// `None` if a run leaves the row, or there are more cells than a row may have.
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

pub(super) fn visual(rendered: &RenderedVisual) -> PluginResult<contract::Visual> {
    let PluginTuiVisual {
        mode,
        header,
        projection,
        tool,
        page,
    } = &rendered.visual;
    let mut styles = Styles::default();
    let rows = styles.rows(&projection.rows);
    let sections = tool
        .sections
        .iter()
        .map(|section| contract::VisualSection {
            name: section.name.clone(),
            label: section.label.clone(),
            rows: styles.rows(&section.rows),
        })
        .collect();
    Ok(contract::Visual {
        revision: rendered.revision,
        mode: match mode {
            PluginTuiVisualRenderMode::Inline => contract::VisualMode::Inline,
            PluginTuiVisualRenderMode::TranscriptBlock => contract::VisualMode::TranscriptBlock,
            PluginTuiVisualRenderMode::FullBlock => contract::VisualMode::FullBlock,
        },
        title: header.title.clone(),
        timeout_ms: header.timeout_ms,
        styles: json(&styles.styles)?,
        rows,
        anchors: projection
            .anchors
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
            .collect(),
        selection: projection
            .selection
            .iter()
            .map(|(row, source)| contract::VisualSelection {
                row: index(*row),
                identity: source.identity.clone(),
                revision: source.revision,
                byte_start: offset(source.byte_start),
                text: source.text.clone(),
                cells: cells(&source.cells),
            })
            .collect(),
        summary: tool.summary.clone(),
        target: tool.target.clone(),
        sections,
        page: page.as_ref().map(json).transpose()?,
    })
}

/// The visual within its bounds, or `None` if it does not hold together. Hosts trust no
/// frontend to have checked it.
pub(super) fn from_visual(visual: contract::Visual) -> Option<RenderedVisual> {
    let styles: Vec<Style> = value(visual.styles)?;
    let anchors = visual
        .anchors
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
        .collect::<Option<_>>()?;
    let selection = visual
        .selection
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
        .collect::<Option<_>>()?;
    let sections = visual
        .sections
        .into_iter()
        .map(|section| {
            Some(PluginTuiToolSection {
                name: section.name,
                label: section.label,
                rows: from_rows(section.rows, &styles)?,
            })
        })
        .collect::<Option<_>>()?;
    let shown = PluginTuiVisual {
        mode: match visual.mode {
            contract::VisualMode::Inline => PluginTuiVisualRenderMode::Inline,
            contract::VisualMode::TranscriptBlock => PluginTuiVisualRenderMode::TranscriptBlock,
            contract::VisualMode::FullBlock => PluginTuiVisualRenderMode::FullBlock,
        },
        header: PluginTuiTranscriptHeader {
            title: visual.title,
            timeout_ms: visual.timeout_ms,
        },
        projection: PluginTuiVisualProjection {
            rows: from_rows(visual.rows, &styles)?,
            anchors,
            selection,
        },
        tool: PluginTuiToolPresentation {
            summary: visual.summary,
            target: visual.target,
            sections,
        },
        page: match visual.page {
            Some(page) => Some(value(page)?),
            None => None,
        },
    }
    .validated()?;
    Some(RenderedVisual {
        revision: visual.revision,
        visual: shown,
    })
}
