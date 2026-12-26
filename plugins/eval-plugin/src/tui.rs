//! Eval plugin TUI surface registry.

use crate::eval_viewer::{EvalRunPickerSurface, EvalRunViewerSurface};
use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, PluginTuiRegistry, PluginTuiSurfaceFactory, PluginTuiSurfaceFuture,
    PluginTuiSurfaceOpenRequest,
};
use std::path::PathBuf;

/// Eval run picker surface kind.
///
/// Options are the string `runs_root`, by default `target/bcode-evals/runs` and resolved against the
/// request's `repo_path` when relative, and the boolean `open_latest`. The latter opens the first
/// listed item: the most recently modified campaign if there is one, otherwise the latest run.
pub const EVAL_RUN_PICKER_SURFACE_KIND: &str = "eval-run-picker";
/// Eval run viewer surface kind.
///
/// Requires the string option `run_path`, a run directory or summary JSON path, resolved against the
/// request's `repo_path` when relative.
pub const EVAL_RUN_VIEWER_SURFACE_KIND: &str = "eval-run-viewer";

/// Build a registry of the eval TUI surfaces and their keymap actions.
///
/// # Panics
///
/// Panics if the keymap declarations in the bundled plugin manifest are invalid.
#[must_use]
pub fn tui_registry() -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    for action in keymap_actions() {
        registry.register_keymap_action(action);
    }
    registry.register_factory(Box::new(EvalRunPickerSurfaceFactory));
    registry.register_factory(Box::new(EvalRunViewerSurfaceFactory));
    registry
}

/// Contributor-owned eval actions for each independently routed surface.
pub(crate) fn keymap_actions() -> Vec<bcode_plugin_sdk::tui::keymap::KeymapAction> {
    crate::keybindings::actions()
}

#[derive(Debug, Default)]
struct EvalRunPickerSurfaceFactory;

impl PluginTuiSurfaceFactory for EvalRunPickerSurfaceFactory {
    fn surface_kind(&self) -> &'static str {
        EVAL_RUN_PICKER_SURFACE_KIND
    }

    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let root = request
                .options
                .get("runs_root")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| PathBuf::from("target/bcode-evals/runs"), PathBuf::from);
            let root = resolve_repo_relative(root, request.repo_path.as_deref());
            let mut surface = EvalRunPickerSurface::load(root);
            if request
                .options
                .get("open_latest")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                surface.open_selected();
            }
            Ok(Box::new(surface) as BoxedPluginTuiSurface)
        })
    }
}

#[derive(Debug, Default)]
struct EvalRunViewerSurfaceFactory;

impl PluginTuiSurfaceFactory for EvalRunViewerSurfaceFactory {
    fn surface_kind(&self) -> &'static str {
        EVAL_RUN_VIEWER_SURFACE_KIND
    }

    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let run_path = request
                .options
                .get("run_path")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .ok_or("eval run viewer requires run_path option")?;
            let run_path = resolve_repo_relative(run_path, request.repo_path.as_deref());
            let surface = EvalRunViewerSurface::load(run_path)?;
            Ok(Box::new(surface) as BoxedPluginTuiSurface)
        })
    }
}

fn resolve_repo_relative(path: PathBuf, repo_path: Option<&std::path::Path>) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match repo_path {
        Some(repo_path) => repo_path.join(path),
        None => path,
    }
}
