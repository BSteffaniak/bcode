#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Terminal Markdown reader plugin for Bcode.

#[cfg(feature = "tui")]
/// Plugin-owned CLI parsing and orchestration.
pub mod cli;
#[cfg(feature = "tui")]
/// Plugin-owned sequential terminal output.
pub mod output;
#[cfg(feature = "tui")]
/// Plugin-owned interactive pager state.
pub mod pager;
#[cfg(feature = "tui")]
/// Plugin-owned terminal lifecycle and event handling.
pub mod terminal;

use bmux_plugin_sdk::author::{Declarations, Plugin};

/// Register standalone pager actions for effective registry discovery.
#[cfg(feature = "tui")]
#[must_use]
pub fn tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    for action in pager::keymap_actions() {
        registry.register_keymap_action(action);
    }
    registry
}

/// Terminal Markdown reader plugin.
#[derive(Default)]
pub struct ReadPlugin;

impl Plugin for ReadPlugin {
    fn declare(_: &mut Declarations<Self>) {}
}

/// Return the plugin-owned local CLI contribution for bundled hosts.
#[cfg(feature = "tui")]
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

bcode_plugin_sdk::declared_plugin!(
    ReadPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [],
    frontend = product_registrations(),
);

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(tui_registry),
        cli: Some(cli::registration()),
        ..registrations
    };
    registrations
}

#[cfg(test)]
mod tests {
    #[test]
    fn definition_is_the_embedded_declaration() {
        assert_eq!(super::plugin_definition().metadata.plugin_id, "bcode.read");
    }

    #[cfg(feature = "tui")]
    #[test]
    fn frontend_carries_the_command_line() {
        let registration = super::product_registrations().cli.expect("command line");
        assert_eq!((registration.command)().get_name(), "read");
    }
}
