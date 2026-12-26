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
//! * the [`contract`]s through which plugins contribute step kinds, trigger kinds, script
//!   runtimes and templates;
//! * [`Diagnostic`]s about definitions and sources.
//!
//! The records clients read through the workflow service are declared in BPDL (the
//! `workflow-model` interface of `bpdl/workflow-contracts.bpdl`) and generated into [`bpdl`];
//! identities among them are distinct newtypes that travel as their plain values. The
//! canonical definition model stays hand-written: it is the definition file format and its
//! serialization is a definition's content hash, so the service carries a definition as its
//! JSON ([`definition_json`], [`CatalogEntry::workflow`]).
//!
//! The engine that executes these lives in `bcode_workflow`.

/// The workflow plugin contracts and data model generated from `bpdl/workflow-contracts.bpdl`.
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

/// The data model clients read, generated from the `workflow-model` interface of
/// `bpdl/workflow-contracts.bpdl`; this crate adds their constructors and accessors.
pub use bpdl::workflow_model::{
    AttemptFailure, Catalog, CatalogEntry, CatalogPackage, ClusterKind, Commit, CommitAuthor,
    CommitRecord, DefinitionRef, Diagnostic, DiscoveryRoot, DocumentRecord, DocumentScope,
    EdgeKind, GraphCluster, GraphEdge, GraphNode, JoinPolicy, Lease, NodeStatus, OutputRecord,
    OutputRef, PackageExport, PackageMember, PlanEdit, PlanOp, Readiness, RetryPolicy, RootKind,
    RunGraph, RunStatus, Severity, SignalDelivery, SignalKey, SignalRecord, SignalState,
    SourceLocation, TaskError, TaskOutcome, TaskRecord, TaskState, TaskTree, TaskTreeNode,
    TemplateSource, TriggerEventOutcome, TriggerEventSummary, TriggerHealth, TriggerStatus,
    WakeReason,
};
pub use catalog::{
    PACKAGE_MANIFEST_STEM, PackageLock, PackageManifest, Template, WORKFLOW_FILE_INFIX,
    definition_json,
};
pub use commit::{PlanDocument, TriggerCursor};
pub use contract::{EffectClass, FailureClass, Format, TriggerEvent};
pub use definition::{
    AgentContext, AgentResponse, AgentStep, Block, Body, CallStep, Exhaustion, Expr, LoopStep,
    MapStep, PartitionMapping, PluginStep, RESERVED_STEP_KEY_CHARACTERS, Schema, ScriptStep,
    SleepStep, Step, StepKind, TimeoutBehavior, ToolPolicy, TriggerBinding, WaitStep, Workflow,
    WorkflowPolicy, step_key_problem,
};
pub use diagnostic::has_errors;
pub use ids::{
    DocumentId, IdempotencyKey, OwnerId, PartitionKey, RunId, StepKey, TaskId, Timestamp,
    task_label,
};
pub use outline::{outline, outline_block};
pub use run::{
    AdmissionLimits, AdmissionPolicy, LeaseState, RunParent, RunRecord, Submission,
    SubmissionTarget,
};
pub use script::{OutlineStep, ScriptOutline};
pub use task::TaskStatus;
pub use trigger::{BINDING_SEPARATOR, BindingId, ConfiguredBinding, WebhookDelivery};

#[cfg(test)]
mod tests;
