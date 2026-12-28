//! What a registry's visual adapters declare and render of transcript cards, the same in this
//! program and beside it.

use super::{
    PluginTuiHost, PluginTuiRegistry, PluginTuiToolPresentation, PluginTuiTranscriptHeader,
    PluginTuiVisualProjection, PluginTuiVisualRenderContext, PluginTuiVisualRenderMode,
};
use std::collections::{BTreeMap, BTreeSet};

/// Most rows of one visual and of each of its sections. Hosts show no more.
pub const MAX_PLUGIN_TUI_VISUAL_ROWS: usize = 2048;

/// Artifact references whose bytes a visual adapter takes
/// ([`super::PluginTuiVisualAdapter::artifact_references`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTuiArtifactReferences {
    /// Artifact kinds, each one that the adapter supports.
    pub kinds: Vec<String>,
    /// Exact keys of the references.
    pub keys: Vec<String>,
    /// Content type of the references, without parameters.
    pub media_type: String,
}

impl PluginTuiArtifactReferences {
    /// Whether these include the reference `key` of an artifact of `kind`.
    #[must_use]
    pub fn include(&self, kind: &str, key: &str, content_type: Option<&str>) -> bool {
        content_type.is_some_and(|content_type| {
            content_type.split(';').next().map(str::trim) == Some(self.media_type.as_str())
        }) && self.kinds.iter().any(|supported| supported == kind)
            && self.keys.iter().any(|taken| taken == key)
    }
}

/// Everything one visual adapter shows for one payload at one width: a host takes all of it or
/// nothing, so that rows, correspondence, header and sections always belong together.
#[derive(Debug, Clone, Default)]
pub struct PluginTuiVisual {
    /// How the host composes the rows.
    pub mode: PluginTuiVisualRenderMode,
    /// Hints for the host's header.
    pub header: PluginTuiTranscriptHeader,
    /// Rows with their anchors and source selection.
    pub projection: PluginTuiVisualProjection,
    /// Summary, target and named sections.
    pub tool: PluginTuiToolPresentation,
    /// The page that the visual embeds after its rows.
    pub page: Option<bcode_session_view_models::pages::PageRef>,
}

impl PluginTuiVisual {
    /// The visual within its bounds, with an invalid tool presentation left out. `None` if its
    /// anchors or its selection do not fit its rows.
    #[must_use]
    pub fn validated(mut self) -> Option<Self> {
        let PluginTuiVisualProjection {
            rows,
            anchors,
            selection,
        } = &mut self.projection;
        crate::tui_visual::validate_visual_anchors(anchors, rows.len()).ok()?;
        let mut selected = BTreeSet::new();
        if selection
            .iter()
            .any(|(row, source)| *row >= rows.len() || !selected.insert(*row) || !source.is_valid())
        {
            return None;
        }
        if rows.len() > MAX_PLUGIN_TUI_VISUAL_ROWS {
            rows.truncate(MAX_PLUGIN_TUI_VISUAL_ROWS);
            anchors.retain(|anchor| anchor.row < MAX_PLUGIN_TUI_VISUAL_ROWS);
            selection.retain(|(row, _)| *row < MAX_PLUGIN_TUI_VISUAL_ROWS);
        }
        self.tool = self.tool.into_bounded().unwrap_or_default();
        Some(self)
    }
}

impl PluginTuiRegistry {
    /// The visual adapters by id, with the artifact references each of them takes.
    #[must_use]
    pub const fn visual_adapters(&self) -> &BTreeMap<String, Vec<PluginTuiArtifactReferences>> {
        &self.visual_artifacts
    }

    /// Everything the adapter `adapter_id` shows for `payload`. `host` names the effective
    /// shortcuts, where there are any.
    ///
    /// `None` if the adapter does not support `kind`, or its result does not hold together.
    #[expect(
        clippy::must_use_candidate,
        reason = "Option already carries must-use semantics"
    )]
    pub fn render_visual(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
        host: Option<&dyn PluginTuiHost>,
    ) -> Option<PluginTuiVisual> {
        let adapter = self.visual_adapter(adapter_id, kind)?;
        PluginTuiVisual {
            projection: host.map_or_else(
                || adapter.projection(kind, payload, context),
                |host| adapter.projection_with_host(kind, payload, context, host),
            ),
            mode: adapter.render_mode(kind, payload),
            header: adapter.transcript_header(kind, payload),
            tool: adapter.tool_presentation(kind, payload, context),
            page: adapter.page(kind, payload),
        }
        .validated()
    }
}
