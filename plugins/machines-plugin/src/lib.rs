#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! `bcode machine`: create, reach and remove remote machines that run Bcode.
//!
//! This plugin knows no service. Every enabled plugin that serves `machine-provider/v1` offers its
//! machines here.

pub mod cli;
mod config;
mod providers;
mod setup;

use bcode_plugin_sdk::RustPlugin;

/// Machine commands. The plugin has no daemon-side behavior of its own.
#[derive(Default)]
pub struct MachinesPlugin;

impl RustPlugin for MachinesPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        bcode_plugin_sdk::definition::ProductRegistrations {
            cli: Some(cli::registration()),
            ..Default::default()
        }
    }
}

/// Return the plugin-owned local CLI contribution for bundled hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

bcode_plugin_sdk::define_plugin!(serial MachinesPlugin, include_str!("../bcode-plugin.toml"));
