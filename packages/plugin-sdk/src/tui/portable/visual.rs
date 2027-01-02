//! Visuals of `tui-frontend/v11`: what a visual adapter shows, crossing as declared types.

use super::Bindings;
use super::codec::{json, value};
use super::contract;
use crate::definition::PluginResult;
use crate::tui::{
    PluginTuiArtifactChunk, PluginTuiArtifactReferences, PluginTuiDiffLayout, PluginTuiHost,
    PluginTuiTextInputResolver as _, PluginTuiToolPresentation, PluginTuiToolSection,
    PluginTuiTranscriptHeader, PluginTuiVisual, PluginTuiVisualProjection,
    PluginTuiVisualRenderContext, PluginTuiVisualRenderMode,
};
use bcode_plugin_models::tui_card::{self, contract as shared};
use bcode_tool::ToolInvocationInput;
use bmux_keyboard::KeyStroke;
use bmux_tui::event::Event;
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span};
use std::collections::HashMap;
use std::sync::Arc;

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
    /// Where the reader has moved to since the last request.
    pub positions: ContentPositions,
}

/// Changes of where the reader is in the content of visuals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentPositions {
    /// Whether earlier positions no longer hold.
    pub clear: bool,
    /// Source identities and offsets in them, oldest first.
    pub retain: Vec<(String, usize)>,
}

/// Input for the content of a visual.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualEvent {
    /// The content, as the adapter named it.
    pub identity: String,
    pub event: Event,
    /// Host intent resolved before delivery.
    pub bindings: Bindings,
    /// Whether the host has a use of its own for the event, unless it is input for the running
    /// invocation.
    pub input_only: bool,
}

/// What a visual adapter made of a [`VisualEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisualEventOutcome {
    /// Nothing: the event goes on to the host.
    Ignored,
    /// The content changed.
    Handled,
    /// Input for the running invocation.
    Input(Box<ToolInvocationInput>),
}

/// The space that the host has for a running invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualViewport {
    pub adapter: String,
    pub invocation_id: String,
    /// Schema of the payload shown for the invocation.
    pub schema: String,
    pub columns: u16,
    pub rows: u16,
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
            PluginTuiDiffLayout::Auto { breakpoint } => shared::DiffLayout::Auto(breakpoint),
            PluginTuiDiffLayout::Unified => shared::DiffLayout::Unified,
            PluginTuiDiffLayout::SideBySide => shared::DiffLayout::SideBySide,
        },
        working_directory: context
            .working_directory()
            .map(|directory| directory.to_string_lossy().into_owned()),
        theme: context.theme().as_ref().map(json).transpose()?,
        presentation: context.presentation().map(json).transpose()?,
        streaming_live: context.streaming_live().map(Into::into),
        labels: request.bindings.labels.clone(),
        clear_positions: request.positions.clear,
        positions: request
            .positions
            .retain
            .iter()
            .map(|(identity, at)| contract::ContentPosition {
                identity: identity.clone(),
                offset: offset(*at),
            })
            .collect(),
    })
}

pub(super) fn from_request(request: contract::VisualRequest) -> Option<VisualRequest> {
    let mut context = PluginTuiVisualRenderContext::new(
        request.width,
        match request.diff_layout {
            shared::DiffLayout::Auto(breakpoint) => PluginTuiDiffLayout::Auto { breakpoint },
            shared::DiffLayout::Unified => PluginTuiDiffLayout::Unified,
            shared::DiffLayout::SideBySide => PluginTuiDiffLayout::SideBySide,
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
        context = context.with_streaming_live(live.into());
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
        positions: ContentPositions {
            clear: request.clear_positions,
            retain: request
                .positions
                .into_iter()
                .map(|position| Some((position.identity, usize::try_from(position.offset).ok()?)))
                .collect::<Option<_>>()?,
        },
    })
}

pub(super) fn artifact(
    adapter: &str,
    chunk: &PluginTuiArtifactChunk,
) -> contract::VisualArtifactRequest {
    contract::VisualArtifactRequest {
        adapter: adapter.to_owned(),
        tool_call_id: chunk.tool_call_id.clone(),
        artifact_id: chunk.artifact_id.clone(),
        reference_key: chunk.reference_key.clone(),
        producer_plugin_id: chunk.producer_plugin_id.clone(),
        schema: chunk.schema.clone(),
        schema_version: chunk.schema_version,
        content_type: chunk.content_type.clone(),
        offset: chunk.offset,
        total_bytes: chunk.total_bytes,
        revision: chunk.revision,
        finalized: chunk.finalized,
        bytes: chunk.bytes.clone(),
    }
}

