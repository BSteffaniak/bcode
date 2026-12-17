#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Renderer-neutral core of Atlas, Bcode's zoomable session plane.
//!
//! Atlas presents every session as a panel on one zoomable plane. This crate decides *what*
//! is on the plane and *what data* each panel keeps resident; a frontend (the terminal
//! `atlas-tui`, or any other renderer) decides how to draw it and owns the camera.
//!
//! * [`graph::WorldGraph`]: sessions known so far, built incrementally from catalog pages,
//!   child pages, spawn notifications and activity observations, with bounded memory.
//! * [`grouping`]: zone grouping strategies and view filters.
//! * [`layout::LayoutEngine`]: stable auto-arrangement, pins and sizes, and the child
//!   placement policies, producing frames and transforms in world units.
//! * [`planner::plan`]: the pure residency planner, assigning each node a data tier within
//!   budgets, with target-aware prefetch, hysteresis and warm retention.
//! * [`coordinator::Coordinator`] and [`driver::AtlasDriver`]: turn tier plans into bounded
//!   subscriptions and requests against an [`source::AtlasDataSource`].
//! * [`persistence`]: view state saved to interactive user state.
//! * [`plugins`]: plugin nodes, groupers, panel decorations and view presets, called through
//!   the ordinary plugin service invocation and fed into the graph and layout.
//!
//! # Driving Atlas from a render loop
//!
//! 1. Apply completed [`graph::WorldUpdate`]s to the graph.
//! 2. Lay out with [`layout::LayoutEngine::layout`] when the graph revision or view changed.
//! 3. Flatten the frames around the camera's anchor frame into [`planner::PlanNode`]s and
//!    call [`planner::plan`] with the drawn and target cameras.
//! 4. Call [`coordinator::Coordinator::reconcile`] with the plan and submit the commands to
//!    the driver; feed every driver completion to [`coordinator::Coordinator::complete`].

pub mod coordinator;
pub mod driver;
pub mod fake;
pub mod graph;
pub mod grouping;
pub mod layout;
pub mod persistence;
pub mod planner;
pub mod plugins;
pub mod source;

#[cfg(feature = "client")]
pub mod client_source;

pub use bcode_atlas_models as models;
