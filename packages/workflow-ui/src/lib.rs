#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The bcode workflow UI: an embeddable BMUX component for discovering, running, watching and
//! editing workflows.
//!
//! [`WorkflowUi`] renders into a given paint context and handles terminal events; it never
//! owns the terminal. Its only bridge to bcode is [`WorkflowUiHost`], which
//! `bcode_workflow_ui_client::ServiceHost` implements over the daemon's workflow service. The
//! `/workflows` plugin surface wraps that one in its own. [`run`] is a standalone loop around the
//! component.
//!
//! # Areas
//!
//! * **Discover**: the catalog (search, readiness and source filters), the selected
//!   definition's outline on a plane, its diagnostics, and a schema-driven launch form that
//!   keeps rejected values.
//! * **Runs**: the run list and the live run plane. Nodes are keyed by `step_key`; `map` and
//!   `loop` clusters are zones that fold into summary items; status inks pulse while running;
//!   the graph relayouts incrementally as tasks appear, keeping existing nodes in place and the
//!   selection anchored on screen. The inspector beside it shows the overview, input and
//!   output, attempts, signals and gates (approve, deny, answer), the child session, and the
//!   definition and lineage.
//! * **Author**: the same plane in edit mode: move steps (pinned across relayouts), connect
//!   them (adding `needs`), add, remove and edit steps; saving hands the [`Workflow`] to the
//!   host.
//!
//! The layout is responsive: three panes when wide, the list and inspector stacked beside the
//! plane at medium widths, and one pane per page when narrow. The UI's actions are remappable
//! through `bcode_keymap` scopes named `workflows.*` ([`keymap::Scope`]); the panel layout's
//! commands (`ctrl+w` …, and `esc` restoring a maximized pane) and text editing keys are not.
//!
//! [`Workflow`]: bcode_workflow_models::Workflow

mod app;
pub mod author;
pub mod desktop;
pub mod form;
pub mod graph;
pub mod host;
pub mod inspector;
pub mod keymap;
pub mod live;
mod run;
pub mod state;
pub mod styles;
pub mod view;

pub use app::{Panels, Response, Toast, UiOptions, WorkflowUi};
pub use bcode_workflow_models as models;
pub use bcode_workflow_ui_models as ui_models;
pub use bmux_tui_components::theme::ComponentTheme;
pub use host::{
    Feed, FeedEvent, HOST_ERROR_FAILED, HOST_ERROR_REJECTED, HostError, HostFuture, HostTask,
    Redraw, WorkflowUiHost,
};
pub use run::{
    ExternalCommand, Handoff, HandoffRequests, RunError, RunOptions, handoff, render_buffer,
    render_text, run, run_blocking,
};
