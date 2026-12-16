#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What the bcode workflow UI and its hosts exchange, without the UI.
//!
//! A host (the `/workflows` plugin surface, the in-process `bcode workflows` command or the
//! standalone `bcode-workflows` binary) produces these from the engine and the definition
//! catalog; the UI and the command line only read them. They are plain serde data:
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
//!   [`PersonRequest`]).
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

pub use attention::{
    BlockedChange, BlockedSteps, PersonRequest, PersonRequestKind, PersonWait, blocked_lines,
    unblocked_line,
};
pub use catalog::CatalogSnapshot;
pub use feed::FeedState;
pub use runs::{
    AttemptFailure, Gate, GateKind, RunList, RunSnapshot, RunSummary, TaskDetail, approval_value,
};
pub use session::{
    MAX_GLANCE_MESSAGES, MAX_GLANCE_TEXT, SessionActivity, SessionGlance, SessionMessage,
    SessionRole, glance_text,
};
pub use targets::{AbortTarget, RetryTarget, SignalTarget, StartRun, TaskTarget};

#[cfg(test)]
mod tests;
