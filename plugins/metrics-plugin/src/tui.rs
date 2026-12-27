//! Metrics plugin TUI surface registry.

use crate::metrics_dashboard::MetricsDashboardSurface;
use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, PluginTuiRegistry, PluginTuiSurfaceFactory, PluginTuiSurfaceFuture,
    PluginTuiSurfaceOpenRequest,
};
use std::path::PathBuf;

/// Metrics dashboard surface kind.
///
/// The surface reads the open options `metrics_path`, `query` and `session_id`; see
/// [`dashboard_query_from_options`](crate::metrics_dashboard::dashboard_query_from_options) for
/// the last two. A relative `metrics_path` is resolved against the request's `repo_path`, unless it
/// starts with `.local`. Without `metrics_path`, the surface reads `metrics/events.jsonl` in the
/// Bcode state directory.
pub const METRICS_DASHBOARD_SURFACE_KIND: &str = "metrics-dashboard";

/// Register metrics TUI surfaces and their keymap actions.
#[must_use]
pub fn tui_registry() -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    for action in dashboard_keymap_actions() {
        registry.register_keymap_action(action);
    }
    registry.register_factory(Box::new(MetricsDashboardSurfaceFactory));
    registry
}

#[derive(Debug, Default)]
struct MetricsDashboardSurfaceFactory;

impl PluginTuiSurfaceFactory for MetricsDashboardSurfaceFactory {
    fn surface_kind(&self) -> &'static str {
        METRICS_DASHBOARD_SURFACE_KIND
    }

    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let path = request
                .options
                .get("metrics_path")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(default_metrics_path);
            let path = resolve_repo_relative(path, request.repo_path.as_deref());
            let query = crate::metrics_dashboard::dashboard_query_from_options(&request.options);
            Ok(Box::new(MetricsDashboardSurface::load(path, query)) as BoxedPluginTuiSurface)
        })
    }
}

fn default_metrics_path() -> PathBuf {
    bcode_config::default_state_dir()
        .join("metrics")
        .join("events.jsonl")
}

fn resolve_repo_relative(path: PathBuf, repo_path: Option<&std::path::Path>) -> PathBuf {
    if path.is_absolute() || path.starts_with(".local") {
        return path;
    }
    match repo_path {
        Some(repo_path) => repo_path.join(path),
        None => path,
    }
}

/// Contributor-owned dashboard actions and default shortcuts.
pub(crate) fn dashboard_keymap_actions() -> Vec<bcode_plugin_sdk::tui::keymap::KeymapAction> {
    [
        ("previous_tab", "Previous tab", &["left"] as &[&str]),
        ("next_tab", "Next tab", &["right"] as &[&str]),
        ("previous_row", "Previous row", &["up", "k"] as &[&str]),
        ("next_row", "Next row", &["down", "j"] as &[&str]),
        ("first_row", "First row", &["home"] as &[&str]),
        ("last_row", "Last row", &["end"] as &[&str]),
        ("close", "Close dashboard", &["q", "escape"] as &[&str]),
        ("refresh", "Refresh report", &["r"] as &[&str]),
        ("sort", "Cycle sort", &["s"] as &[&str]),
        ("sort_direction", "Reverse sort", &["d"] as &[&str]),
        ("group", "Cycle grouping", &["g"] as &[&str]),
        ("filter", "Filter selected row", &["f"] as &[&str]),
        ("clear_filters", "Clear filters", &["c"] as &[&str]),
        ("tab.1", "Select tab 1", &["1"] as &[&str]),
        ("tab.2", "Select tab 2", &["2"] as &[&str]),
        ("tab.3", "Select tab 3", &["3"] as &[&str]),
        ("tab.4", "Select tab 4", &["4"] as &[&str]),
        ("tab.5", "Select tab 5", &["5"] as &[&str]),
        ("tab.6", "Select tab 6", &["6"] as &[&str]),
        ("tab.7", "Select tab 7", &["7"] as &[&str]),
        ("tab.8", "Select tab 8", &["8"] as &[&str]),
    ]
    .into_iter()
    .map(
        |(id, description, keys)| bcode_plugin_sdk::tui::keymap::KeymapAction {
            id: format!("bcode.metrics.{id}"),
            scope: "metrics-dashboard".into(),
            description: description.into(),
            defaults: keys.iter().map(|key| (*key).into()).collect(),
        },
    )
    .chain(
        [
            bcode_plugin_sdk::tui::keymap::controls::ControlAction::PageUp,
            bcode_plugin_sdk::tui::keymap::controls::ControlAction::PageDown,
            bcode_plugin_sdk::tui::keymap::controls::ControlAction::FocusNext,
            bcode_plugin_sdk::tui::keymap::controls::ControlAction::FocusPrevious,
            bcode_plugin_sdk::tui::keymap::controls::ControlAction::Submit,
            bcode_plugin_sdk::tui::keymap::controls::ControlAction::Toggle,
        ]
        .into_iter()
        .map(|action| action.definition("metrics-dashboard")),
    )
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::{buffer::Buffer, frame::Frame, geometry::Rect, paint::PaintCx};

    /// Set in the child process that runs `/metrics` with this state directory.
    const CHILD_ENV: &str = "BCODE_METRICS_TEST_CHILD";

    /// `/metrics` opened in another directory shows the events of the state directory. The state
    /// directory comes from the environment, so the command runs in a child process.
    #[test]
    fn the_metrics_command_shows_the_log_of_the_state_directory() {
        let state = tempfile::tempdir().expect("state directory");
        let elsewhere = tempfile::tempdir().expect("working directory");
        let output = std::process::Command::new(std::env::current_exe().expect("test program"))
            .args([
                "--exact",
                "tui::tests::metrics_command_child",
                "--nocapture",
            ])
            .current_dir(elsewhere.path())
            .env(CHILD_ENV, "1")
            .env("BCODE_STATE_DIR", state.path())
            .output()
            .expect("child process");
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The child of the test above; does nothing on its own.
    #[tokio::test]
    async fn metrics_command_child() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        // As the daemon does.
        let log = bcode_config::default_state_dir()
            .join("metrics")
            .join("events.jsonl");
        let metrics = bcode_metrics::MetricsRegistry::with_event_log(log);
        metrics.record_histogram("tool.exec.duration_ms", 20);
        let _ = metrics.flush_persistence();

        let response = crate::invoke_command(&bcode_command::InvokeCommandRequest {
            command_id: crate::COMMAND_OPEN_DASHBOARD.to_owned(),
            args: std::collections::BTreeMap::new(),
            context: None,
        })
        .expect("command");
        let [
            bcode_command::CommandEffect::OpenPluginSurface {
                surface_kind,
                instance_id,
                options,
            },
        ] = response.effects.as_slice()
        else {
            panic!("one surface opens: {:?}", response.effects);
        };
        let mut surface = tui_registry()
            .open(
                surface_kind,
                PluginTuiSurfaceOpenRequest {
                    instance_id: instance_id.clone(),
                    repo_path: Some(std::env::current_dir().expect("working directory")),
                    session_id: None,
                    target: None,
                    options: options.clone(),
                },
            )
            .await
            .expect("dashboard");
        let area = Rect::new(0, 0, 140, 40);
        let mut buffer = Buffer::empty(area);
        surface.render(area, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
        let text = (0..area.height)
            .filter_map(|row| buffer.row_symbols(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("1 / 1 events"), "{text}");
        assert!(text.contains("tool.exec.duration_ms"), "{text}");
    }
}
