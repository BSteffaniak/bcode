//! Plugin extension contracts for Atlas (milestone M6).
//!
//! A plugin takes part in Atlas by declaring the [`ATLAS_PLUGIN_INTERFACE_ID`] service in its
//! manifest and answering its operations with the typed, JSON-serialized payloads below. Every
//! contribution is display data only: it affects how the plugin's own nodes, zones and badges
//! are presented on the plane, never authorization, dispatch or the presentation of other
//! producers' units.
//!
//! * **Node providers** ([`OP_LIST_NODES`]) contribute nodes of the kinds the plugin declares.
//!   Discovery is paged and bounded.
//! * **Groupers** ([`OP_GROUP`]) add zone strategies, selected in a view as
//!   [`crate::GroupingStrategy::Plugin`] with a [`qualified_id`].
//! * **Panel decorations** ([`OP_DECORATE`]) add badges and a status line to session panels.
//! * **View presets** are named [`ViewSettings`] returned by [`OP_DESCRIBE`].
//!
//! # Change notifications
//!
//! Hosts never poll. A provider whose contributions change pushes notifications by answering
//! the generic
//! [`OP_WATCH_NOTIFICATIONS`](bcode_plugin_models::notification::OP_WATCH_NOTIFICATIONS)
//! operation on this interface (see [`bcode_plugin_models::notification`]), naming what changed
//! with the scopes below: [`SCOPE_CONTRIBUTIONS`], [`SCOPE_NODES`], [`SCOPE_GROUPS`] and
//! [`SCOPE_DECORATIONS`]. Unknown scopes, and notifications without scopes, make the host
//! re-read everything of that provider. A provider that does not push is read once when it
//! appears and again only when the host resynchronizes (after a reconnect).
//!
//! # Presentation
//!
//! Node presentation reuses the serialized visual vocabulary plugins already produce for tool
//! units: semantic [`SerializedTuiStyleRole`]s, and a [`SerializedTuiToolPresentation`] body
//! with a one-line summary, a target and named sections of styled rows. Those types are
//! renderer-neutral despite their historical names: roles are resolved by each renderer's
//! theme. [`NodePresentation::at_band`] selects what each [`DetailBand`] shows, so every
//! frontend draws plugin nodes the same way without plugin-specific code. A node kind may
//! additionally name a serialized visual adapter (the existing
//! `bcode.tui-visual-adapter/v1` contract) for a richer renderer-specific body; the generic
//! presentation always remains the fallback.
//!
//! # Compatibility
//!
//! Every request and response carries `contract_version`. Hosts send
//! [`ATLAS_PLUGIN_CONTRACT_VERSION`]; plugins answer with a version they implement, and hosts
//! reject responses outside [`MIN_ATLAS_PLUGIN_CONTRACT_VERSION`]..=
//! [`ATLAS_PLUGIN_CONTRACT_VERSION`] rather than guessing. Within a version, unknown fields are
//! ignored, so additive fields stay compatible.
//!
//! Version 2 replaced revision polling with change notifications: the `nodes_revision`
//! operation and the `refresh_ms` description field are gone. Version 1 providers remain
//! accepted; hosts ignore their `refresh_ms` and never call `nodes_revision`.

use std::path::PathBuf;

use bcode_plugin_models::tui_visual::{
    SerializedTuiSection, SerializedTuiStyleRole, SerializedTuiToolPresentation, bounded_line,
    bounded_optional_line, valid_section_name,
};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};

use crate::{DetailBand, PluginNodeKey, ViewSettings};

/// Versioned service interface a plugin declares in its manifest to contribute to Atlas.
pub const ATLAS_PLUGIN_INTERFACE_ID: &str = "bcode.atlas/v1";
/// Current contract version.
pub const ATLAS_PLUGIN_CONTRACT_VERSION: u32 = 2;
/// Oldest contract version hosts accept.
pub const MIN_ATLAS_PLUGIN_CONTRACT_VERSION: u32 = 1;

/// Describe the plugin's contributions: [`DescribeRequest`] → [`AtlasContributions`].
pub const OP_DESCRIBE: &str = "describe";
/// Read one page of nodes: [`ListNodesRequest`] → [`NodePage`].
pub const OP_LIST_NODES: &str = "list_nodes";
/// Assign sessions to zone segments: [`GroupRequest`] → [`GroupResponse`].
pub const OP_GROUP: &str = "group";
/// Decorate session panels: [`DecorateRequest`] → [`DecorateResponse`].
pub const OP_DECORATE: &str = "decorate";

