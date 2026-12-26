//! Persisted per-view state: named views, pins and panel sizes.
//!
//! This is interactive user state. Frontends persist it to the user's state location and never
//! to declarative configuration.
//!
//! # Compatibility
//!
//! [`AtlasViewState::version`] identifies the representation. A build reads only versions it
//! knows ([`ViewStateCompatibility::Current`]); a newer version is reported as
//! [`ViewStateCompatibility::Unsupported`] and must be surfaced and left untouched rather than
//! interpreted or overwritten. Within one version, fields are additive with defaults, and a
//! writer preserves keys it does not understand where the storage format allows (see
//! `bcode_atlas::persistence`). A change that older builds cannot safely ignore bumps the
//! version.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{ChildPlacementPolicy, FrameId, NodeId, Point, Size, ViewSettings};

/// The view-state representation this build reads and writes.
pub const ATLAS_VIEW_STATE_VERSION: u32 = 1;

/// How a stored view-state version relates to this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewStateCompatibility {
    /// The version this build reads and writes.
    Current,
    /// A version this build does not know; the state must be surfaced and preserved.
    Unsupported {
        /// The stored version.
        found: u32,
    },
}

impl ViewStateCompatibility {
    /// Classify a stored version.
    #[must_use]
    pub const fn of(version: u32) -> Self {
        if version == ATLAS_VIEW_STATE_VERSION {
            Self::Current
        } else {
            Self::Unsupported { found: version }
        }
    }
}

/// A panel the user dragged, pinned at a position in its containing frame.
///
/// Pins are keyed by node *and* placement policy, so a pin made in the gallery does not move
/// the same session in the external graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinnedPlacement {
    /// Pinned node.
    pub node: NodeId,
    /// Placement policy the pin applies to.
    pub policy: ChildPlacementPolicy,
    /// Frame the position is expressed in. Layout ignores the pin unless this is the frame that
    /// contains the node.
    pub frame: FrameId,
    /// Top-left corner in `frame` units.
    pub position: Point,
}

/// A panel the user resized.
///
/// For a top-level or externally placed panel the size is its natural size in its own cells.
/// For a child nested inline or in a gallery it is the size of its slot in the parent's cells;
/// without a pin, layout uses only the height, and only for an inline child session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeSizeOverride {
    /// Resized node.
    pub node: NodeId,
    /// Placement policy the size applies to.
    pub policy: ChildPlacementPolicy,
    /// Chosen size.
    pub size: Size,
}

/// A named view: settings plus the pins and sizes made under it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NamedView {
    /// Display name, such as "All projects" or "Failures".
    pub name: String,
    /// View settings.
    pub settings: ViewSettings,
    /// Pinned panels; at most one per node and policy.
    pub pins: Vec<PinnedPlacement>,
    /// Resized panels; at most one per node and policy.
    pub sizes: Vec<NodeSizeOverride>,
}

impl NamedView {
    /// An empty view with default settings.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// The pin for `node` under `policy`.
    #[must_use]
    pub fn pin(&self, node: &NodeId, policy: ChildPlacementPolicy) -> Option<&PinnedPlacement> {
        self.pins
            .iter()
            .find(|pin| &pin.node == node && pin.policy == policy)
    }

    /// Pin a node, replacing any pin it had under the same policy.
    pub fn set_pin(&mut self, pin: PinnedPlacement) {
        self.pins
            .retain(|existing| !(existing.node == pin.node && existing.policy == pin.policy));
        self.pins.push(pin);
    }

    /// Remove `node`'s pin under `policy`, returning it.
    pub fn remove_pin(
        &mut self,
        node: &NodeId,
        policy: ChildPlacementPolicy,
    ) -> Option<PinnedPlacement> {
        let index = self
            .pins
            .iter()
            .position(|pin| &pin.node == node && pin.policy == policy)?;
        Some(self.pins.remove(index))
    }

