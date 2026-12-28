#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! A control panel for machines and the agents on them.
//!
//! [`MachinesUi`] shows every machine with what its agents do, the ones that need somebody
//! first, and does everything there is to do with them. It gets its state and carries out what
//! is asked for through [`MachinesHost`] only, and draws with BMUX's components.
//!
//! [`run`](run::run) is a loop for a process that owns its terminal. Another application drives
//! the component itself: [`MachinesUi::poll`], [`MachinesUi::handle_event`],
//! [`MachinesUi::paint`] and [`MachinesUi::advance`].

mod answer;
mod app;
mod form;
mod host;
pub mod keymap;
mod live;
mod modal;
mod operation;
mod panels;
mod rows;
pub mod run;
mod section;
mod styles;
mod talks;
pub mod text;
mod view;

pub use app::{Focus, MachinesUi, Response};
pub use bcode_machines_ui_models as models;
pub use bmux_tui_components::theme::ComponentTheme;
pub use host::{
    Cancel, Feed, FeedEvent, FeedState, HostError, HostFuture, HostTask, MachinesHost, Outcome,
    Progress, Redraw, Said, Transcript, TranscriptState,
};
pub use operation::is_same;
pub use panels::Pane;
pub use rows::Grouping;