/// Maximum node kinds, groupers and view presets in one description (each).
pub const MAX_DECLARATIONS: usize = 16;
/// Maximum nodes in one page.
pub const MAX_NODE_PAGE: usize = 64;
/// Maximum working directories or sessions in one scope (each).
pub const MAX_SCOPE_ENTRIES: usize = 64;
/// Maximum subjects in one group or decorate request.
pub const MAX_SUBJECTS: usize = 128;
/// Maximum badges on one node or panel.
pub const MAX_BADGES: usize = 4;
/// Maximum UTF-8 bytes of a node key or page cursor.
pub const MAX_KEY_BYTES: usize = 256;
/// Maximum UTF-8 bytes of a title or display label.
pub const MAX_TITLE_BYTES: usize = 128;
/// Maximum UTF-8 bytes of a badge label.
pub const MAX_BADGE_LABEL_BYTES: usize = 24;
/// Maximum UTF-8 bytes of a description, badge detail or status line.
pub const MAX_DETAIL_BYTES: usize = 256;
/// Maximum UTF-8 bytes of a zone segment.
pub const MAX_SEGMENT_BYTES: usize = 96;
/// Maximum serialized bytes of a node's visual-adapter payload.
pub const MAX_VISUAL_PAYLOAD_BYTES: usize = 16 * 1024;
/// Rows of each section shown at [`DetailBand::Outline`].
pub const OUTLINE_SECTION_ROWS: usize = 3;

/// Notification scope: the provider's description changed; the host describes it again,
/// which also re-reads its nodes, groups and decorations.
pub const SCOPE_CONTRIBUTIONS: &str = "contributions";
/// Notification scope: the provider's nodes changed; the host re-reads its pages.
pub const SCOPE_NODES: &str = "nodes";
/// Notification scope: zone assignments of the provider's groupers changed.
pub const SCOPE_GROUPS: &str = "groups";
/// Notification scope: the provider's panel decorations changed.
pub const SCOPE_DECORATIONS: &str = "decorations";

/// Whether `version` is a contract version hosts accept.
#[must_use]
pub const fn supported_version(version: u32) -> bool {
    version >= MIN_ATLAS_PLUGIN_CONTRACT_VERSION && version <= ATLAS_PLUGIN_CONTRACT_VERSION
}

/// The view-wide identity of a plugin-local grouper or preset ID: `<plugin>/<id>`.
#[must_use]
pub fn qualified_id(plugin: &str, id: &str) -> String {
    format!("{plugin}/{id}")
}

/// Split a [`qualified_id`] into `(plugin, id)`.
#[must_use]
pub fn split_qualified_id(qualified: &str) -> Option<(&str, &str)> {
    qualified
        .rsplit_once('/')
        .filter(|(plugin, id)| !plugin.is_empty() && !id.is_empty())
}

/// Whether `id` is a valid kind, grouper or preset identifier: lowercase ASCII letters,
/// digits, `_`, `-` and dot-separated segments, at most 64 bytes.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    valid_section_name(id)
}

/// Whether `key` is a valid node key or cursor: 1..=[`MAX_KEY_BYTES`] bytes without control
/// characters.
#[must_use]
pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_BYTES && !key.chars().any(char::is_control)
}

/// Request for [`OP_DESCRIBE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescribeRequest {
    /// Contract version the host speaks.
    pub contract_version: u32,
}

impl Default for DescribeRequest {
    fn default() -> Self {
        Self {
            contract_version: ATLAS_PLUGIN_CONTRACT_VERSION,
        }
    }
}

/// Everything a plugin contributes to Atlas, returned by [`OP_DESCRIBE`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtlasContributions {
    /// Contract version of this response.
    pub contract_version: u32,
    /// Node kinds the plugin provides; empty when it provides no nodes.
    #[serde(default)]
    pub node_kinds: Vec<NodeKindDeclaration>,
    /// Zone grouping strategies.
    #[serde(default)]
    pub groupers: Vec<GrouperDeclaration>,
    /// Named view presets.
    #[serde(default)]
    pub view_presets: Vec<ViewPreset>,
    /// Whether the plugin answers [`OP_DECORATE`].
    #[serde(default)]
    pub decorations: bool,
}

