#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Code review data layer for Bcode.
//!
//! The typed operations behind the `bcode.code_review/v1` plugin service, callable directly from
//! Rust. The code review plugin adapts them to JSON service operations; a review UI in the same
//! process calls them without encoding.
//!
//! * [`document`] is the renderer-neutral review document: the keyed item sequence a review
//!   front end virtualizes, with lazy per-file content, context expansion, annotations, viewed
//!   state, and navigation. It performs no I/O; its owner serves the needs it reports.
//! * [`publish_plan`] decides which publish target each thread goes to and builds bundle
//!   threads from target hunks, also without I/O.
//! * [`data`] reads repositories lazily and revision-pinned: source resolution, file indexes,
//!   hunks, blob line ranges, search, stack attribution, and re-review comparisons.
//! * [`store`] persists workspaces, drafts and threads, AI exchanges, suggestions, publish
//!   records, and external imports, and publishes with the built-in file publishers.
//! * [`provider`] routes pull-request and stack sources to review-source provider plugins.
//! * [`viewed`] matches identity-pinned viewed marks.
//! * [`workspace_merge`] merges concurrent writers' changes to one saved review.
//! * [`scope`] builds transient workspaces and derives the scope annotations are stored under.
//! * [`follow`] follows lines of one version of a file to another, or says it cannot.
//! * [`guide`] checks guided-review documents and citations and tells whether citations still
//!   hold at the review's current revisions.
//! * [`assistant`] is what agents read and change in a review: the operations behind the code
//!   review plugin's tools.

mod access;
pub mod assistant;
pub mod cache;
pub mod conversation;
pub mod data;
pub mod discovery;
pub mod document;
pub mod follow;
pub mod guide;
pub mod history;
mod placement;
pub mod places;
pub mod provider;
pub mod publish_plan;
pub mod pull_address;
pub mod scope;
pub mod selectors;
pub mod session;
pub mod store;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod threads;
pub mod viewed;
pub mod workspace_merge;

pub use data::{DataError, ReviewData};
pub use store::{CodeReviewConfig, CodeReviewStateLocation, ReviewStore, StoreError};
