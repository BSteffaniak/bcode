#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Terminal HTML viewer plugin for Bcode: `bcode open <file|url|->` renders HTML files and web
//! pages in the terminal, the way `bcode read` renders Markdown.
//!
//! * Print mode lays the page out once at the terminal width and writes it to stdout.
//! * Interactive mode (`-i`) is a full-screen viewer: scripts run under the `[page]` script
//!   policy, controls take focus and input, links navigate with back and forward history.
//! * Subresources follow `[page.sources]` and are fetched with the page resource fetcher
//!   ([`bcode_page::resources`]); a page opened from a URL may `fetch()` from its own origin.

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

use bcode_plugin_sdk::prelude::*;

/// Terminal HTML viewer plugin.
#[derive(Default)]
pub struct OpenPlugin;

impl RustPlugin for OpenPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        crate::product_registrations()
    }
}

/// Return the plugin-owned local CLI contribution for bundled hosts.
#[cfg(feature = "tui")]
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::define_plugin!(serial OpenPlugin, include_str!("../bcode-plugin.toml"));

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli::registration()),
        ..registrations
    };
    registrations
}

/// Bind this implementation to the host's invocation-scoped capability resolver.
/// The resolver must retain live cancellation, caller provenance and authorized bridges.
#[must_use]
pub fn plugin_definition_with_host(
    host: impl Fn(
        bcode_plugin_sdk::definition::PluginCreateContext,
    ) -> std::sync::Arc<dyn bcode_plugin_sdk::definition::ProductInvocationHost>
    + Send
    + Sync
    + 'static,
) -> bcode_plugin_sdk::definition::PluginDefinition {
    bcode_plugin_sdk::definition::rust_plugin_definition_with_host::<OpenPlugin>(
        plugin_definition().metadata,
        host,
    )
}
