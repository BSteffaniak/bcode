//! Rich visuals of plugin nodes: `tui-visual-adapter/v1` renders, requested off the
//! render path and cached per node and revision.
//!
//! A node kind that declares a visual adapter ([`NodeVisualDeclaration::adapter`]) is rendered
//! by the producing plugin's adapter service once per payload revision. The paint reads the
//! cached rows ([`Visuals::visual`]); a stale answer stays drawn while its replacement is on
//! its way, and a failed call falls back to the generic presentation until another revision
//! (payload, adapter, width or theme) is rendered. Requests in flight and cached entries are
//! bounded.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use bcode_atlas_models::PluginNodeKey;
use bcode_atlas_models::plugin::{NodeVisualDeclaration, PluginNode};
use bcode_plugin_models::tui_visual::{
    MAX_SERIALIZED_TUI_VISUAL_ROWS, RenderTuiVisualRequest, SerializedTuiRow,
};

use crate::bands::{AdapterVisual, PluginData};
use crate::theme::AtlasTheme;

/// Renders requested at once at most.
pub const MAX_IN_FLIGHT: usize = 4;
/// Nodes whose visual is cached at most.
pub const MAX_CACHED: usize = 256;

/// One render to run: the request and the revision it renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualRequest {
    /// The node.
    pub node: PluginNodeKey,
    /// The revision (payload, adapter, width and theme) the answer is for.
    pub revision: u64,
    /// The adapter call.
    pub request: RenderTuiVisualRequest,
}

#[derive(Debug, Default)]
struct Entry {
    /// The rows drawn, and their revision.
    shown: Option<(u64, Vec<SerializedTuiRow>)>,
    /// The revision being rendered.
    pending: Option<u64>,
    /// The revision whose render failed (not asked again).
    failed: Option<u64>,
    /// When the node last asked for its visual (for eviction).
    used: u64,
}

/// The cache of plugin node visuals.
#[derive(Debug, Default)]
pub struct Visuals {
    entries: BTreeMap<PluginNodeKey, Entry>,
    clock: u64,
}

/// The revision of `node`'s visual drawn `width` cells wide by `adapter`.
fn revision(node: &PluginNode, adapter: &str, width: u16, theme: &AtlasTheme) -> u64 {
    let mut hasher = DefaultHasher::new();
    node.visual
        .as_ref()
        .map(ToString::to_string)
        .hash(&mut hasher);
    adapter.hash(&mut hasher);
    width.hash(&mut hasher);
    theme.hash(&mut hasher);
    hasher.finish()
}

impl Visuals {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// What `node` draws now: its rows when rendered (possibly for an older revision while
    /// the current one renders), else pending, failed or unavailable.
    #[must_use]
    pub fn visual(&self, node: &PluginNodeKey) -> AdapterVisual<'_> {
        let Some(entry) = self.entries.get(node) else {
            return AdapterVisual::Unavailable;
        };
        match (&entry.shown, entry.pending, entry.failed) {
            (Some((revision, rows)), ..) => AdapterVisual::Ready {
                rows,
                revision: *revision,
            },
            (None, Some(_), _) => AdapterVisual::Pending,
            (None, None, Some(_)) => AdapterVisual::Failed,
            (None, None, None) => AdapterVisual::Unavailable,
        }
    }

    /// The render `node` needs, if any: it is drawn `width` cells wide and its kind declares
    /// `declaration`. Nothing is asked while the current revision is shown or failed, while
    /// any render of this node is in flight, or while [`MAX_IN_FLIGHT`] renders run. A returned
    /// request counts as in flight until [`Self::complete`] answers it.
    pub fn want(
        &mut self,
        data: &PluginData<'_>,
        declaration: &NodeVisualDeclaration,
        width: u16,
        theme: &AtlasTheme,
    ) -> Option<VisualRequest> {
        let adapter = declaration.adapter.as_deref()?;
        data.node.visual.as_ref()?;
        self.clock += 1;
        let clock = self.clock;
        let revision = revision(data.node, adapter, width, theme);
        let in_flight = self
            .entries
            .values()
            .filter(|entry| entry.pending.is_some())
            .count();
        let entry = self.entries.entry(data.key.clone()).or_default();
        entry.used = clock;
        if entry
            .shown
            .as_ref()
            .is_some_and(|(shown, _)| *shown == revision)
            || entry.pending == Some(revision)
            || entry.failed == Some(revision)
            || entry.pending.is_some()
            || in_flight >= MAX_IN_FLIGHT
        {
            return None;
        }
        let request =
            crate::bands::plugin::adapter_request(data, declaration, adapter, width, theme)?;
        entry.pending = Some(revision);
        self.evict();
        Some(VisualRequest {
            node: data.key.clone(),
            revision,
            request,
        })
    }

    /// Record the answer for `node`'s `revision`; returns whether the node is still cached (and
    /// so may draw differently).
    pub fn complete(
        &mut self,
        node: &PluginNodeKey,
        revision: u64,
        result: Result<Vec<SerializedTuiRow>, String>,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(node) else {
            return false;
        };
        if entry.pending == Some(revision) {
            entry.pending = None;
        }
        if let Ok(rows) = result {
            entry.failed = None;
            entry.shown = Some((revision, rows));
        } else {
            entry.failed = Some(revision);
            // A failed render falls back to the generic presentation.
            entry.shown = None;
        }
        true
    }

    /// Forget nodes for which `keep` is false.
    pub fn retain(&mut self, keep: impl Fn(&PluginNodeKey) -> bool) {
        self.entries.retain(|node, _| keep(node));
    }

    /// Drop the least recently wanted entries beyond [`MAX_CACHED`] (never one rendering).
    fn evict(&mut self) {
        while self.entries.len() > MAX_CACHED {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.pending.is_none())
                .min_by_key(|(_, entry)| entry.used)
                .map(|(node, _)| node.clone())
            else {
                return;
            };
            self.entries.remove(&oldest);
        }
    }
}

/// The rows of an adapter's encoded answer, validated and bounded.
///
/// # Errors
/// Returns an error when the answer does not decode, fails the contract's validation, or
/// exceeds the row bound.
pub fn decode(payload: &[u8]) -> Result<Vec<SerializedTuiRow>, String> {
    let response = bcode_plugin_sdk::tui_visual::decode_render_response(payload)?.response;
    response.validate()?;
    if response.rows.len() > MAX_SERIALIZED_TUI_VISUAL_ROWS {
        return Err("too many visual rows".to_owned());
    }
    Ok(response.rows)
}
