#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Claude Code session import provider plugin.
//!
//! Only session logs below the Claude Code `projects` directory and the configured paths are read, and
//! nothing there is changed.

mod branch;
mod log;
#[cfg(test)]
mod tests;

use bcode_session_import::{
    DiscoverImportableSessionsRequest, DiscoverImportableSessionsResponse, ImportFailure,
    ImportableSession, ListImportSourcesResponse, LoadImportableSessionRequest,
};
use bcode_session_import_jsonl as jsonl;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use log::ClaudeCodeLog;

const MANIFEST: &str = include_str!("../bcode-plugin.toml");

/// Claude Code session import provider plugin.
#[derive(Default)]
pub struct ClaudeCodeSessionImportPlugin {
    discovery: jsonl::Discovery,
}

impl Plugin for ClaudeCodeSessionImportPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_session_import::contract::v1::SessionImport>();
    }
}

impl bcode_session_import::contract::v1::SessionImport for ClaudeCodeSessionImportPlugin {
    /// The sources this provider exposes.
    ///
    /// # Errors
    ///
    /// Never fails.
    fn list_sources(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ListImportSourcesResponse>> + Send {
        std::future::ready(Ok(jsonl::list_sources::<ClaudeCodeLog>()))
    }

    /// Discover importable sessions from a bounded part of each log.
    ///
    /// # Errors
    ///
    /// The inner result fails when the configuration cannot be loaded, and as documented for
    /// [`jsonl::Discovery::discover`]. The outer result is always `Ok`.
    fn discover_sessions(
        &self,
        cx: &Call,
        request: DiscoverImportableSessionsRequest,
    ) -> impl Future<
        Output = author::Result<Result<DiscoverImportableSessionsResponse, ImportFailure>>,
    > + Send {
        let is_cancelled = || {
            cx.cancellation()
                .is_some_and(bmux_plugin_sdk::ServiceCancellation::is_cancelled)
        };
        std::future::ready(Ok(log::settings().and_then(|settings| {
            self.discovery
                .discover::<ClaudeCodeLog>(&settings, &request, is_cancelled)
        })))
    }

    /// Load one session for a one-time import.
    ///
    /// # Errors
    ///
    /// The inner result fails when the configuration cannot be loaded, and as documented for
    /// [`jsonl::load`]. The outer result is always `Ok`.
    fn load_session(
        &self,
        _cx: &Call,
        request: LoadImportableSessionRequest,
    ) -> impl Future<Output = author::Result<Result<ImportableSession, ImportFailure>>> + Send {
        std::future::ready(Ok(
            log::settings().and_then(|settings| jsonl::load::<ClaudeCodeLog>(&settings, &request))
        ))
    }
}

bcode_plugin_sdk::declared_plugin!(
    ClaudeCodeSessionImportPlugin,
    manifest = MANIFEST,
    provides = [(
        bcode_session_import::contract::SERVICE_DESCRIPTOR,
        bcode_session_import::bpdl::SERVICE_PACKAGES
    )],
);
