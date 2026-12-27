//! Conversions between the visual adapter domain types and the `tui-visual-adapter/v1`
//! records.
//!
//! Rows and offsets cross as `u64` (beyond `usize` they saturate, and such a row then fails
//! validation), a working directory as its lossy UTF-8 string, artifact bytes as standard
//! base64, and the resolved presentation and an embedded page as JSON: a presentation this
//! build cannot read is dropped (the adapter keeps its own rendering), while a page that
//! does not read back fails the response.

use base64::Engine as _;

use super::{
    RenderTuiVisualPresentedResponse, RenderTuiVisualRequest, RenderTuiVisualResponse,
    SerializedTuiArtifactChunk, SerializedTuiArtifactChunkRequest, SerializedTuiColor,
    SerializedTuiModifier, SerializedTuiRow, SerializedTuiSection, SerializedTuiSpan,
    SerializedTuiStyleRole, SerializedTuiToolPresentation, SerializedTuiVisualContext,
    TuiVisualAnchor, TuiVisualSourceRange, TuiVisualStreamingLive, contract,
};

fn offset(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn wire_offset(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

impl From<contract::Color> for SerializedTuiColor {
    fn from(color: contract::Color) -> Self {
        match color {
            contract::Color::Reset => Self::Reset,
            contract::Color::Black => Self::Black,
            contract::Color::Red => Self::Red,
            contract::Color::Green => Self::Green,
            contract::Color::Yellow => Self::Yellow,
            contract::Color::Blue => Self::Blue,
            contract::Color::Magenta => Self::Magenta,
            contract::Color::Cyan => Self::Cyan,
            contract::Color::Gray => Self::Gray,
            contract::Color::DarkGray => Self::DarkGray,
            contract::Color::LightRed => Self::LightRed,
            contract::Color::LightGreen => Self::LightGreen,
            contract::Color::LightYellow => Self::LightYellow,
            contract::Color::LightBlue => Self::LightBlue,
            contract::Color::LightMagenta => Self::LightMagenta,
            contract::Color::LightCyan => Self::LightCyan,
            contract::Color::White => Self::White,
        }
    }
}

impl From<SerializedTuiColor> for contract::Color {
    fn from(color: SerializedTuiColor) -> Self {
        match color {
            SerializedTuiColor::Reset => Self::Reset,
            SerializedTuiColor::Black => Self::Black,
            SerializedTuiColor::Red => Self::Red,
            SerializedTuiColor::Green => Self::Green,
            SerializedTuiColor::Yellow => Self::Yellow,
            SerializedTuiColor::Blue => Self::Blue,
            SerializedTuiColor::Magenta => Self::Magenta,
            SerializedTuiColor::Cyan => Self::Cyan,
            SerializedTuiColor::Gray => Self::Gray,
            SerializedTuiColor::DarkGray => Self::DarkGray,
            SerializedTuiColor::LightRed => Self::LightRed,
            SerializedTuiColor::LightGreen => Self::LightGreen,
            SerializedTuiColor::LightYellow => Self::LightYellow,
            SerializedTuiColor::LightBlue => Self::LightBlue,
            SerializedTuiColor::LightMagenta => Self::LightMagenta,
            SerializedTuiColor::LightCyan => Self::LightCyan,
            SerializedTuiColor::White => Self::White,
        }
    }
}

impl From<contract::Modifier> for SerializedTuiModifier {
    fn from(modifier: contract::Modifier) -> Self {
        match modifier {
            contract::Modifier::Bold => Self::Bold,
            contract::Modifier::Dim => Self::Dim,
            contract::Modifier::Italic => Self::Italic,
            contract::Modifier::Underlined => Self::Underlined,
        }
    }
}

impl From<SerializedTuiModifier> for contract::Modifier {
    fn from(modifier: SerializedTuiModifier) -> Self {
        match modifier {
            SerializedTuiModifier::Bold => Self::Bold,
            SerializedTuiModifier::Dim => Self::Dim,
            SerializedTuiModifier::Italic => Self::Italic,
            SerializedTuiModifier::Underlined => Self::Underlined,
        }
    }
}

impl From<contract::StyleRole> for SerializedTuiStyleRole {
    fn from(role: contract::StyleRole) -> Self {
        match role {
            contract::StyleRole::Text => Self::Text,
            contract::StyleRole::Muted => Self::Muted,
            contract::StyleRole::Accent => Self::Accent,
            contract::StyleRole::Info => Self::Info,
            contract::StyleRole::Success => Self::Success,
            contract::StyleRole::Warning => Self::Warning,
            contract::StyleRole::Error => Self::Error,
            contract::StyleRole::DiffAdded => Self::DiffAdded,
            contract::StyleRole::DiffRemoved => Self::DiffRemoved,
            contract::StyleRole::DiffHunk => Self::DiffHunk,
        }
    }
}

impl From<SerializedTuiStyleRole> for contract::StyleRole {
    fn from(role: SerializedTuiStyleRole) -> Self {
        match role {
            SerializedTuiStyleRole::Text => Self::Text,
            SerializedTuiStyleRole::Muted => Self::Muted,
            SerializedTuiStyleRole::Accent => Self::Accent,
            SerializedTuiStyleRole::Info => Self::Info,
            SerializedTuiStyleRole::Success => Self::Success,
            SerializedTuiStyleRole::Warning => Self::Warning,
            SerializedTuiStyleRole::Error => Self::Error,
            SerializedTuiStyleRole::DiffAdded => Self::DiffAdded,
            SerializedTuiStyleRole::DiffRemoved => Self::DiffRemoved,
            SerializedTuiStyleRole::DiffHunk => Self::DiffHunk,
        }
    }
}

impl From<contract::Span> for SerializedTuiSpan {
    fn from(span: contract::Span) -> Self {
        Self {
            text: span.text,
            role: span.role.map(Into::into),
            foreground: span.foreground.into(),
            modifiers: span.modifiers.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<SerializedTuiSpan> for contract::Span {
    fn from(span: SerializedTuiSpan) -> Self {
        Self {
            text: span.text,
            role: span.role.map(Into::into),
            foreground: span.foreground.into(),
            modifiers: span.modifiers.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<contract::Row> for SerializedTuiRow {
    fn from(row: contract::Row) -> Self {
        Self {
            spans: row.spans.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<SerializedTuiRow> for contract::Row {
    fn from(row: SerializedTuiRow) -> Self {
        Self {
            spans: row.spans.into_iter().map(Into::into).collect(),
        }
    }
}

fn rows(rows: Vec<contract::Row>) -> Vec<SerializedTuiRow> {
    rows.into_iter().map(Into::into).collect()
}

fn wire_rows(rows: Vec<SerializedTuiRow>) -> Vec<contract::Row> {
    rows.into_iter().map(Into::into).collect()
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

impl From<TuiVisualStreamingLive> for contract::StreamingLive {
    fn from(live: TuiVisualStreamingLive) -> Self {
        match live {
            TuiVisualStreamingLive::Render => Self::Render,
            TuiVisualStreamingLive::Source => Self::Source,
            TuiVisualStreamingLive::Hidden => Self::Hidden,
        }
    }
}

impl From<contract::VisualContext> for SerializedTuiVisualContext {
    fn from(context: contract::VisualContext) -> Self {
        Self {
            width: context.width,
            diff_layout: context.diff_layout,
            working_directory: context.working_directory.map(Into::into),
            theme_fingerprint: context.theme_fingerprint,
            context_version: context.context_version,
            presentation: context
                .presentation
                .and_then(|presentation| serde_json::from_value(presentation).ok()),
            streaming_live: context.streaming_live.map(Into::into),
        }
    }
}

impl From<SerializedTuiVisualContext> for contract::VisualContext {
    fn from(context: SerializedTuiVisualContext) -> Self {
        Self {
            width: context.width,
            diff_layout: context.diff_layout,
            working_directory: context
                .working_directory
                .map(|directory| directory.to_string_lossy().into_owned()),
            theme_fingerprint: context.theme_fingerprint,
            context_version: context.context_version,
            presentation: context
                .presentation
                .and_then(|presentation| serde_json::to_value(presentation).ok()),
            streaming_live: context.streaming_live.map(Into::into),
        }
    }
}

impl From<contract::VisualRenderRequest> for RenderTuiVisualRequest {
    fn from(request: contract::VisualRenderRequest) -> Self {
        Self {
            version: request.version,
            adapter_id: request.adapter_id,
            invocation_id: request.invocation_id,
            schema: request.schema,
            schema_version: request.schema_version,
            payload: request.payload,
            context: request.context.into(),
        }
    }
}

impl From<RenderTuiVisualRequest> for contract::VisualRenderRequest {
    fn from(request: RenderTuiVisualRequest) -> Self {
        Self {
            version: request.version,
            adapter_id: request.adapter_id,
            invocation_id: request.invocation_id,
            schema: request.schema,
            schema_version: request.schema_version,
            payload: request.payload,
            context: request.context.into(),
        }
    }
}

impl From<contract::SourceRange> for TuiVisualSourceRange {
    fn from(range: contract::SourceRange) -> Self {
        Self {
            identity: range.identity,
            start: offset(range.start),
            end: offset(range.end),
        }
    }
}

impl From<TuiVisualSourceRange> for contract::SourceRange {
    fn from(range: TuiVisualSourceRange) -> Self {
        Self {
            identity: range.identity,
            start: wire_offset(range.start),
            end: wire_offset(range.end),
        }
    }
}

impl From<contract::Anchor> for TuiVisualAnchor {
    fn from(anchor: contract::Anchor) -> Self {
        Self {
            key: anchor.key,
            row: offset(anchor.row),
            source: anchor.source.map(Into::into),
        }
    }
}

impl From<TuiVisualAnchor> for contract::Anchor {
    fn from(anchor: TuiVisualAnchor) -> Self {
        Self {
            key: anchor.key,
            row: wire_offset(anchor.row),
            source: anchor.source.map(Into::into),
        }
    }
}

impl From<contract::Section> for SerializedTuiSection {
    fn from(section: contract::Section) -> Self {
        Self {
            name: section.name,
            label: section.label,
            rows: rows(section.rows),
        }
    }
}

impl From<SerializedTuiSection> for contract::Section {
    fn from(section: SerializedTuiSection) -> Self {
        Self {
            name: section.name,
            label: section.label,
            rows: wire_rows(section.rows),
        }
    }
}

impl TryFrom<contract::VisualRenderResponse> for RenderTuiVisualPresentedResponse {
    type Error = String;

    fn try_from(response: contract::VisualRenderResponse) -> Result<Self, Self::Error> {
        let page = response
            .page
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| "invalid embedded page".to_owned())?;
        Ok(Self {
            response: RenderTuiVisualResponse {
                version: response.version,
                render_mode: response.render_mode,
                title: response.title,
                timeout_ms: response.timeout_ms,
                rows: rows(response.rows),
                anchors: response.anchors.into_iter().map(Into::into).collect(),
            },
            presentation: SerializedTuiToolPresentation {
                summary: response.summary,
                target: response.target,
                sections: response.sections.into_iter().map(Into::into).collect(),
            },
            page,
        })
    }
}

impl From<RenderTuiVisualPresentedResponse> for contract::VisualRenderResponse {
    fn from(presented: RenderTuiVisualPresentedResponse) -> Self {
        let RenderTuiVisualPresentedResponse {
            response,
            presentation,
            page,
        } = presented;
        Self {
            version: response.version,
            render_mode: response.render_mode,
            title: response.title,
            timeout_ms: response.timeout_ms,
            rows: wire_rows(response.rows),
            anchors: response.anchors.into_iter().map(Into::into).collect(),
            summary: presentation.summary,
            target: presentation.target,
            sections: presentation.sections.into_iter().map(Into::into).collect(),
            page: page.and_then(|page| serde_json::to_value(page).ok()),
        }
    }
}

impl From<RenderTuiVisualResponse> for contract::VisualRenderResponse {
    fn from(response: RenderTuiVisualResponse) -> Self {
        RenderTuiVisualPresentedResponse::from(response).into()
    }
}

impl TryFrom<contract::ArtifactChunkData> for SerializedTuiArtifactChunk {
    type Error = String;

    fn try_from(chunk: contract::ArtifactChunkData) -> Result<Self, Self::Error> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(chunk.bytes_base64)
            .map_err(|_| "invalid artifact chunk bytes".to_owned())?;
        Ok(Self {
            tool_call_id: chunk.tool_call_id,
            artifact_id: chunk.artifact_id,
            reference_key: chunk.reference_key,
            producer_plugin_id: chunk.producer_plugin_id,
            schema: chunk.schema,
            schema_version: chunk.schema_version,
            content_type: chunk.content_type,
            offset: chunk.offset,
            total_bytes: chunk.total_bytes,
            revision: chunk.revision,
            finalized: chunk.finalized,
            bytes,
        })
    }
}

impl From<SerializedTuiArtifactChunk> for contract::ArtifactChunkData {
    fn from(chunk: SerializedTuiArtifactChunk) -> Self {
        Self {
            tool_call_id: chunk.tool_call_id,
            artifact_id: chunk.artifact_id,
            reference_key: chunk.reference_key,
            producer_plugin_id: chunk.producer_plugin_id,
            schema: chunk.schema,
            schema_version: chunk.schema_version,
            content_type: chunk.content_type,
            offset: chunk.offset,
            total_bytes: chunk.total_bytes,
            revision: chunk.revision,
            finalized: chunk.finalized,
            bytes_base64: base64::engine::general_purpose::STANDARD.encode(chunk.bytes),
        }
    }
}

impl TryFrom<contract::ArtifactChunkDelivery> for SerializedTuiArtifactChunkRequest {
    type Error = String;

    fn try_from(delivery: contract::ArtifactChunkDelivery) -> Result<Self, Self::Error> {
        Ok(Self {
            version: delivery.version,
            adapter_id: delivery.adapter_id,
            chunk: delivery.chunk.try_into()?,
        })
    }
}

impl From<SerializedTuiArtifactChunkRequest> for contract::ArtifactChunkDelivery {
    fn from(request: SerializedTuiArtifactChunkRequest) -> Self {
        Self {
            version: request.version,
            adapter_id: request.adapter_id,
            chunk: request.chunk.into(),
        }
    }
}
