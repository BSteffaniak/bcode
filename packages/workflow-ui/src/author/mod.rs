//! The definition editor: model edits of a [`Workflow`](bcode_workflow_models::Workflow).
//!
//! The editor area shows the definition's outline on a plane with BMUX's
//! [`PlaneEditor`](bmux_tui_components::plane::PlaneEditor): dragging a step pins it where it
//! is dropped (the pin survives every relayout), and connecting two steps adds to `needs`.
//! Steps are added, removed and edited through [`model`]; the result is handed to the host's
//! [`save_definition`](crate::WorkflowUiHost::save_definition).

pub mod model;
mod references;
