//! Metrics TUI plugin launcher.

use std::io::Write;
use std::path::PathBuf;

use bmux_tui::terminal::Terminal;

use crate::TuiError;

const METRICS_PLUGIN_ID: &str = "bcode.metrics";
const METRICS_DASHBOARD_SURFACE_KIND: &str = "metrics-dashboard";

/// Run the persisted metrics dashboard surface.
///
/// When `metrics_path` is `None`, reads the `metrics` directory in the Bcode state directory.
///
/// # Errors
///
/// Returns an error when the metrics plugin cannot be loaded/opened or terminal I/O fails.
#[allow(clippy::future_not_send)]
pub async fn run_dashboard<W: Write>(
    terminal: &mut Terminal<&mut W>,
    repo_path: PathBuf,
    metrics_path: Option<PathBuf>,
) -> Result<(), TuiError> {
    let metrics_path = metrics_path.unwrap_or_else(default_metrics_path);
    Box::pin(crate::plugin_surface_launcher::run(
        terminal,
        crate::plugin_surface_launcher::StartupSurface {
            plugin_id: Some(METRICS_PLUGIN_ID.to_owned()),
            surface_kind: METRICS_DASHBOARD_SURFACE_KIND.to_owned(),
            instance_id: METRICS_DASHBOARD_SURFACE_KIND.to_owned(),
            repo_path,
            options: serde_json::json!({ "metrics_path": metrics_path }),
        },
    ))
    .await
}

fn default_metrics_path() -> PathBuf {
    bcode_config::default_state_dir()
        .join("metrics")
        .join("events.jsonl")
}
