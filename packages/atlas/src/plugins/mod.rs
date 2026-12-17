//! Plugin extension points: plugin nodes, groupers, panel decorations and view presets.
//!
//! Plugins contribute through the [`bcode_atlas_models::plugin`] contracts. This module is
//! the host plumbing: it discovers enabled providers, calls them within bounds, validates
//! what they return, and feeds the results into the world graph (plugin nodes), layout
//! (through [`crate::grouping::PluginGrouper`]) and the renderer (decorations, presets).
//! Atlas itself owns no plugin-specific behaviour.
//!
//! # Driving plugins from a render loop
//!
//! 1. Call [`AtlasPlugins::tasks`] with the graph, the view's grouping and the visible
//!    sessions; run each task with [`run_task`] concurrently with other driver work.
//! 2. Pass each [`PluginCompletion`] to [`AtlasPlugins::complete`], which writes plugin nodes
//!    into the [`crate::graph::WorldGraph`].
//! 3. Pass the [`AtlasPlugins`] as [`crate::layout::LayoutInput::plugins`] so plugin grouping
//!    strategies resolve, and relayout when its [`AtlasPlugins::revision`] or the graph's
//!    revision changes. Plugin nodes are placed like sessions and receive planner tiers like
//!    any other node; their data is always resident at the catalog tier.
//! 4. Draw plugin nodes from [`bcode_atlas_models::plugin::NodePresentation::at_band`] and
//!    session decorations from [`AtlasPlugins::decorations`].

#[cfg(feature = "client")]
mod client;
mod fake;
mod host;
mod state;

#[cfg(feature = "client")]
pub use client::ClientPluginHost;
pub use fake::{FakePluginHost, FakeProvider};
pub use host::{
    AtlasPluginHost, PluginCallError, decorate, describe, group, list_nodes, nodes_revision,
};
pub use state::{
    AtlasPlugins, NodeSet, PluginCompletion, PluginLimits, PluginOutcome, PluginTask,
    PluginTaskInput, ProviderStatus, run_task,
};
