#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Terminal HTML viewer plugin for Bcode: `bcode open <file|url|->` renders HTML files and web
//! pages in the terminal, the way `bcode read` renders Markdown.
//!
//! * Print mode lays the page out at the terminal width and writes it to stdout.
//! * Interactive mode (`-i`) is a full-screen viewer: scripts run under the `[page]` script
//!   policy, controls take focus and input, links navigate with back and forward history.
//! * Subresources follow `[page.sources]` (those on the page's own origin are never asked
//!   about) and are fetched with the page resource fetcher ([`bcode_page::resources`]); a page
//!   opened from a URL may `fetch()` from its own origin.

#[cfg(feature = "tui")]
/// Plugin-owned CLI parsing and orchestration.
pub mod cli;
#[cfg(feature = "tui")]
/// Loading pages: files, URLs and stdin, with their subresources.
pub mod load;
#[cfg(feature = "tui")]
/// Plugin-owned sequential terminal output.
mod output;
#[cfg(feature = "tui")]
/// Laying pages out and printing them.
pub mod render;
#[cfg(feature = "tui")]
/// The full-screen viewer.
pub mod viewer;

use bmux_plugin_sdk::author::{Declarations, Plugin};

/// Terminal HTML viewer plugin.
#[derive(Default)]
pub struct OpenPlugin;

impl Plugin for OpenPlugin {
    fn declare(_: &mut Declarations<Self>) {}
}

/// Return the plugin-owned local CLI contribution for bundled hosts.
#[cfg(feature = "tui")]
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

bcode_plugin_sdk::declared_plugin!(
    OpenPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [],
    frontend = product_registrations(),
);

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli::registration()),
        ..registrations
    };
    registrations
}

#[cfg(test)]
mod tests {
    #[test]
    fn definition_is_the_embedded_declaration() {
        assert_eq!(super::plugin_definition().metadata.plugin_id, "bcode.open");
    }

    #[cfg(feature = "tui")]
    #[test]
    fn frontend_carries_the_command_line() {
        let registration = super::product_registrations().cli.expect("command line");
        assert_eq!((registration.command)().get_name(), "open");
    }
}
