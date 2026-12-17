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
//! 1. Keep one notification subscription open with [`AtlasPluginHost::subscribe`]. Pass every
//!    snapshot to [`AtlasPlugins::apply_notifications`]; it lists the enabled providers and what
//!    changed. When the stream ends, or subscribing fails, call
//!    [`AtlasPlugins::notifications_lost`] and subscribe again after
//!    [`PluginLimits::retry_after_ms`]; the next snapshot resynchronizes every provider once.
//!    Nothing is polled: providers push their changes.
//! 2. Call [`AtlasPlugins::tasks`] with the graph, the view's grouping and the visible
//!    sessions; run each task with [`run_task`] concurrently with other driver work.
//! 3. Pass each [`PluginCompletion`] to [`AtlasPlugins::complete`], which writes plugin nodes
//!    into the [`crate::graph::WorldGraph`].
//! 4. Pass the [`AtlasPlugins`] as [`crate::layout::LayoutInput::plugins`] so plugin grouping
//!    strategies resolve, and relayout when its [`AtlasPlugins::revision`] or the graph's
//!    revision changes. Plugin nodes are placed like sessions and receive planner tiers like
//!    any other node; their data is always resident at the catalog tier.
//! 5. Draw plugin nodes from [`bcode_atlas_models::plugin::NodePresentation::at_band`] and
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
    AtlasPluginHost, PluginCallError, PluginNotifications, decorate, describe, group, list_nodes,
};
pub use state::{
    AtlasPlugins, NodeSet, PluginCompletion, PluginLimits, PluginOutcome, PluginTask,
    PluginTaskInput, ProviderStatus, run_task,
};