impl AtlasContributions {
    /// An empty description at the current contract version.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            contract_version: ATLAS_PLUGIN_CONTRACT_VERSION,
            node_kinds: Vec::new(),
            groupers: Vec::new(),
            view_presets: Vec::new(),
            decorations: false,
        }
    }

    /// Bound text fields in place and drop entries past [`MAX_DECLARATIONS`].
    pub fn normalize(&mut self) {
        self.node_kinds.truncate(MAX_DECLARATIONS);
        self.groupers.truncate(MAX_DECLARATIONS);
        self.view_presets.truncate(MAX_DECLARATIONS);
        for kind in &mut self.node_kinds {
            kind.label = bounded_line(&kind.label, MAX_TITLE_BYTES);
            kind.description = bounded_optional_line(kind.description.as_deref(), MAX_DETAIL_BYTES);
        }
        for grouper in &mut self.groupers {
            grouper.label = bounded_line(&grouper.label, MAX_TITLE_BYTES);
            grouper.description =
                bounded_optional_line(grouper.description.as_deref(), MAX_DETAIL_BYTES);
        }
        for preset in &mut self.view_presets {
            preset.label = bounded_line(&preset.label, MAX_TITLE_BYTES);
            preset.description =
                bounded_optional_line(preset.description.as_deref(), MAX_DETAIL_BYTES);
        }
    }

    /// Validate a normalized description.
    ///
    /// # Errors
    ///
    /// Returns an error when:
    /// * the contract version is unsupported;
    /// * an identifier is invalid or repeated within its list;
    /// * a label is blank.
    pub fn validate(&self) -> Result<(), String> {
        if !supported_version(self.contract_version) {
            return Err(format!(
                "unsupported atlas contract version {}",
                self.contract_version
            ));
        }
        unique_ids(self.node_kinds.iter().map(|kind| (&kind.kind, &kind.label)))?;
        unique_ids(
            self.groupers
                .iter()
                .map(|grouper| (&grouper.id, &grouper.label)),
        )?;
        unique_ids(
            self.view_presets
                .iter()
                .map(|preset| (&preset.id, &preset.label)),
        )?;
        for kind in &self.node_kinds {
            if let Some(visual) = &kind.visual
                && visual.schema.trim().is_empty()
            {
                return Err("blank node visual schema".to_owned());
            }
        }
        Ok(())
    }

    /// The declared node kind `kind`.
    #[must_use]
    pub fn node_kind(&self, kind: &str) -> Option<&NodeKindDeclaration> {
        self.node_kinds
            .iter()
            .find(|declaration| declaration.kind == kind)
    }
}

impl Default for AtlasContributions {
    fn default() -> Self {
        Self::new()
    }
}

fn unique_ids<'a>(entries: impl Iterator<Item = (&'a String, &'a String)>) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    for (id, label) in entries {
        if !valid_id(id) || !seen.insert(id) {
            return Err(format!("invalid or repeated identifier {id:?}"));
        }
        if label.is_empty() {
            return Err(format!("blank label for {id:?}"));
        }
    }
    Ok(())
}

/// One node kind a plugin provides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeKindDeclaration {
    /// Plugin-local kind identifier (see [`valid_id`]).
    pub kind: String,
    /// Display label, such as "Worktree".
    pub label: String,
    /// Optional description.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional rich renderer adapter for this kind's nodes.
    #[serde(default)]
    pub visual: Option<NodeVisualDeclaration>,
}

/// A serialized visual adapter that renders a node kind's [`PluginNode::visual`] payload.
///
/// The adapter is an ordinary `[[visual_adapters]]` manifest entry of the same plugin for
/// `schema` at `schema_version`, invoked through `bcode.tui-visual-adapter/v1`. Renderers
/// without it, or whose call fails, draw the generic [`NodePresentation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeVisualDeclaration {
    /// Artifact schema the adapter is declared for.
    pub schema: String,
    /// Schema version of node payloads.
    pub schema_version: u32,
    /// ID of the plugin's own `[[visual_adapters]]` entry that renders the payload. Renderers
    /// invoke the producing plugin's `bcode.tui-visual-adapter/v1` service with it; without
    /// one they draw the generic presentation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
}

/// One zone grouping strategy a plugin provides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrouperDeclaration {
    /// Plugin-local identifier; views select `GroupingStrategy::Plugin(qualified_id(..))`.
    pub id: String,
    /// Display label, such as "Branch".
    pub label: String,
    /// Optional description.
    #[serde(default)]
    pub description: Option<String>,
}

