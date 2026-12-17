#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Atlas: a zoomable session plane terminal frontend for Bcode.
//!
//! The interface is a BMUX plane whose items are session panels. A selected panel snaps to the
//! viewport and is drawn at the `Live` band: a transcript renderer built over the shared
//! `SessionView` projection, and a composer whose input becomes renderer-neutral
//! `SessionViewAction`s. See `docs/atlas-tui-plan.md`.
//!
//! Module map:
//!
//! * [`launch`]: command line, daemon targeting, the session to open.
//! * [`feed`]: following a session with a pageable, bounded resident window.
//! * [`app`]: the plane of session panels, input routing.
//! * [`camera`]: the camera lock seam (a panel exactly filling the viewport).
//! * [`panel`]: one session's presentation state and its input handling.
//! * [`bands`]: per-zoom renderers; [`bands::live`] is the transcript and composer.
//! * [`interaction`]: answering permissions' sibling, interactive questions.
//! * [`keymap`]: actions and keys through the shared keymap registry.
//! * [`runtime`]: the BMUX terminal program and the client runtime bridge.

pub mod app;
pub mod bands;
pub mod camera;
pub mod feed;
pub mod interaction;
pub mod keymap;
pub mod launch;
pub mod panel;
pub mod runtime;
pub mod theme;

#[cfg(test)]
mod tests;

use std::io;
use std::time::Duration;

use bmux_tui::terminal_io::{TerminalGuard, terminal_size};

pub use launch::{AtlasArgs, LaunchError};

/// Run Atlas with `args` until the user quits.
///
/// # Errors
/// * Invalid arguments or state selection.
/// * The Bcode daemon cannot be reached or started, or the session cannot be opened.
/// * Terminal failures.
pub fn run(args: &AtlasArgs) -> Result<(), LaunchError> {
    if let Some(path) = &args.path {
        std::env::set_current_dir(path)
            .map_err(|error| LaunchError::Usage(format!("{}: {error}", path.display())))?;
    }
    let state = launch::select_state(args)?;
    let executable = launch::bcode_executable(args)?;
    let tasks = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("bcode-atlas-client")
        .build()?;
    let (client, session_id) = tasks.block_on(async {
        let client = launch::connect(&executable, state.root.as_deref()).await?;
        let session = launch::session(&client, args.session.as_deref()).await?;
        Ok::<_, LaunchError>((client, session))
    })?;
    let keymap = keymap::AtlasKeymap::new(keymap::configured_overrides())
        .map_err(|error| LaunchError::Usage(format!("invalid Atlas keybindings: {error}")))?;
    let revive: feed::Revive = {
        let root = state.root.clone();
        std::sync::Arc::new(move || {
            let executable = executable.clone();
            let root = root.clone();
            Box::pin(async move {
                let _ = launch::start_daemon(&executable, root.as_deref()).await;
            })
        })
    };
    let ui = switchy_async::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|error| io::Error::other(error.to_string()))?;
    let size = terminal_size()?;
    let mut guard = TerminalGuard::enter(io::stdout())?;
    let writer = guard
        .writer_mut()
        .ok_or_else(|| io::Error::other("terminal guard lost its writer"))?;
    let result = ui.block_on(runtime::run_terminal(
        writer,
        size,
        tasks.handle().clone(),
        client,
        session_id,
        keymap,
        Some(revive),
    ));
    let restored = guard.leave().map(|_| ());
    tasks.shutdown_timeout(Duration::from_secs(1));
    result?;
    restored?;
    drop(state);
    Ok(())
}
