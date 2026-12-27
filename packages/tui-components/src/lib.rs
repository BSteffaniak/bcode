#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Reusable Bcode TUI components.
//!
//! Each module needs the Cargo feature of its name. Syntax highlighting also needs `syntax`,
//! which `all` does not enable.

#[cfg(any(feature = "source-viewer", feature = "diff-viewer"))]
mod source_text;

#[cfg(feature = "activity")]
pub mod activity;
#[cfg(feature = "answer-guard")]
pub mod answer_guard;
#[cfg(feature = "chrome")]
pub mod chrome;
#[cfg(feature = "compact")]
pub mod compact;
#[cfg(feature = "composer")]
pub mod composer;
#[cfg(feature = "diff-viewer")]
pub mod diff_viewer;
#[cfg(feature = "inline-text")]
pub mod inline_text;
#[cfg(feature = "permission")]
pub mod permission;
#[cfg(feature = "plugin-visual")]
pub mod plugin_visual;
#[cfg(feature = "session-ui")]
pub mod session_ui;
#[cfg(feature = "setup")]
pub mod setup;
#[cfg(feature = "source-preview")]
pub mod source_preview;
#[cfg(feature = "source-viewer")]
pub mod source_viewer;
#[cfg(feature = "terminal-viewer")]
pub mod terminal_viewer;
#[cfg(feature = "tool-card")]
pub mod tool_card;
#[cfg(feature = "transcript")]
pub mod transcript;
