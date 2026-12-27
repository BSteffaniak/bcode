#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The one command-line parser and runner of `bcode workflows` and `bcode-workflows`.
//!
//! Both entry points parse [`WorkflowsArgs`] and call [`execute`] with a [`WorkflowCliHost`],
//! which for both `bcode workflows` and `bcode-workflows` is a daemon-client host.
//! The interactive UI (`ui`, the default) runs `bcode_workflow_ui::run` over the same host.
//!
//! # Exit codes
//!
//! Commands that report a run's outcome (`run --wait`, `watch`) exit with:
//!
//! | Code | Meaning |
//! | --- | --- |
//! | 0 | completed |
//! | 1 | failed (failed, faulted or orphaned) |
//! | 2 | aborted |
//! | 3 | usage or validation error (bad arguments, unparsable input, an invalid definition, a rejected request) |
//! | 4 | infrastructure error (the host failed, or its feed closed) |
//!
//! Other commands exit 0 on success and 3 or 4 on failure by the same rules. A named-event
//! `signal` exits 3 when bindings listen to the event and every one of them rejects it.
//!
//! A request refused through a feed rather than by a call exits 4, not 3: with the
//! daemon-client host, `inspect` or `watch` of an unknown run does. `bcode workflows` has its
//! arguments parsed and its daemon started by `bcode`, so an argument error there exits 2 and
//! a daemon that cannot start exits 1.

mod commands;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use bcode_workflow_ui::models::{Diagnostic, TriggerEventOutcome, TriggerStatus};
use bcode_workflow_ui::ui_models::approvals::ApprovalPreview;
use bcode_workflow_ui::{HostError, HostFuture, WorkflowUiHost};
use clap::{Args, Parser, Subcommand};

pub use commands::execute;

/// The deterministic outcome of a command, as its exit code. See the [crate docs](crate).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Outcome {
    /// Completed, or the command succeeded.
    Completed,
    /// The run failed, faulted or was orphaned.
    Failed,
    /// The run was aborted.
    Aborted,
    /// Bad usage, input or definition, or a request the host rejected.
    Usage,
    /// The host or its feed failed.
    Infrastructure,
}

impl Outcome {
    /// The process exit code.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Completed => 0,
            Self::Failed => 1,
            Self::Aborted => 2,
            Self::Usage => 3,
            Self::Infrastructure => 4,
        }
    }
}

impl From<Outcome> for ExitCode {
    fn from(outcome: Outcome) -> Self {
        Self::from(outcome.code())
    }
}

/// What an emitted named event did on one trigger binding.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmittedBinding {
    /// The binding's identity, `<workflow>#<binding>`.
    pub binding: String,
    /// What happened.
    pub outcome: TriggerEventOutcome,
}

/// What an emitted named event did.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmittedSignal {
    /// The event's identity; sending it again returns the runs it started.
    pub event_id: String,
    /// One entry per binding the event reached.
    pub emitted: Vec<EmittedBinding>,
}

/// What the command line needs beyond the UI host.
pub trait WorkflowCliHost: WorkflowUiHost {
    /// Load and validate the definition at `path` without registering it; its diagnostics
    /// (none of them an error when it is valid).
    ///
    /// # Errors
    ///
    /// * The future fails with a [`HostError`] when the host cannot validate the file, such as
    ///   when it does not exist.
    fn validate(&self, path: PathBuf) -> HostFuture<Vec<Diagnostic>>;

    /// Emit a named event to the `signal` trigger bindings `target` names (a signal name, or
    /// a binding identity `<workflow>#<binding>`). `event_id` makes the emission idempotent;
    /// the host picks one when it is absent.
    ///
    /// # Errors
    ///
    /// * The future fails with a [`HostError`] when the host has no trigger ingress (as in the
    ///   default implementation), no binding matches `target`, none that matches accepts
    ///   external events, or admitting the event fails. A binding that rejects the event is
    ///   not an error: its outcome is [`TriggerEventOutcome::Rejected`].
    fn emit_signal(
        &self,
        target: String,
        event_id: Option<String>,
        payload: serde_json::Value,
    ) -> HostFuture<EmittedSignal> {
        let _ = (target, event_id, payload);
        Box::pin(async { Err(HostError::failed("this host has no trigger ingress")) })
    }

    /// What the agents of a run of the catalog entry `definition` will likely ask a person
    /// about. Read-only.
    ///
    /// # Errors
    ///
    /// * The future fails with a [`HostError`] when the host cannot preview permissions (as in
    ///   the default implementation) or cannot load `definition`.
    fn preview_approvals(&self, definition: String) -> HostFuture<ApprovalPreview> {
        let _ = definition;
        Box::pin(async { Err(HostError::failed("this host cannot preview permissions")) })
    }

