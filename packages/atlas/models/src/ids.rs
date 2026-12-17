//! Stable identities of plane nodes and frames.

use std::fmt;

use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};

/// Path of grouping keys identifying a zone, outermost first.
///
/// Each segment is the stable key a grouping strategy produced (for example
/// `project:/home/me/repo` then `worktree:feature-auth`). The same sessions under the same
/// settings always yield the same path, so zone identities survive reloads and relayouts.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ZoneKey(pub Vec<String>);

impl ZoneKey {
    /// The root zone (no grouping), which contains every top-level node.
    #[must_use]
    pub const fn root() -> Self {
        Self(Vec::new())
    }

    /// Nesting depth; the root zone has depth zero.
    #[must_use]
    pub const fn depth(&self) -> usize {
        self.0.len()
    }

    /// The enclosing zone, or `None` for the root zone.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        let (_, rest) = self.0.split_last()?;
        Some(Self(rest.to_vec()))
    }

    /// This zone extended by one nested segment.
    #[must_use]
    pub fn child(&self, segment: impl Into<String>) -> Self {
        let mut path = self.0.clone();
        path.push(segment.into());
        Self(path)
    }

    /// The innermost segment, or `None` for the root zone.
    #[must_use]
    pub fn leaf(&self) -> Option<&str> {
        self.0.last().map(String::as_str)
    }
}

/// Identity of a node contributed by a plugin (milestone M6 extension point).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PluginNodeKey {
    /// Contributing plugin identifier.
    pub plugin: String,
    /// Plugin-owned stable key, unique within the plugin.
    pub key: String,
}

/// Stable identity of one node on the plane.
///
/// Identities derive only from durable facts (a session ID, a grouping path, a plugin key),
/// never from load order or layout position, so pins and sizes keyed by `NodeId` remain valid
/// across restarts.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeId {
    /// A Bcode session panel.
    Session(SessionId),
    /// A grouping zone.
    Zone(ZoneKey),
    /// A plugin-contributed node.
    Plugin(PluginNodeKey),
}

impl NodeId {
    /// The session this node presents, when it is a session node.
    #[must_use]
    pub const fn session_id(&self) -> Option<SessionId> {
        match self {
            Self::Session(id) => Some(*id),
            Self::Zone(_) | Self::Plugin(_) => None,
        }
    }

    /// Whether this node is a session panel.
    #[must_use]
    pub const fn is_session(&self) -> bool {
        matches!(self, Self::Session(_))
    }
}

impl From<SessionId> for NodeId {
    fn from(id: SessionId) -> Self {
        Self::Session(id)
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(id) => write!(formatter, "session:{id}"),
            Self::Zone(zone) => write!(formatter, "zone:{}", zone.0.join("/")),
            Self::Plugin(key) => write!(formatter, "plugin:{}:{}", key.plugin, key.key),
        }
    }
}

/// Identity of a coordinate frame.
///
/// The root frame holds zones and top-level panels. Every panel that can contain nested
/// content owns a frame named after its node, whose local units are that panel's cells.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameId {
    /// The world frame containing zones and top-level nodes.
    Root,
    /// The local frame owned by a node's panel.
    Node(NodeId),
}

impl FrameId {
    /// The frame owned by `node`'s panel.
    #[must_use]
    pub const fn of(node: NodeId) -> Self {
        Self::Node(node)
    }

    /// The node owning this frame, or `None` for the root frame.
    #[must_use]
    pub const fn owner(&self) -> Option<&NodeId> {
        match self {
            Self::Root => None,
            Self::Node(node) => Some(node),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_paths_nest_and_unwind() {
        let project = ZoneKey::root().child("project:/repo");
        let worktree = project.child("worktree:auth");
        assert_eq!(worktree.depth(), 2);
        assert_eq!(worktree.parent(), Some(project.clone()));
        assert_eq!(project.parent(), Some(ZoneKey::root()));
        assert_eq!(ZoneKey::root().parent(), None);
        assert_eq!(worktree.leaf(), Some("worktree:auth"));
    }

    #[test]
    fn node_ids_round_trip_through_json() {
        let ids = [
            NodeId::Session(SessionId::new()),
            NodeId::Zone(ZoneKey::root().child("date:2026-12-17")),
            NodeId::Plugin(PluginNodeKey {
                plugin: "workflow".into(),
                key: "run:7".into(),
            }),
        ];
        for id in ids {
            let text = serde_json::to_string(&id).unwrap();
            assert_eq!(serde_json::from_str::<NodeId>(&text).unwrap(), id);
        }
    }
}
