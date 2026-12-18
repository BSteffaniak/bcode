#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Portable data for bcode's durable workflow engine.
//!
//! This crate is plain serde data with no behavior beyond small accessors and pure transforms
//! of owned values:
//!
//! * identities ([`RunId`], [`TaskId`], [`StepKey`], [`DefinitionRef`], ...);
//! * durable records ([`TaskRecord`], [`RunRecord`], [`Commit`], [`SignalRecord`],
//!   [`DocumentRecord`], [`OutputRecord`]);
//! * the canonical, format-neutral definition model ([`Workflow`], [`Step`], [`StepKind`]);
//! * renderer-neutral projections ([`RunGraph`], [`TaskTree`]) and a definition's static
//!   [`outline()`];
//! * definition sources, packages, templates and the discovered [`Catalog`];
//! * trigger bindings, events, webhook deliveries and health ([`BindingId`],
//!   [`TriggerEvent`], [`WebhookDelivery`], [`TriggerStatus`]);
//! * a script's declared [`ScriptOutline`];
//! * the [`contract`]s through which plugins contribute step kinds, trigger kinds and script
//!   runtimes;
//! * [`Diagnostic`]s about definitions and sources.
//!
//! The engine that executes these lives in `bcode_workflow`.

/// The workflow plugin contracts generated from `bpdl/workflow-contracts.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/workflow_contracts.rs"));
}

mod catalog;
mod commit;
pub mod contract;
mod definition;
mod diagnostic;
mod ids;
mod outline;
mod projection;
mod run;
mod script;
mod task;
mod trigger;

pub use catalog::{
    Catalog, CatalogEntry, CatalogPackage, DiscoveryRoot, PACKAGE_MANIFEST_STEM, PackageExport,
    PackageLock, PackageManifest, PackageMember, Readiness, RootKind, Template, TemplateSource,
    WORKFLOW_FILE_INFIX,
};
pub use commit::{
    Commit, CommitAuthor, CommitRecord, DocumentRecord, DocumentScope, OutputRecord, OutputRef,
    PlanDocument, PlanEdit, PlanOp, SignalDelivery, SignalRecord, SignalState, TriggerCursor,
};
pub use contract::{EffectClass, FailureClass, Format, TriggerEvent};
pub use definition::{
    AgentContext, AgentResponse, AgentStep, Block, Body, CallStep, Exhaustion, Expr, LoopStep,
    MapStep, PartitionMapping, PluginStep, RESERVED_STEP_KEY_CHARACTERS, Schema, ScriptStep,
    SleepStep, Step, StepKind, TimeoutBehavior, ToolPolicy, TriggerBinding, WaitStep, Workflow,
    WorkflowPolicy, step_key_problem,
};
pub use diagnostic::{Diagnostic, Severity, SourceLocation, has_errors};
pub use ids::{
    DefinitionRef, DocumentId, IdempotencyKey, OwnerId, PartitionKey, RunId, SignalKey, StepKey,
    TaskId, Timestamp, task_label,
};
pub use outline::{outline, outline_block};
pub use projection::{
    ClusterKind, EdgeKind, GraphCluster, GraphEdge, GraphNode, NodeStatus, RunGraph, TaskTree,
    TaskTreeNode,
};
pub use run::{
    AdmissionLimits, AdmissionPolicy, Lease, LeaseState, RunParent, RunRecord, RunStatus,
    Submission, SubmissionTarget,
};
pub use script::{OutlineStep, ScriptOutline};
pub use task::{
    JoinPolicy, RetryPolicy, TaskError, TaskOutcome, TaskRecord, TaskState, TaskStatus, WakeReason,
};
pub use trigger::{
    BINDING_SEPARATOR, BindingId, ConfiguredBinding, TriggerEventOutcome, TriggerEventSummary,
    TriggerHealth, TriggerStatus, WebhookDelivery,
};

#[cfg(test)]
mod tests;
