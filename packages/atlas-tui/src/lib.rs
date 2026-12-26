#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Atlas: a zoomable session plane terminal frontend for Bcode.
//!
//! The interface is one BMUX plane of nested frames: every session in the catalog is a panel,
//! grouped into zones, with its child sessions nested inside it (inline where they were
//! spawned, by default). A selected panel snaps to the viewport and is drawn at the `Live`
//! band: a transcript renderer built over the shared `SessionView` projection, and a composer
//! whose input becomes renderer-neutral `SessionViewAction`s. Zoomed out, panels draw at
//! smaller bands from tiered, budgeted data. See `docs/atlas-tui-plan.md`.
//!
//! Module map:
//!
//! * [`launch`]: command line, daemon targeting, the session to open.
//! * [`world`]: the renderer-neutral core (`bcode_atlas`) mapped onto plane frames and items.
//! * [`app`]: the render loop, snapping, input routing.
//! * [`snap`]: flying to a panel, morphing it to the viewport and locking at 1:1 cells.
//! * [`overlay`]: search-to-fly and the view settings.
//! * [`feed`]: following a session with a pageable, bounded resident window.
//! * [`panel`]: one session's presentation state and its input handling.
//! * [`bands`]: per-zoom renderers; [`bands::live`] is the transcript and composer.
//! * [`interaction`]: answering permissions' sibling, interactive questions.
//! * [`keymap`]: actions and keys through the shared keymap registry.
//! * [`runtime`]: the BMUX terminal program and the client runtime bridge.
//! * [`copy`]: copying text to the terminal's or desktop's clipboard, or to a file.
//! * [`theme`]: the semantic styles.
//! * [`visuals`]: plugin nodes' rich visuals, requested and cached.

pub mod app;
pub mod bands;
pub mod copy;
pub mod feed;
pub mod interaction;
pub mod keymap;
pub mod launch;
pub mod overlay;
pub mod panel;
pub mod runtime;
pub mod snap;
pub mod theme;
pub mod visuals;
pub mod world;

#[cfg(test)]
mod plane_tests;
#[cfg(test)]
mod robustness_tests;
#[cfg(test)]
mod scale_tests;
#[cfg(test)]
mod tests;

use std::io;

/// Condensed windows Atlas asks the daemon for on its multiplexed connection.
const CONDENSED_WINDOWS: usize = 24;
use std::time::Duration;

use bmux_tui::terminal_io::{TerminalGuard, terminal_size};

pub use launch::{AtlasArgs, LaunchError};