    /// The size override for `node` under `policy`.
    #[must_use]
    pub fn size(&self, node: &NodeId, policy: ChildPlacementPolicy) -> Option<Size> {
        self.sizes
            .iter()
            .find(|entry| &entry.node == node && entry.policy == policy)
            .map(|entry| entry.size)
    }

    /// Set or clear (`None`) `node`'s size under `policy`.
    pub fn set_size(&mut self, node: NodeId, policy: ChildPlacementPolicy, size: Option<Size>) {
        self.sizes
            .retain(|entry| !(entry.node == node && entry.policy == policy));
        if let Some(size) = size {
            self.sizes.push(NodeSizeOverride { node, policy, size });
        }
    }
}

/// Everything Atlas persists for a user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AtlasViewState {
    /// Representation version; see the module documentation.
    pub version: u32,
    /// Key of the view shown at startup.
    pub active_view: Option<String>,
    /// Named views by stable key.
    pub views: BTreeMap<String, NamedView>,
}

impl Default for AtlasViewState {
    fn default() -> Self {
        Self {
            version: ATLAS_VIEW_STATE_VERSION,
            active_view: None,
            views: BTreeMap::new(),
        }
    }
}

impl AtlasViewState {
    /// How this state's version relates to this build.
    #[must_use]
    pub const fn compatibility(&self) -> ViewStateCompatibility {
        ViewStateCompatibility::of(self.version)
    }

    /// The active view, if it exists.
    #[must_use]
    pub fn active(&self) -> Option<&NamedView> {
        self.views.get(self.active_view.as_ref()?)
    }

    /// The view stored under `key`, created with default settings when absent.
    pub fn view_mut(&mut self, key: &str) -> &mut NamedView {
        self.views
            .entry(key.to_owned())
            .or_insert_with(|| NamedView::new(key))
    }
}

#[cfg(test)]
mod tests {
    use bcode_session_models::SessionId;

    use super::*;

    #[test]
    fn pins_and_sizes_are_unique_per_node_and_policy() {
        let node = NodeId::Session(SessionId::new());
        let mut view = NamedView::new("All");
        for x in [1.0, 2.0] {
            view.set_pin(PinnedPlacement {
                node: node.clone(),
                policy: ChildPlacementPolicy::InlineAtSpawn,
                frame: FrameId::Root,
                position: Point::new(x, 0.0),
            });
        }
        view.set_pin(PinnedPlacement {
            node: node.clone(),
            policy: ChildPlacementPolicy::ExternalGraph,
            frame: FrameId::Root,
            position: Point::new(9.0, 0.0),
        });
        assert_eq!(view.pins.len(), 2);
        assert_eq!(
            view.pin(&node, ChildPlacementPolicy::InlineAtSpawn)
                .unwrap()
                .position
                .x,
            2.0
        );
        view.set_size(
            node.clone(),
            ChildPlacementPolicy::InlineAtSpawn,
            Some(Size::new(4.0, 5.0)),
        );
        view.set_size(
            node.clone(),
            ChildPlacementPolicy::InlineAtSpawn,
            Some(Size::new(6.0, 7.0)),
        );
        assert_eq!(view.sizes.len(), 1);
        view.set_size(node.clone(), ChildPlacementPolicy::InlineAtSpawn, None);
        assert!(
            view.size(&node, ChildPlacementPolicy::InlineAtSpawn)
                .is_none()
        );
        assert!(
            view.remove_pin(&node, ChildPlacementPolicy::ExternalGraph)
                .is_some()
        );
    }

    #[test]
    fn unknown_versions_are_unsupported_not_guessed() {
        let state: AtlasViewState = serde_json::from_str(r#"{"version":7}"#).unwrap();
        assert_eq!(
            state.compatibility(),
            ViewStateCompatibility::Unsupported { found: 7 }
        );
        assert_eq!(
            AtlasViewState::default().compatibility(),
            ViewStateCompatibility::Current
        );
    }
}
