#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Agents in GitHub workflows: one for each part of a repository, many at once, one pull request.
//!
//! A run has four stages, each a job of the workflow. `plan` selects the parts and spreads them over
//! runners. `work` runs the agents, which hold no right to change anything on GitHub, and keeps their
//! changes as patches. `verify`, for a job that has such a check, checks the whole repository with
//! those changes. `finish` commits the patches and opens the pull request.
//!
//! Reviews of pull requests and answers to mentions have stages of their own, in `reply`.

mod agent;
mod check;
mod cli;
mod finish;
mod git;
mod init;
mod job;
mod only_tests;
mod plan;
#[allow(dead_code)] // The jobs that need the rest of it follow.
mod reply;
mod seal;
mod work;

use bmux_plugin_sdk::author::{Declarations, Plugin};

/// Commands for agents in workflows.
#[derive(Default)]
pub struct GithubAgentsPlugin;

impl Plugin for GithubAgentsPlugin {
    fn declare(_: &mut Declarations<Self>) {}
}

/// Return the plugin-owned local CLI contribution for bundled hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

bcode_plugin_sdk::declared_plugin!(
    GithubAgentsPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [],
    frontend = bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli::registration()),
        ..Default::default()
    },
);
