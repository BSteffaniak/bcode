#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Optional BMUX integration: tells the BMUX pane that Bcode runs in what its session is doing.
//!
//! BMUX needs nothing from Bcode and Bcode nothing from BMUX. Without the marker that BMUX
//! gives each pane, this plugin registers nothing.

#[cfg(feature = "tui")]
mod report;

use bmux_plugin_sdk::author::{Declarations, Plugin};

/// BMUX integration plugin.
#[derive(Default)]
pub struct BmuxPlugin;

impl Plugin for BmuxPlugin {
    fn declare(_: &mut Declarations<Self>) {}
}

bcode_plugin_sdk::declared_plugin!(
    BmuxPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [],
    frontend = product_registrations(),
);

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = registrations.with_frontend(tui_registry);
    registrations
}

/// The terminal frontend: a status reporter in a BMUX pane, and nothing elsewhere.
#[cfg(feature = "tui")]
#[must_use]
pub fn tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    report::registry(std::env::var(report::MARKER_ENV).ok())
}