/// A named view preset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewPreset {
    /// Plugin-local identifier.
    pub id: String,
    /// Display label, such as "Worktrees".
    pub label: String,
    /// Optional description.
    #[serde(default)]
    pub description: Option<String>,
    /// The settings a view created from this preset starts with.
    pub settings: ViewSettings,
}

/// What a node-discovery request covers.
///
/// The host lists what the plane currently shows, so a provider can scope discovery to it
/// (for example, the repositories of visible sessions). Providers may ignore it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NodeScope {
    /// Distinct working directories of resident sessions, at most [`MAX_SCOPE_ENTRIES`].
    #[serde(default)]
    pub working_directories: Vec<PathBuf>,
    /// Resident sessions a provider may attach nodes to, at most [`MAX_SCOPE_ENTRIES`].
    #[serde(default)]
    pub sessions: Vec<SessionId>,
}

impl NodeScope {
    /// Drop entries past [`MAX_SCOPE_ENTRIES`], sort and de-duplicate.
    pub fn normalize(&mut self) {
        self.working_directories.sort();
        self.working_directories.dedup();
        self.working_directories.truncate(MAX_SCOPE_ENTRIES);
        self.sessions.sort();
        self.sessions.dedup();
        self.sessions.truncate(MAX_SCOPE_ENTRIES);
    }
}

/// Request for [`OP_LIST_NODES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListNodesRequest {
    /// Contract version the host speaks.
    pub contract_version: u32,
    /// What to cover.
    pub scope: NodeScope,
    /// Opaque cursor from the previous page; `None` starts from the beginning.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Largest page the host accepts, at most [`MAX_NODE_PAGE`].
    pub limit: u32,
}

/// One page of nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePage {
    /// Contract version of this response.
    pub contract_version: u32,
    /// Nodes on this page, at most the requested limit.
    #[serde(default)]
    pub nodes: Vec<PluginNode>,
    /// Cursor for the next page, when more remain.
    #[serde(default)]
    pub next_cursor: Option<String>,
    /// Revision of the provider's node set this page was read at.
    pub revision: u64,
}

/// One node a plugin contributes to the plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginNode {
    /// Plugin-owned stable key (see [`valid_key`]); the host pairs it with the plugin ID to
    /// form [`crate::NodeId::Plugin`].
    pub key: String,
    /// A declared [`NodeKindDeclaration::kind`].
    pub kind: String,
    /// Where the node sits.
    pub parent: NodeParent,
    /// Renderer-neutral presentation.
    pub presentation: NodePresentation,
    /// What snapping or activating the node does, beyond flying to it.
    #[serde(default)]
    pub activation: Option<NodeActivation>,
    /// Payload for the kind's [`NodeVisualDeclaration`] adapter, at most
    /// [`MAX_VISUAL_PAYLOAD_BYTES`] serialized.
    #[serde(default)]
    pub visual: Option<serde_json::Value>,
}

impl PluginNode {
    /// Bound presentation text in place.
    pub fn normalize(&mut self) {
        self.presentation.normalize();
    }

    /// Validate a normalized node against its provider's description.
    ///
    /// # Errors
    ///
    /// Returns an error when:
    /// * the key or a same-plugin parent key is invalid, or the node is its own parent;
    /// * the kind is not declared;
    /// * the presentation is invalid (see [`NodePresentation::validate`]);
    /// * an activation names an invalid command or surface;
    /// * a visual payload is present without a declared adapter, or is too large.
    pub fn validate(&self, contributions: &AtlasContributions) -> Result<(), String> {
        if !valid_key(&self.key) {
            return Err("invalid node key".to_owned());
        }
        let Some(kind) = contributions.node_kind(&self.kind) else {
            return Err(format!("undeclared node kind {:?}", self.kind));
        };
        if let NodeParent::Node { key } = &self.parent
            && (!valid_key(key) || key == &self.key)
        {
            return Err("invalid parent node key".to_owned());
        }
        self.presentation.validate()?;
        if let Some(activation) = &self.activation {
            activation.validate()?;
        }
        if let Some(visual) = &self.visual {
            if kind.visual.is_none() {
                return Err("visual payload without a declared adapter".to_owned());
            }
            let bytes = serde_json::to_vec(visual).map_or(usize::MAX, |bytes| bytes.len());
            if bytes > MAX_VISUAL_PAYLOAD_BYTES {
                return Err("visual payload too large".to_owned());
            }
        }
        Ok(())
    }

