#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! `bcode machine`: create, reach and remove remote machines that run Bcode.
//!
//! This plugin knows no service. Every enabled plugin that serves `machine-provider/v1` offers its
//! machines here.

mod care;
mod carry;
mod channel;
mod choose;
mod claude;
pub mod cli;
mod config;
mod copy;
mod ending;
mod find;
#[cfg(test)]
#[path = "fleet_tests.rs"]
mod fleet;
mod github;
mod install;
mod layers;
mod look;
mod overview;
mod packs;
mod providers;
mod record;
mod rest;
mod run;
mod service;
mod setup;
mod share;
mod stores;
mod talk;
mod task;
mod unsaved;
mod work;

use bmux_plugin_sdk::author::{self, Declarations, Plugin};
use std::future::{Future, ready};

/// Machine commands.
#[derive(Default)]
pub struct MachinesPlugin;

impl Plugin for MachinesPlugin {
    fn declare(_: &mut Declarations<Self>) {}

    /// Go on with the work of machines that ended while this computer was off. This runs as the
    /// daemon starts.
    fn activate(
        &self,
        _cx: &mut author::Activation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        carry::wake();
        ready(Ok(()))
    }
}

/// Return the plugin-owned local CLI contribution for bundled hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

bcode_plugin_sdk::declared_plugin!(
    MachinesPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [],
    frontend = bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli::registration()),
        ..Default::default()
    },
);

#[cfg(test)]
mod tests {
    #[test]
    fn definition_is_the_embedded_declaration() {
        assert_eq!(
            super::plugin_definition().metadata.plugin_id,
            "bcode.machines"
        );
    }
}
