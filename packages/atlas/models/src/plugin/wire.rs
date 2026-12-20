//! Conversions between the Atlas domain types and `atlas/v1`'s generated records.
//!
//! The host decodes responses into the domain types and only then normalizes and validates
//! them; plugins build domain types and answer with their records. A view preset's settings
//! cross as Atlas's persisted `ViewSettings` document, so presets read exactly as stored views
//! do (unset fields take their defaults).

use std::path::PathBuf;

use bcode_plugin_models::tui_visual::SerializedTuiToolPresentation;
use bcode_session_models::SessionId;

use super::{
    AtlasBadge, AtlasContributions, DecorateRequest, DecorateResponse, GroupAssignment,
    GroupRequest, GroupResponse, GrouperDeclaration, ListNodesRequest, NodeActivation,
    NodeKindDeclaration, NodePage, NodeParent, NodePresentation, NodeScope, NodeVisualDeclaration,
    PanelDecoration, PluginNode, SessionSubject, ViewPreset, contract,
};
use crate::ViewSettings;

fn path(path: PathBuf) -> String {
    path.into_os_string()
        .into_string()
        .unwrap_or_else(|path| path.to_string_lossy().into_owned())
}

fn collect<T, U: From<T>>(values: Vec<T>) -> Vec<U> {
    values.into_iter().map(U::from).collect()
}

impl From<NodeVisualDeclaration> for contract::NodeVisualDeclaration {
    fn from(declaration: NodeVisualDeclaration) -> Self {
        Self {
            schema: declaration.schema,
            schema_version: declaration.schema_version,
            adapter: declaration.adapter,
        }
    }
}

impl From<contract::NodeVisualDeclaration> for NodeVisualDeclaration {
    fn from(declaration: contract::NodeVisualDeclaration) -> Self {
        Self {
            schema: declaration.schema,
            schema_version: declaration.schema_version,
            adapter: declaration.adapter,
        }
    }
}

impl From<NodeKindDeclaration> for contract::NodeKindDeclaration {
    fn from(declaration: NodeKindDeclaration) -> Self {
        Self {
            kind: declaration.kind,
            label: declaration.label,
            description: declaration.description,
            visual: declaration.visual.map(Into::into),
        }
    }
}

impl From<contract::NodeKindDeclaration> for NodeKindDeclaration {
    fn from(declaration: contract::NodeKindDeclaration) -> Self {
        Self {
            kind: declaration.kind,
            label: declaration.label,
            description: declaration.description,
            visual: declaration.visual.map(Into::into),
        }
    }
}

impl From<GrouperDeclaration> for contract::GrouperDeclaration {
    fn from(declaration: GrouperDeclaration) -> Self {
        Self {
            id: declaration.id,
            label: declaration.label,
            description: declaration.description,
        }
    }
}

impl From<contract::GrouperDeclaration> for GrouperDeclaration {
    fn from(declaration: contract::GrouperDeclaration) -> Self {
        Self {
            id: declaration.id,
            label: declaration.label,
            description: declaration.description,
        }
    }
}

impl From<ViewPreset> for contract::ViewPreset {
    fn from(preset: ViewPreset) -> Self {
        Self {
            id: preset.id,
            label: preset.label,
            description: preset.description,
            settings: serde_json::to_value(&preset.settings).unwrap_or_default(),
        }
    }
}

impl TryFrom<contract::ViewPreset> for ViewPreset {
    type Error = String;

    fn try_from(preset: contract::ViewPreset) -> Result<Self, Self::Error> {
        let settings = serde_json::from_value::<ViewSettings>(preset.settings)
            .map_err(|error| format!("invalid settings of view preset {:?}: {error}", preset.id))?;
        Ok(Self {
            id: preset.id,
            label: preset.label,
            description: preset.description,
            settings,
        })
    }
}

impl From<AtlasContributions> for contract::AtlasContributions {
    fn from(contributions: AtlasContributions) -> Self {
        Self {
            node_kinds: collect(contributions.node_kinds),
            groupers: collect(contributions.groupers),
            view_presets: collect(contributions.view_presets),
            decorations: contributions.decorations,
        }
    }
}

impl TryFrom<contract::AtlasContributions> for AtlasContributions {
    type Error = String;

    fn try_from(contributions: contract::AtlasContributions) -> Result<Self, Self::Error> {
        Ok(Self {
            node_kinds: collect(contributions.node_kinds),
            groupers: collect(contributions.groupers),
            view_presets: contributions
                .view_presets
                .into_iter()
                .map(ViewPreset::try_from)
                .collect::<Result<_, _>>()?,
            decorations: contributions.decorations,
        })
    }
}