/// The adapter, and the bytes for it.
pub(super) fn from_artifact(
    request: contract::VisualArtifactRequest,
) -> (String, PluginTuiArtifactChunk) {
    let chunk = PluginTuiArtifactChunk {
        tool_call_id: request.tool_call_id,
        artifact_id: request.artifact_id,
        reference_key: request.reference_key,
        producer_plugin_id: request.producer_plugin_id,
        schema: request.schema,
        schema_version: request.schema_version,
        content_type: request.content_type,
        offset: request.offset,
        total_bytes: request.total_bytes,
        revision: request.revision,
        finalized: request.finalized,
        bytes: request.bytes,
    };
    (request.adapter, chunk)
}

pub(super) fn artifact_result(taken: &Result<bool, String>) -> contract::VisualArtifactResult {
    match taken {
        Ok(true) => contract::VisualArtifactResult::Taken,
        Ok(false) => contract::VisualArtifactResult::Declined,
        Err(reason) => contract::VisualArtifactResult::Refused(reason.clone()),
    }
}

pub(super) fn from_artifact_result(result: contract::VisualArtifactResult) -> Result<bool, String> {
    match result {
        contract::VisualArtifactResult::Taken => Ok(true),
        contract::VisualArtifactResult::Declined => Ok(false),
        contract::VisualArtifactResult::Refused(reason) => Err(reason),
    }
}

pub(super) fn event_result(
    outcome: &VisualEventOutcome,
) -> PluginResult<contract::VisualEventResult> {
    Ok(match outcome {
        VisualEventOutcome::Ignored => contract::VisualEventResult::Ignored,
        VisualEventOutcome::Handled => contract::VisualEventResult::Handled,
        VisualEventOutcome::Input(input) => contract::VisualEventResult::Input(json(input)?),
    })
}

pub(super) fn from_event_result(result: contract::VisualEventResult) -> Option<VisualEventOutcome> {
    Some(match result {
        contract::VisualEventResult::Ignored => VisualEventOutcome::Ignored,
        contract::VisualEventResult::Handled => VisualEventOutcome::Handled,
        contract::VisualEventResult::Input(input) => VisualEventOutcome::Input(value(input)?),
    })
}

/// The styles of a visual, each once.
#[derive(Default)]
struct Styles {
    styles: Vec<Style>,
    indexes: HashMap<Style, u32>,
}

impl Styles {
    fn rows(&mut self, rows: &[Line]) -> Vec<Vec<shared::VisualSpan>> {
        rows.iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| shared::VisualSpan {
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

fn from_rows(rows: Vec<Vec<shared::VisualSpan>>, styles: &[Style]) -> Option<Vec<Line>> {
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

/// The records of a visual, for its host or for one that links no plugin code.
///
/// # Errors
/// Fails if a style or a page has no JSON.
pub fn visual(rendered: &RenderedVisual) -> PluginResult<shared::Visual> {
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
        .map(|section| shared::VisualSection {
            name: section.name.clone(),
            label: section.label.clone(),
            rows: styles.rows(&section.rows),
        })
        .collect();
    Ok(shared::Visual {
        revision: rendered.revision,
        mode: match mode {
            PluginTuiVisualRenderMode::Inline => shared::VisualMode::Inline,
            PluginTuiVisualRenderMode::TranscriptBlock => shared::VisualMode::TranscriptBlock,
            PluginTuiVisualRenderMode::FullBlock => shared::VisualMode::FullBlock,
        },
        title: header.title.clone(),
        timeout_ms: header.timeout_ms,
        styles: json(&styles.styles)?,
        rows,
        anchors: tui_card::anchors(&projection.anchors),
        selection: tui_card::selection(&projection.selection),
        summary: tool.summary.clone(),
        target: tool.target.clone(),
        sections,
        page: page.as_ref().map(json).transpose()?,
    })
}

/// The visual within its bounds, or `None` if it does not hold together. Hosts trust no
/// frontend to have checked it.
pub(super) fn from_visual(visual: shared::Visual) -> Option<RenderedVisual> {
    let styles: Vec<Style> = value(visual.styles)?;
    let anchors = tui_card::from_anchors(visual.anchors)?;
    let selection = tui_card::from_selection(visual.selection)?;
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
            shared::VisualMode::Inline => PluginTuiVisualRenderMode::Inline,
            shared::VisualMode::TranscriptBlock => PluginTuiVisualRenderMode::TranscriptBlock,
            shared::VisualMode::FullBlock => PluginTuiVisualRenderMode::FullBlock,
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
