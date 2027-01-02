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

pub mod agent;
mod check;
mod cli;
mod finish;
mod git;
mod init;
mod job;
mod only_tests;
mod plan;
mod reply;
mod seal;
mod work;

/// Integration helpers for driving `work`, `review`, and `mention` against an offline fake
/// provider from workspace tests.
pub mod testing {
    use crate::{
        agent::Agents,
        finish,
        job::{Job, Part},
        reply::{Ended, Files, mention, review},
        work::Work,
    };
    use std::path::{Path, PathBuf};

    /// Outcome returned by [`run_review`] or [`run_mention`] when the agent did not finish
    /// normally.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ReplyEnded {
        /// The agent failed on this request.
        Failed(String),
        /// The sign-in was refused or its limit was reached.
        Spent(String),
        /// The daily run limit was reached.
        Limit(String),
    }

    impl From<Ended> for ReplyEnded {
        fn from(ended: Ended) -> Self {
            match ended {
                Ended::Failed(why) => Self::Failed(why),
                Ended::Spent(why) => Self::Spent(why),
                Ended::Limit(why) => Self::Limit(why),
            }
        }
    }

    /// Runs `work` for the named parts and returns the JSON reports written into `reports`.
    ///
    /// # Errors
    /// Returns an error if `job_toml` fails to parse or the work run/report loading fails.
    pub fn run_work(
        root: &Path,
        job_toml: &str,
        parts: &[(String, String)],
        agents: &Agents,
        reports: &Path,
    ) -> Result<Vec<serde_json::Value>, String> {
        let job: Job = toml::from_str(job_toml).map_err(|error| error.to_string())?;
        let parts = parts
            .iter()
            .map(|(name, path)| Part {
                name: name.clone(),
                path: path.clone(),
            })
            .collect();
        Work {
            root,
            job: &job,
            agents,
            guidance: "",
            readers: None,
        }
        .run(parts, 1, reports)?;
        finish::reports(reports)?
            .into_iter()
            .map(|report| serde_json::to_value(report).map_err(|error| error.to_string()))
            .collect()
    }

    /// Runs the `review` answer stage in `place` with rules loaded from `rules_root`.
    ///
    /// # Errors
    /// Returns [`ReplyEnded`] if loading rules fails or the review stage ends without findings.
    pub fn run_review(
        rules_root: &Path,
        agents: &Agents,
        place: &Path,
    ) -> Result<serde_json::Value, ReplyEnded> {
        let rules = review::Rules::load(rules_root).map_err(ReplyEnded::Failed)?;
        let found = review::answer(agents, &rules, place).map_err(ReplyEnded::from)?;
        serde_json::to_value(found).map_err(|error| ReplyEnded::Failed(error.to_string()))
    }

    /// Runs the `mention` answer stage in `place` with rules loaded from `rules_root`.
    ///
    /// # Errors
    /// Returns an error if loading rules or serializing the produced result fails.
    pub fn run_mention(
        rules_root: &Path,
        agents: &Agents,
        place: &Path,
    ) -> Result<(serde_json::Value, Option<ReplyEnded>), String> {
        let rules = mention::Rules::load(rules_root)?;
        let (made, ended) = mention::answer(agents, &rules, place);
        let made = serde_json::to_value(made).map_err(|error| error.to_string())?;
        Ok((made, ended.map(ReplyEnded::from)))
    }

    /// Writes a read/edit commit snapshot into `place` and returns its serialized `Files` record.
    ///
    /// # Errors
    /// Returns an error if creating the git worktree snapshot or serializing it fails.
    pub fn write_files_snapshot(
        root: &Path,
        commit: &str,
        place: PathBuf,
    ) -> Result<serde_json::Value, String> {
        let files = Files::of(root, commit, place)?;
        serde_json::to_value(files).map_err(|error| error.to_string())
    }

    /// Returns a copy of `agents` that sets or clears one child-process environment variable
    /// during offline tests.
    #[must_use]
    pub fn with_env(agents: &Agents, name: &str, value: Option<&str>) -> Agents {
        let mut copy = agents.clone();
        copy.test_env
            .insert(name.to_owned(), value.map(str::to_owned));
        copy
    }

    /// Returns a copy of `agents` that redirects a bundled API provider's `base_url` to an
    /// offline local stub server while keeping its generated auth profile, dialect, and catalog
    /// provider settings unchanged.
    #[must_use]
    pub fn with_base_url(agents: &Agents, base_url: &str) -> Agents {
        let mut copy = agents.clone();
        copy.test_base_url = Some(base_url.to_owned());
        copy
    }
}

use bmux_plugin_sdk::author::{Declarations, Plugin};

/// Commands for agents in workflows.
#[derive(Default)]
pub struct GithubAgentsPlugin;

impl Plugin for GithubAgentsPlugin {
    fn declare(_: &mut Declarations<Self>) {}
}

bcode_plugin_sdk::declared_plugin!(
    GithubAgentsPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [],
    frontend = bcode_plugin_sdk::definition::ProductRegistrations {
        cli: vec![cli::registration()],
        ..Default::default()
    },
);