    /// Every trigger binding's status.
    ///
    /// # Errors
    ///
    /// * The future fails with a [`HostError`] when the host has no triggers (as in the default
    ///   implementation) or cannot read their status.
    fn trigger_status(&self) -> HostFuture<Vec<TriggerStatus>> {
        Box::pin(async { Err(HostError::failed("this host has no triggers")) })
    }

    /// The commands the host wants run on the terminal while the UI is open (opening a
    /// session in bcode); taken once, by the UI's loop.
    fn take_handoff(&self) -> Option<bcode_workflow_ui::HandoffRequests> {
        None
    }
}

/// `workflows` arguments.
#[derive(Debug, Parser)]
#[command(name = "bcode-workflows", version, about = "Durable workflows")]
pub struct WorkflowsArgs {
    /// What to do; the interactive UI when absent.
    #[command(subcommand)]
    pub command: Option<WorkflowsCommand>,
}

/// Output options shared by commands that print records.
#[derive(Debug, Clone, Copy, Default, Args)]
pub struct Output {
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

/// `workflows` subcommands.
#[derive(Debug, Subcommand)]
pub enum WorkflowsCommand {
    /// Open the interactive UI (the default).
    Ui {
        /// Open at this catalog entry's launch form, or at this run.
        #[arg(value_name = "WORKFLOW|RUN")]
        target: Option<String>,
    },
    /// List the definitions in the catalog.
    List {
        /// Output.
        #[command(flatten)]
        output: Output,
    },
    /// Start a run of a catalog definition.
    Run {
        /// The definition's name.
        name: String,
        /// The run input: inline JSON, or `@path` to read it from a file.
        #[arg(long, value_name = "JSON|@FILE")]
        input: Option<String>,
        /// Wait for the run to end and exit with its outcome.
        #[arg(long)]
        wait: bool,
        /// Print no progress while waiting, only the result: not even that a step is blocked on
        /// a person, though the wait goes on. Also leaves out the permission preview's advice.
        #[arg(long)]
        headless: bool,
        /// Pre-approve these exact tools for this run's agent turns only: they do not ask
        /// where the agent policy would ask. Denials still apply. Repeat or separate with
        /// commas.
        #[arg(
            long = "pre-approve",
            value_name = "TOOL[,TOOL]",
            conflicts_with = "pre_approve_listed"
        )]
        pre_approve: Vec<String>,
        /// Pre-approve every tool the permission preview lists for this run.
        #[arg(long)]
        pre_approve_listed: bool,
        /// Output.
        #[command(flatten)]
        output: Output,
    },
    /// Print a run's state.
    Inspect {
        /// The run.
        run: String,
        /// Output.
        #[command(flatten)]
        output: Output,
    },
    /// Follow a run until it ends, printing status changes, and exit with its outcome.
    Watch {
        /// The run.
        run: String,
        /// Output: one JSON snapshot per line.
        #[command(flatten)]
        output: Output,
    },
    /// Emit a named event to `signal` triggers (`signal <name>`), or deliver a signal to a
    /// run's waiting step or task (`signal <run> <target> <signal>`).
    Signal {
        /// A signal name, or a binding identity `<workflow>#<binding>`; with a target and a
        /// signal following, the run.
        name: String,
        /// The receiving step's key, or a task id written `t<N>`.
        target: Option<String>,
        /// The signal, as `name` (keyed by the target step) or `name/key`.
        ///
        /// A wait with another key, such as a script's, needs `name/key` as `inspect` prints
        /// it: a signal under a wrong key is reported as delivered but wakes nothing.
        signal: Option<String>,
        /// The event payload or signal value, as JSON (`null` when absent).
        #[arg(long, value_name = "VALUE")]
        json: Option<String>,
        /// The event's identity, for a named event: sending it again returns the runs it
        /// started instead of starting more.
        #[arg(long)]
        event_id: Option<String>,
    },
    /// Show every trigger binding's status.
    Triggers {
        /// Output.
        #[command(flatten)]
        output: Output,
    },
    /// Abort a run, or one task of it.
    Abort {
        /// The run.
        run: String,
        /// Abort only this task (`t<N>`).
        #[arg(long)]
        task: Option<String>,
        /// Why.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Validate a definition file.
    Validate {
        /// The file.
        path: PathBuf,
        /// Output.
        #[command(flatten)]
        output: Output,
    },
}

/// Parse the process arguments and run them against `host`.
///
/// # Panics
///
/// * When the interactive UI is opened on a current-thread Tokio runtime.
pub async fn run(host: Arc<dyn WorkflowCliHost>) -> ExitCode {
    let args = match WorkflowsArgs::try_parse() {
        Ok(args) => args,
        Err(error) => {
            let _ = error.print();
            return if error.use_stderr() {
                Outcome::Usage.into()
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    Box::pin(execute(args.command, host, &mut out, &mut err))
        .await
        .into()
}