    /// The node's plane identity when contributed by `plugin`.
    #[must_use]
    pub fn node_key(&self, plugin: &str) -> PluginNodeKey {
        PluginNodeKey {
            plugin: plugin.to_owned(),
            key: self.key.clone(),
        }
    }
}

/// Where a plugin node sits on the plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeParent {
    /// Top level, in the zone a session with these facts would be grouped into under the
    /// view's grouping (project, worktree, date). Facts that are absent leave the node at the
    /// enclosing level.
    Zone {
        /// Working directory used by directory-based grouping.
        #[serde(default)]
        working_directory: Option<PathBuf>,
        /// Creation time used by date grouping, in Unix milliseconds.
        #[serde(default)]
        created_at_ms: Option<u64>,
    },
    /// Nested inside a session panel, beside its children.
    Session {
        /// The parent session.
        session_id: SessionId,
    },
    /// Nested inside another node of the same plugin.
    Node {
        /// The parent node's key.
        key: String,
    },
}

/// A short labelled marker with a semantic role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtlasBadge {
    /// Short label, at most [`MAX_BADGE_LABEL_BYTES`].
    pub label: String,
    /// Semantic role resolved by the renderer's theme; `None` is plain text.
    #[serde(default)]
    pub role: Option<SerializedTuiStyleRole>,
    /// Longer explanation for hover or detail bands, at most [`MAX_DETAIL_BYTES`].
    #[serde(default)]
    pub detail: Option<String>,
}

impl AtlasBadge {
    /// A badge with `label` and `role`.
    #[must_use]
    pub fn new(label: impl Into<String>, role: Option<SerializedTuiStyleRole>) -> Self {
        Self {
            label: label.into(),
            role,
            detail: None,
        }
    }

    fn normalize(&mut self) {
        self.label = bounded_line(&self.label, MAX_BADGE_LABEL_BYTES);
        self.detail = bounded_optional_line(self.detail.as_deref(), MAX_DETAIL_BYTES);
    }
}

fn normalize_badges(badges: &mut Vec<AtlasBadge>) {
    for badge in badges.iter_mut() {
        badge.normalize();
    }
    badges.retain(|badge| !badge.label.is_empty());
    badges.truncate(MAX_BADGES);
}

/// Renderer-neutral presentation of one plugin node.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NodePresentation {
    /// One-line title, at most [`MAX_TITLE_BYTES`].
    pub title: String,
    /// Primary status: its role colours the node's dot and its label follows the title.
    #[serde(default)]
    pub status: Option<AtlasBadge>,
    /// Further badges, at most [`MAX_BADGES`].
    #[serde(default)]
    pub badges: Vec<AtlasBadge>,
    /// Summary, target and named sections, in the tool presentation vocabulary.
    #[serde(default)]
    pub body: SerializedTuiToolPresentation,
}

impl NodePresentation {
    /// A presentation with only a title.
    #[must_use]
    pub fn titled(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    /// Bound text fields in place.
    pub fn normalize(&mut self) {
        self.title = bounded_line(&self.title, MAX_TITLE_BYTES);
        if let Some(status) = &mut self.status {
            status.normalize();
        }
        if self
            .status
            .as_ref()
            .is_some_and(|status| status.label.is_empty())
        {
            self.status = None;
        }
        normalize_badges(&mut self.badges);
        self.body.normalize();
    }

    /// Validate a normalized presentation.
    ///
    /// # Errors
    ///
    /// Returns an error when the title is blank or the body violates the tool presentation
    /// bounds (section count, names, rows and text limits).
    pub fn validate(&self) -> Result<(), String> {
        if self.title.is_empty() {
            return Err("blank node title".to_owned());
        }
        self.body.validate()
    }

    /// What a renderer draws for this node at `band`.
    ///
    /// * `Point`: only the status, whose role colours the dot.
    /// * `Label`: title and status.
    /// * `Card`: adds badges, summary and target.
    /// * `Outline`: adds each section's label and first [`OUTLINE_SECTION_ROWS`] rows.
    /// * `Condensed` and `Live`: every section in full.
    #[must_use]
    pub fn at_band(&self, band: DetailBand) -> BandPresentation<'_> {
        let mut view = BandPresentation {
            title: None,
            status: self.status.as_ref(),
            badges: &[],
            summary: None,
            target: None,
            sections: Vec::new(),
        };
        if band >= DetailBand::Label {
            view.title = Some(&self.title);
        }
        if band >= DetailBand::Card {
            view.badges = &self.badges;
            view.summary = self.body.summary.as_deref();
            view.target = self.body.target.as_deref();
        }
        if band >= DetailBand::Outline {
            let rows = if band == DetailBand::Outline {
                OUTLINE_SECTION_ROWS
            } else {
                usize::MAX
            };
            view.sections = self
                .body
                .sections
                .iter()
                .map(|section| BandSection::of(section, rows))
                .collect();
        }
        view
    }
}