impl From<NodeScope> for contract::NodeScope {
    fn from(scope: NodeScope) -> Self {
        Self {
            working_directories: scope.working_directories.into_iter().map(path).collect(),
            sessions: scope.sessions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<contract::NodeScope> for NodeScope {
    fn from(scope: contract::NodeScope) -> Self {
        Self {
            working_directories: scope
                .working_directories
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            sessions: scope.sessions.into_iter().map(SessionId::from).collect(),
        }
    }
}

impl From<ListNodesRequest> for contract::ListNodesRequest {
    fn from(request: ListNodesRequest) -> Self {
        Self {
            scope: request.scope.into(),
            cursor: request.cursor,
            limit: request.limit,
        }
    }
}

impl From<contract::ListNodesRequest> for ListNodesRequest {
    fn from(request: contract::ListNodesRequest) -> Self {
        Self {
            scope: request.scope.into(),
            cursor: request.cursor,
            limit: request.limit,
        }
    }
}

impl From<NodeParent> for contract::NodeParent {
    fn from(parent: NodeParent) -> Self {
        match parent {
            NodeParent::Zone {
                working_directory,
                created_at_ms,
            } => Self::Zone {
                working_directory: working_directory.map(path),
                created_at_ms,
            },
            NodeParent::Session { session_id } => Self::Session {
                session_id: session_id.into(),
            },
            NodeParent::Node { key } => Self::Node { key },
        }
    }
}

impl From<contract::NodeParent> for NodeParent {
    fn from(parent: contract::NodeParent) -> Self {
        match parent {
            contract::NodeParent::Zone {
                working_directory,
                created_at_ms,
            } => Self::Zone {
                working_directory: working_directory.map(PathBuf::from),
                created_at_ms,
            },
            contract::NodeParent::Session { session_id } => Self::Session {
                session_id: session_id.into(),
            },
            contract::NodeParent::Node { key } => Self::Node { key },
        }
    }
}

impl From<AtlasBadge> for contract::AtlasBadge {
    fn from(badge: AtlasBadge) -> Self {
        Self {
            label: badge.label,
            role: badge.role.map(Into::into),
            detail: badge.detail,
        }
    }
}

impl From<contract::AtlasBadge> for AtlasBadge {
    fn from(badge: contract::AtlasBadge) -> Self {
        Self {
            label: badge.label,
            role: badge.role.map(Into::into),
            detail: badge.detail,
        }
    }
}

impl From<SerializedTuiToolPresentation> for contract::NodeBody {
    fn from(body: SerializedTuiToolPresentation) -> Self {
        Self {
            summary: body.summary,
            target: body.target,
            sections: collect(body.sections),
        }
    }
}

fn body(body: contract::NodeBody) -> SerializedTuiToolPresentation {
    SerializedTuiToolPresentation {
        summary: body.summary,
        target: body.target,
        sections: collect(body.sections),
    }
}

impl From<NodePresentation> for contract::NodePresentation {
    fn from(presentation: NodePresentation) -> Self {
        Self {
            title: presentation.title,
            status: presentation.status.map(Into::into),
            badges: collect(presentation.badges),
            body: presentation.body.into(),
        }
    }
}

impl From<contract::NodePresentation> for NodePresentation {
    fn from(presentation: contract::NodePresentation) -> Self {
        Self {
            title: presentation.title,
            status: presentation.status.map(Into::into),
            badges: collect(presentation.badges),
            body: body(presentation.body),
        }
    }
}

impl From<NodeActivation> for contract::NodeActivation {
    fn from(activation: NodeActivation) -> Self {
        match activation {
            NodeActivation::Session { session_id } => Self::Session {
                session_id: session_id.into(),
            },
            NodeActivation::Command { command_id } => Self::Command { command_id },
            NodeActivation::Surface { surface } => Self::Surface { surface },
        }
    }
}

impl From<contract::NodeActivation> for NodeActivation {
    fn from(activation: contract::NodeActivation) -> Self {
        match activation {
            contract::NodeActivation::Session { session_id } => Self::Session {
                session_id: session_id.into(),
            },
            contract::NodeActivation::Command { command_id } => Self::Command { command_id },
            contract::NodeActivation::Surface { surface } => Self::Surface { surface },
        }
    }
}

impl From<PluginNode> for contract::PluginNode {
    fn from(node: PluginNode) -> Self {
        Self {
            key: node.key,
            kind: node.kind,
            parent: node.parent.into(),
            presentation: node.presentation.into(),
            activation: node.activation.map(Into::into),
            visual: node.visual,
        }
    }
}

impl From<contract::PluginNode> for PluginNode {
    fn from(node: contract::PluginNode) -> Self {
        Self {
            key: node.key,
            kind: node.kind,
            parent: node.parent.into(),
            presentation: node.presentation.into(),
            activation: node.activation.map(Into::into),
            visual: node.visual,
        }
    }
}

impl From<NodePage> for contract::NodePage {
    fn from(page: NodePage) -> Self {
        Self {
            nodes: collect(page.nodes),
            next_cursor: page.next_cursor,
            revision: page.revision,
        }
    }
}

impl From<contract::NodePage> for NodePage {
    fn from(page: contract::NodePage) -> Self {
        Self {
            nodes: collect(page.nodes),
            next_cursor: page.next_cursor,
            revision: page.revision,
        }
    }
}

impl From<SessionSubject> for contract::SessionSubject {
    fn from(subject: SessionSubject) -> Self {
        Self {
            session_id: subject.session_id.into(),
            working_directory: path(subject.working_directory),
            parent_id: subject.parent_id.map(Into::into),
            created_at_ms: subject.created_at_ms,
        }
    }
}

impl From<contract::SessionSubject> for SessionSubject {
    fn from(subject: contract::SessionSubject) -> Self {
        Self {
            session_id: subject.session_id.into(),
            working_directory: subject.working_directory.into(),
            parent_id: subject.parent_id.map(Into::into),
            created_at_ms: subject.created_at_ms,
        }
    }
}

impl From<GroupRequest> for contract::GroupRequest {
    fn from(request: GroupRequest) -> Self {
        Self {
            grouper: request.grouper,
            subjects: collect(request.subjects),
        }
    }
}

impl From<contract::GroupRequest> for GroupRequest {
    fn from(request: contract::GroupRequest) -> Self {
        Self {
            grouper: request.grouper,
            subjects: collect(request.subjects),
        }
    }
}

impl From<GroupAssignment> for contract::GroupAssignment {
    fn from(assignment: GroupAssignment) -> Self {
        Self {
            session_id: assignment.session_id.into(),
            segment: assignment.segment,
        }
    }
}

impl From<contract::GroupAssignment> for GroupAssignment {
    fn from(assignment: contract::GroupAssignment) -> Self {
        Self {
            session_id: assignment.session_id.into(),
            segment: assignment.segment,
        }
    }
}

impl From<GroupResponse> for contract::GroupResponse {
    fn from(response: GroupResponse) -> Self {
        Self {
            assignments: collect(response.assignments),
        }
    }
}

impl From<contract::GroupResponse> for GroupResponse {
    fn from(response: contract::GroupResponse) -> Self {
        Self {
            assignments: collect(response.assignments),
        }
    }
}

impl From<DecorateRequest> for contract::DecorateRequest {
    fn from(request: DecorateRequest) -> Self {
        Self {
            subjects: collect(request.subjects),
        }
    }
}

impl From<contract::DecorateRequest> for DecorateRequest {
    fn from(request: contract::DecorateRequest) -> Self {
        Self {
            subjects: collect(request.subjects),
        }
    }
}

impl From<PanelDecoration> for contract::PanelDecoration {
    fn from(decoration: PanelDecoration) -> Self {
        Self {
            session_id: decoration.session_id.into(),
            badges: collect(decoration.badges),
            status: decoration.status,
        }
    }
}

impl From<contract::PanelDecoration> for PanelDecoration {
    fn from(decoration: contract::PanelDecoration) -> Self {
        Self {
            session_id: decoration.session_id.into(),
            badges: collect(decoration.badges),
            status: decoration.status,
        }
    }
}

impl From<DecorateResponse> for contract::DecorateResponse {
    fn from(response: DecorateResponse) -> Self {
        Self {
            decorations: collect(response.decorations),
        }
    }
}

impl From<contract::DecorateResponse> for DecorateResponse {
    fn from(response: contract::DecorateResponse) -> Self {
        Self {
            decorations: collect(response.decorations),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChildPlacementPolicy, GroupingStrategy};

    #[test]
    fn preset_settings_read_the_stored_view_settings_document() {
        // A partial stored document: unset fields take their defaults, as stored views do.
        let preset = ViewPreset::try_from(contract::ViewPreset {
            id: "gallery".into(),
            label: "Gallery".into(),
            description: None,
            settings: serde_json::json!({
                "child_placement": "side_gallery",
                "grouping": ["project", {"plugin": "bcode.worktree/branch"}],
            }),
        })
        .unwrap();
        assert_eq!(
            preset.settings.child_placement,
            ChildPlacementPolicy::SideGallery
        );
        assert_eq!(
            preset.settings.grouping,
            vec![
                GroupingStrategy::Project,
                GroupingStrategy::Plugin("bcode.worktree/branch".into()),
            ]
        );
        assert!(preset.settings.snap.magnetism);
        assert_eq!(
            ViewPreset::try_from(contract::ViewPreset::from(preset.clone())).unwrap(),
            preset
        );

        let invalid = contract::ViewPreset {
            settings: serde_json::json!({"grouping": "everything"}),
            ..contract::ViewPreset::from(preset)
        };
        assert!(ViewPreset::try_from(invalid).is_err());
    }
}
