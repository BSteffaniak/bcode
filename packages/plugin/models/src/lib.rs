#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Portable plugin discovery metadata, independent of native loading and renderers.
//!
//! These types retain the manifest/discovery field representation. Optional fields
//! and serde defaults preserve existing decoding; schema versions in config metadata
//! describe plugin-owned schemas, not host implementation versions.

pub mod activation;
pub mod composer;
pub mod harness;
pub mod interaction_controller;
pub mod keymap;
pub mod notification;
pub mod partial_json;
pub mod tui_card;
pub mod tui_selection;
pub mod tui_visual;

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Plugin service execution concurrency policy.
/// The existing externally tagged serde representation is retained.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginConcurrency {
    /// Allow unconstrained concurrent plugin execution.
    #[default]
    Concurrent,
    /// Serialize invocations for this plugin on a dedicated worker.
    Exclusive,
    /// Allow at most this many concurrent invocations of this plugin; zero is treated as one.
    Limited(usize),
}

/// Portable plugin executor status snapshot; field representation is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginExecutorStatus {
    pub plugin_id: String,
    pub concurrency: PluginConcurrency,
    /// Invocations doing work. Passive notification watches are not counted here.
    pub running: usize,
    /// Open passive notification watches (`plugin-notification/v1` `watch`). They wait for changes
    /// on behalf of subscribers and are not work: they never keep a daemon from idling.
    #[serde(default)]
    pub watching: usize,
    pub queued: usize,
    pub queued_control: usize,
    pub queued_query: usize,
    pub queued_tool_execution: usize,
    pub queued_model_provider: usize,
    pub queued_event_delivery: usize,
    pub queued_service: usize,
    pub completed: u64,
    pub failed: u64,
}

/// Command palette/action contribution declared by a plugin manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandContribution {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    /// Surface the manifest names for the command, such as `palette`; free-form text.
    #[serde(default)]
    pub surface: Option<String>,
}

/// Command contribution with plugin ownership attached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginOwnedCommandContribution {
    pub plugin_id: String,
    pub command: PluginCommandContribution,
}

/// Plugin-owned config alias declaration from a plugin manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfigAlias {
    /// User-facing top-level config section or dotted path.
    pub section: String,
    /// Optional reason, normally `legacy`, `compatibility`, or `short_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Resolved plugin config extension metadata with plugin ownership attached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfigExtension {
    pub plugin_id: String,
    pub section: Option<String>,
    pub aliases: Vec<PluginConfigAlias>,
    /// Ownership labels for plugin-owned config categories.
    pub categories: Vec<String>,
    /// Version of the plugin-owned config schema.
    pub schema_version: Option<u16>,
    /// Path exactly as the manifest declares it; a relative one is not resolved.
    pub schema_file: Option<PathBuf>,
}

impl PluginConfigExtension {
    /// Return the primary config section plus manifest-declared aliases.
    #[must_use]
    pub fn sections(&self) -> Vec<&str> {
        self.section
            .iter()
            .map(String::as_str)
            .chain(self.aliases.iter().map(|alias| alias.section.as_str()))
            .collect()
    }
}

/// Plugin default selection mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PluginSelectionMode {
    /// Enable all candidates unless disabled.
    All,
    /// Enable only explicitly selected plugin IDs.
    #[default]
    Explicit,
}

/// Plugin enable/disable selection policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSelection {
    pub mode: PluginSelectionMode,
    /// Selected plugin IDs; consulted only in [`PluginSelectionMode::Explicit`].
    pub enabled: BTreeSet<String>,
    /// Plugin IDs that are never enabled, even when also listed in `enabled`.
    pub disabled: BTreeSet<String>,
}

impl Default for PluginSelection {
    fn default() -> Self {
        Self {
            mode: PluginSelectionMode::Explicit,
            enabled: BTreeSet::new(),
            disabled: BTreeSet::new(),
        }
    }
}

impl PluginSelection {
    /// Return a policy where all discovered plugins are enabled unless disabled.
    #[must_use]
    pub fn all_enabled() -> Self {
        Self {
            mode: PluginSelectionMode::All,
            ..Self::default()
        }
    }

    /// Return true when the plugin ID is enabled by this selection policy.
    #[must_use]
    pub fn is_enabled(&self, plugin_id: &str) -> bool {
        if self.disabled.contains(plugin_id) {
            return false;
        }
        match self.mode {
            PluginSelectionMode::All => true,
            PluginSelectionMode::Explicit => self.enabled.contains(plugin_id),
        }
    }
}

/// Loaded route for a manifest-declared visual adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginVisualAdapterRoute {
    pub plugin_id: String,
    pub adapter_id: String,
    /// Payload schema the adapter renders.
    pub schema: String,
    pub service_interface_id: String,
    /// Surfaces the adapter supports; empty means every surface.
    pub surfaces: Vec<String>,
    /// Higher values take precedence.
    pub priority: i32,
    /// Whether the adapter wins a priority tie when its plugin produced the payload.
    pub producer_default: bool,
    pub render_mode: PluginVisualAdapterRenderMode,
}

impl PluginVisualAdapterRoute {
    /// Return this route's stable user-facing adapter reference.
    #[must_use]
    pub fn adapter_reference(&self) -> String {
        format!("{}/{}", self.plugin_id, self.adapter_id)
    }
}

/// How a visual adapter's rows should be composed into host transcript chrome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginVisualAdapterRenderMode {
    /// Rows sit inside the host header and chrome.
    #[default]
    Inline,
    /// Rows sit inside the host chrome under the adapter's title.
    TranscriptBlock,
    /// Rows draw their own header; the host header shows only while not expanded.
    FullBlock,
}