/// The part of a [`NodePresentation`] drawn at one band.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandPresentation<'a> {
    /// Title, from `Label` up.
    pub title: Option<&'a str>,
    /// Status, at every band (`Point` uses only its role).
    pub status: Option<&'a AtlasBadge>,
    /// Badges, from `Card` up.
    pub badges: &'a [AtlasBadge],
    /// Summary line, from `Card` up.
    pub summary: Option<&'a str>,
    /// Target line, from `Card` up.
    pub target: Option<&'a str>,
    /// Sections, from `Outline` up.
    pub sections: Vec<BandSection<'a>>,
}

/// One section drawn at a band, possibly cut to its first rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandSection<'a> {
    /// The section.
    pub section: &'a SerializedTuiSection,
    /// Rows to draw.
    pub rows: &'a [bcode_plugin_models::tui_visual::SerializedTuiRow],
    /// Rows left out at this band.
    pub hidden_rows: usize,
}

impl<'a> BandSection<'a> {
    fn of(section: &'a SerializedTuiSection, max_rows: usize) -> Self {
        let shown = section.rows.len().min(max_rows);
        Self {
            section,
            rows: &section.rows[..shown],
            hidden_rows: section.rows.len() - shown,
        }
    }
}

/// What activating (snapping, or pressing Enter on) a node does beyond flying to it.
///
/// Commands and surfaces are resolved against the contributing plugin's own declarations; a
/// renderer that cannot open the target only flies to the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeActivation {
    /// Fly to and select a session.
    Session {
        /// Target session.
        session_id: SessionId,
    },
    /// Invoke one of the plugin's command contributions.
    Command {
        /// The plugin's command ID.
        command_id: String,
    },
    /// Open one of the plugin's renderer-native surfaces (a `[[tui_surfaces]]` kind).
    Surface {
        /// Surface kind.
        surface: String,
    },
}

impl NodeActivation {
    /// Validate identifiers.
    ///
    /// # Errors
    ///
    /// Returns an error when a command or surface identifier is blank, too long or contains
    /// control characters.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Session { .. } => Ok(()),
            Self::Command { command_id: id } | Self::Surface { surface: id } => {
                if valid_key(id) {
                    Ok(())
                } else {
                    Err("invalid activation identifier".to_owned())
                }
            }
        }
    }
}

/// Facts about one session given to groupers and decorators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubject {
    /// The session.
    pub session_id: SessionId,
    /// Its working directory.
    pub working_directory: PathBuf,
    /// Its parent session, when it is a child.
    #[serde(default)]
    pub parent_id: Option<SessionId>,
    /// Creation time in Unix milliseconds.
    pub created_at_ms: u64,
}

/// Request for [`OP_GROUP`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRequest {
    /// Contract version the host speaks.
    pub contract_version: u32,
    /// A declared [`GrouperDeclaration::id`].
    pub grouper: String,
    /// Sessions to assign, at most [`MAX_SUBJECTS`].
    pub subjects: Vec<SessionSubject>,
}

/// Zone segments for the sessions of a [`GroupRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupResponse {
    /// Contract version of this response.
    pub contract_version: u32,
    /// One entry per assigned session; sessions left out stay ungrouped at this level.
    #[serde(default)]
    pub assignments: Vec<GroupAssignment>,
}

/// One session's zone segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupAssignment {
    /// The session.
    pub session_id: SessionId,
    /// Stable segment key, at most [`MAX_SEGMENT_BYTES`]; `None` leaves the session ungrouped
    /// at this level.
    #[serde(default)]
    pub segment: Option<String>,
}

/// Normalize a zone segment: one bounded line without `/`; blank becomes `None`.
#[must_use]
pub fn normalize_segment(segment: Option<&str>) -> Option<String> {
    bounded_optional_line(segment, MAX_SEGMENT_BYTES).map(|segment| segment.replace('/', "∕"))
}

