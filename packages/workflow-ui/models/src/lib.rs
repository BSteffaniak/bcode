#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What the bcode workflow UI and its hosts exchange, without the UI.
//!
//! A host (the `/workflows` plugin surface, the in-process `bcode workflows` command or the
//! standalone `bcode-workflows` binary) produces these from the engine and the definition
//! catalog; the UI and the command line only read them. They are plain serde data:
//!
//! * the catalog ([`CatalogSnapshot`], [`CatalogEntry`], [`Diagnostic`]);
//! * the run list ([`RunList`], [`RunSummary`]);
//! * one run's live view ([`RunSnapshot`], [`TaskDetail`], [`Gate`]);
//! * the targets of control actions ([`AbortTarget`], [`SignalTarget`], [`RetryTarget`],
//!   [`StartRun`]);
//! * the state of a live feed ([`FeedState`]).
//!
//! Durable records, definitions and graph projections come from `bcode_workflow_models`,
//! re-exported as [`workflow`].

mod catalog;
mod feed;
mod runs;
mod targets;

pub use bcode_workflow_models as workflow;

pub use catalog::{CatalogEntry, CatalogSnapshot, CatalogSource, Diagnostic, Readiness, Severity};
pub use feed::FeedState;
pub use runs::{
    AttemptFailure, Gate, GateKind, RunList, RunSnapshot, RunSummary, TaskDetail, approval_value,
};
pub use targets::{AbortTarget, RetryTarget, SignalTarget, StartRun, TaskTarget};

#[cfg(test)]
mod tests;