/// Run Atlas with `args` over `client`, a client of the host's own daemon, until the user quits.
///
/// The host has already selected state and configuration for this process. Atlas starts the
/// daemon through `client` when none runs, and again when it went away while Atlas waited.
/// It builds its own runtimes, so call it from a thread that is not inside an async runtime.
/// `args.path` becomes the process's working directory.
///
/// # Errors
/// * Invalid arguments (including a session that is not a session id) or configured Atlas
///   keybindings.
/// * The Bcode daemon cannot be reached or started, or a new session cannot be created.
/// * Runtime or terminal failures.
///
/// # Panics
/// When called from within an async runtime.
pub fn run(args: &AtlasArgs, client: bcode_client::BcodeClient) -> Result<(), LaunchError> {
    if let Some(path) = &args.path {
        std::env::set_current_dir(path)
            .map_err(|error| LaunchError::Usage(format!("{}: {error}", path.display())))?;
    }
    let tasks = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("bcode-atlas-client")
        .build()?;
    let started = std::time::Instant::now();
    let (session_id, summary) = tasks.block_on(async {
        launch::connect(&client).await?;
        let connected_us = started.elapsed().as_micros();
        let session = launch::session(&client, args.session.as_deref()).await?;
        let summary = client.session_summary(session).await.ok();
        tracing::debug!(
            target: "bcode_atlas_tui::launch",
            connected_us,
            elapsed_us = started.elapsed().as_micros(),
            "daemon connected and session resolved"
        );
        Ok::<_, LaunchError>((session, summary))
    })?;
    let state_path =
        bcode_atlas::persistence::view_state_path(&bcode_config_layers::ProcessConfigEnvironment);
    let views = match bcode_atlas::persistence::load_view_state(&state_path) {
        Ok(bcode_atlas::persistence::LoadedViewState::Current(views)) => Some(views),
        Ok(bcode_atlas::persistence::LoadedViewState::Missing) => {
            Some(bcode_atlas_models::AtlasViewState::default())
        }
        // A newer build's state is kept as it is: this run neither reads nor overwrites it.
        Ok(bcode_atlas::persistence::LoadedViewState::Unsupported { .. }) | Err(_) => None,
    };
    let source = bcode_atlas::client_source::ClientDataSource::new(client.clone());
    let (world, windows) = tasks.block_on(negotiate(&client, &source, views.clone()));
    tracing::debug!(
        target: "bcode_atlas_tui::launch",
        elapsed_us = started.elapsed().as_micros(),
        "connections negotiated"
    );
    let keymap = keymap::AtlasKeymap::new(keymap::configured_overrides())
        .map_err(|error| LaunchError::Usage(format!("invalid Atlas keybindings: {error}")))?;
    let revive: feed::Revive = {
        std::sync::Arc::new(move || {
            let client = client.clone();
            Box::pin(async move {
                let _ = client.ensure_daemon_available().await;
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
        runtime::Launch {
            source,
            windows,
            window_budget: u16::try_from(CONDENSED_WINDOWS).unwrap_or(u16::MAX),
            session_id,
            summary,
            keymap,
            revive: Some(revive),
            world,
            state_path: views.is_some().then_some(state_path),
        },
    ));
    let restored = guard.leave().map(|_| ());
    tasks.shutdown_timeout(Duration::from_secs(1));
    result?;
    restored?;
    Ok(())
}

/// Negotiate the multiplexed connections with the daemon and build the world over what it
/// granted: activity, glances and child windows for the data driver, and condensed windows
/// for panels. Without them Atlas runs within the dedicated per-connection limits.
async fn negotiate(
    client: &bcode_client::BcodeClient,
    source: &bcode_atlas::client_source::ClientDataSource,
    views: Option<bcode_atlas_models::AtlasViewState>,
) -> (world::World, Option<bcode_client::SessionSubscriptions>) {
    let budgets = bcode_atlas::planner::ResidencyBudgets {
        windows: CONDENSED_WINDOWS + 1,
        activity_targets: 256,
        glance: 128,
        outline: 32,
        resident_transcript_items: 64 * CONDENSED_WINDOWS + 512,
        ..bcode_atlas::planner::ResidencyBudgets::default()
    };
    // Negotiate the multiplexed connections: activity, glances and child windows for the
    // driver, and condensed windows for panels. Without them Atlas runs within the dedicated
    // per-connection limits.
    let (capabilities, windows) = {
        let capabilities = bcode_atlas::source::AtlasDataSource::negotiate(
            source,
            bcode_atlas::source::BudgetRequest {
                windows: budgets.windows,
                activity_targets: budgets.activity_targets,
                glance: budgets.glance,
            },
        )
        .await
        .unwrap_or_else(|_| bcode_atlas::source::AtlasDataSource::capabilities(source));
        let windows = client
            .open_session_subscriptions(bcode_session_models::SessionSubscriptionBudgets {
                live: 0,
                windows: u16::try_from(CONDENSED_WINDOWS).unwrap_or(u16::MAX),
                activity: 0,
                plugins: 0,
            })
            .await
            .ok();
        (capabilities, windows)
    };
    let granted = windows.as_ref().map_or_else(
        || capabilities.max_windows.saturating_sub(1),
        |windows| usize::from(windows.capabilities().windows.max_subscriptions),
    );
    let capabilities = bcode_atlas::source::SourceCapabilities {
        // One live follow plus the condensed windows the daemon granted.
        max_windows: granted + 1,
        ..capabilities
    };
    let world = world::World::with_budgets(
        views.unwrap_or_default(),
        bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories,
        capabilities,
        bcode_atlas::planner::ResidencyBudgets {
            windows: budgets.windows.min(granted + 1),
            ..budgets
        },
    );
    (world, windows)
}
