#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What the bcode workflow UI and its hosts exchange, without the UI.
//!
//! A host (the `/workflows` plugin surface, the in-process `bcode workflows` command or the
//! standalone `bcode-workflows` binary) produces the views from the engine and the definition
//! catalog for the UI and the command line to read; those two name what to act on in the
//! requests and targets they send back. The data the workflow service carries is declared in
//! `bpdl/workflow-ui.bpdl` (the `workflow-ui-model` interface) and generated into [`bpdl`];
//! this crate adds accessors, helpers and a few types of its own:
//!
//! * the catalog feed ([`CatalogSnapshot`]), wrapping the core
//!   [`Catalog`](workflow::Catalog) with the roots it was discovered from;
//! * the run list ([`RunList`], [`RunSummary`]);
//! * one run's live view ([`RunSnapshot`], [`TaskDetail`], [`Gate`]);
//! * the targets of control actions ([`AbortTarget`], [`SignalTarget`], [`RetryTarget`],
//!   [`StartRun`]);
//! * the state of a live feed ([`FeedState`]);
//! * a glance at an agent step's session ([`SessionGlance`]);
//! * agent steps blocked on a person and the requests they wait on ([`PersonWait`],
//!   [`PersonRequest`]);
//! * what a run's agents will likely ask a person about, read before launch ([`approvals`]).
//!
//! Durable records, definitions, catalog entries, readiness, diagnostics and graph projections
//! (including a definition's [`outline`](workflow::outline())) come from
//! `bcode_workflow_models`, re-exported as [`workflow`]; this crate does not redefine them.

pub mod approvals;
mod attention;
mod catalog;
mod feed;
mod runs;
mod session;
mod targets;

pub use bcode_workflow_models as workflow;

/// The workflow UI data generated from `bpdl/workflow-ui.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/workflow_ui.rs"));
}

/// The data the UI and its hosts exchange, generated from the `workflow-ui-model` interface;
/// this crate adds their constructors and accessors.
pub use bpdl::workflow_ui_model::{
    AbortTarget, AgentApprovals, ApprovalLikelihood, ApprovalPreview, ApprovalTool, AttemptFailure,
    CatalogSnapshot, Gate, GateKind, PersonWait, PreviewApprovalsRequest, RetryTarget, RunList,
    RunSnapshot, RunSummary, SessionActivity, SessionGlance, SessionMessage, SessionRole,
    SignalTarget, TaskDetail, TaskTarget,
};

pub use attention::{
    BlockedChange, BlockedSteps, PersonRequest, PersonRequestKind, blocked_lines, unblocked_line,
};
pub use feed::FeedState;
pub use runs::approval_value;
pub use session::{MAX_GLANCE_MESSAGES, MAX_GLANCE_TEXT, glance_text};
pub use targets::StartRun;

#[cfg(test)]
mod tests;