/// Request for [`OP_DECORATE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecorateRequest {
    /// Contract version the host speaks.
    pub contract_version: u32,
    /// Sessions to decorate, at most [`MAX_SUBJECTS`].
    pub subjects: Vec<SessionSubject>,
}

/// Decorations for the sessions of a [`DecorateRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecorateResponse {
    /// Contract version of this response.
    pub contract_version: u32,
    /// One entry per decorated session; sessions left out carry no decoration from this
    /// plugin.
    #[serde(default)]
    pub decorations: Vec<PanelDecoration>,
}

/// Plugin-owned badges and status for one session panel. Display data only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelDecoration {
    /// Decorated session.
    pub session_id: SessionId,
    /// Badges, at most [`MAX_BADGES`].
    #[serde(default)]
    pub badges: Vec<AtlasBadge>,
    /// One status line, at most [`MAX_DETAIL_BYTES`].
    #[serde(default)]
    pub status: Option<String>,
}

impl PanelDecoration {
    /// Bound text fields in place.
    pub fn normalize(&mut self) {
        normalize_badges(&mut self.badges);
        self.status = bounded_optional_line(self.status.as_deref(), MAX_DETAIL_BYTES);
    }

    /// Whether nothing remains to draw.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.badges.is_empty() && self.status.is_none()
    }

    /// What a session panel draws from this decoration at `band`.
    ///
    /// * `Point`: nothing.
    /// * `Label`: the first badge.
    /// * `Card`: every badge.
    /// * `Outline` and above: every badge and the status line.
    #[must_use]
    pub fn at_band(&self, band: DetailBand) -> (&[AtlasBadge], Option<&str>) {
        match band {
            DetailBand::Point => (&[], None),
            DetailBand::Label => (&self.badges[..self.badges.len().min(1)], None),
            DetailBand::Card => (&self.badges, None),
            DetailBand::Outline | DetailBand::Condensed | DetailBand::Live => {
                (&self.badges, self.status.as_deref())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bcode_plugin_models::tui_visual::{SerializedTuiRow, SerializedTuiSpan};

    use super::*;
    use crate::GroupingStrategy;

    fn contributions() -> AtlasContributions {
        AtlasContributions {
            node_kinds: vec![NodeKindDeclaration {
                kind: "worktree".into(),
                label: "Worktree".into(),
                description: None,
                visual: None,
            }],
            groupers: vec![GrouperDeclaration {
                id: "branch".into(),
                label: "Branch".into(),
                description: None,
            }],
            view_presets: vec![ViewPreset {
                id: "worktrees".into(),
                label: "Worktrees".into(),
                description: None,
                settings: ViewSettings {
                    grouping: vec![
                        GroupingStrategy::Project,
                        GroupingStrategy::Plugin(qualified_id("bcode.worktree", "branch")),
                    ],
                    ..ViewSettings::default()
                },
            }],
            decorations: true,
            ..AtlasContributions::new()
        }
    }

    fn row(text: &str) -> SerializedTuiRow {
        SerializedTuiRow {
            spans: vec![SerializedTuiSpan {
                text: text.into(),
                ..SerializedTuiSpan::default()
            }],
        }
    }

    fn node() -> PluginNode {
        PluginNode {
            key: "wt:/repo/.bcode/worktrees/auth".into(),
            kind: "worktree".into(),
            parent: NodeParent::Zone {
                working_directory: Some("/repo/.bcode/worktrees/auth".into()),
                created_at_ms: None,
            },
            presentation: NodePresentation {
                title: "auth\nsecond line".into(),
                status: Some(AtlasBadge::new(
                    "clean",
                    Some(SerializedTuiStyleRole::Success),
                )),
                badges: vec![
                    AtlasBadge::new("", None),
                    AtlasBadge::new("feature/auth", None),
                ],
                body: SerializedTuiToolPresentation {
                    summary: Some("3 sessions".into()),
                    target: Some("/repo/.bcode/worktrees/auth".into()),
                    sections: vec![SerializedTuiSection {
                        name: "sessions".into(),
                        label: Some("Sessions".into()),
                        rows: (0..5).map(|n| row(&format!("session {n}"))).collect(),
                    }],
                },
            },
            activation: Some(NodeActivation::Command {
                command_id: "command.work-tree.attach".into(),
            }),
            visual: None,
        }
    }

    #[test]
    fn contributions_normalize_and_validate() {
        let mut described = contributions();
        described.normalize();
        described.validate().unwrap();

        // A version 1 description with its retired refresh interval still decodes.
        let legacy: AtlasContributions =
            serde_json::from_str(r#"{"contract_version":1,"refresh_ms":15000}"#).unwrap();
        legacy.validate().unwrap();

        let mut repeated = contributions();
        repeated.groupers.push(repeated.groupers[0].clone());
        assert!(repeated.validate().is_err());

        let future = AtlasContributions {
            contract_version: ATLAS_PLUGIN_CONTRACT_VERSION + 1,
            ..AtlasContributions::new()
        };
        assert!(future.validate().is_err());
    }

    #[test]
    fn nodes_normalize_validate_and_round_trip() {
        let described = contributions();
        let mut node = node();
        node.normalize();
        assert_eq!(node.presentation.title, "auth");
        assert_eq!(node.presentation.badges.len(), 1);
        node.validate(&described).unwrap();

        let text = serde_json::to_string(&node).unwrap();
        assert_eq!(serde_json::from_str::<PluginNode>(&text).unwrap(), node);

        let mut undeclared = node.clone();
        undeclared.kind = "review".into();
        assert!(undeclared.validate(&described).is_err());

        let mut own_parent = node.clone();
        own_parent.parent = NodeParent::Node {
            key: node.key.clone(),
        };
        assert!(own_parent.validate(&described).is_err());

        let mut visual = node.clone();
        visual.visual = Some(serde_json::json!({"a": 1}));
        assert!(visual.validate(&described).is_err());

        let mut blank = node;
        blank.presentation.title = " \n".into();
        blank.normalize();
        assert!(blank.validate(&described).is_err());
    }

    #[test]
    fn bands_reveal_presentation_progressively() {
        let mut node = node();
        node.normalize();
        let presentation = &node.presentation;

        let point = presentation.at_band(DetailBand::Point);
        assert!(point.title.is_none());
        assert!(point.status.is_some());

        let label = presentation.at_band(DetailBand::Label);
        assert_eq!(label.title, Some("auth"));
        assert!(label.badges.is_empty() && label.summary.is_none());

        let card = presentation.at_band(DetailBand::Card);
        assert_eq!(card.summary, Some("3 sessions"));
        assert_eq!(card.badges.len(), 1);
        assert_eq!(card.sections.len(), 0);

        let outline = presentation.at_band(DetailBand::Outline);
        assert_eq!(outline.sections[0].rows.len(), OUTLINE_SECTION_ROWS);
        assert_eq!(outline.sections[0].hidden_rows, 2);

        let condensed = presentation.at_band(DetailBand::Condensed);
        assert_eq!(condensed.sections[0].rows.len(), 5);
        assert_eq!(condensed.sections[0].hidden_rows, 0);
    }

    #[test]
    fn decorations_by_band() {
        let mut decoration = PanelDecoration {
            session_id: SessionId::new(),
            badges: vec![
                AtlasBadge::new("⎇ auth", None),
                AtlasBadge::new("dirty", None),
            ],
            status: Some("worktree auth\nignored".into()),
        };
        decoration.normalize();
        assert_eq!(decoration.status.as_deref(), Some("worktree auth"));
        assert_eq!(decoration.at_band(DetailBand::Point).0.len(), 0);
        assert_eq!(decoration.at_band(DetailBand::Label).0.len(), 1);
        assert_eq!(
            decoration.at_band(DetailBand::Card),
            (&decoration.badges[..], None)
        );
        assert_eq!(
            decoration.at_band(DetailBand::Live).1,
            Some("worktree auth")
        );
    }

    #[test]
    fn qualified_ids_and_segments() {
        let id = qualified_id("bcode.worktree", "branch");
        assert_eq!(split_qualified_id(&id), Some(("bcode.worktree", "branch")));
        assert_eq!(split_qualified_id("branch"), None);
        assert_eq!(
            normalize_segment(Some("feature/auth")).as_deref(),
            Some("feature∕auth")
        );
        assert_eq!(normalize_segment(Some("  ")), None);
    }

    #[test]
    fn scopes_are_bounded_and_sorted() {
        let mut scope = NodeScope {
            working_directories: (0..100)
                .rev()
                .map(|n| format!("/d/{n:03}").into())
                .collect(),
            sessions: Vec::new(),
        };
        scope.normalize();
        assert_eq!(scope.working_directories.len(), MAX_SCOPE_ENTRIES);
        assert_eq!(scope.working_directories[0], PathBuf::from("/d/000"));
    }
}
