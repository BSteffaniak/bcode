//! bcode's appearance for the workflow UI's own hosts.
//!
//! `bcode workflows` and `bcode-workflows` draw on a terminal of their own, so nothing presents
//! a theme to them. They resolve the one bcode presents, the way the standalone git and review
//! apps do: `[tui.theme]` from the ordinary bcode configuration files, under the palette and
//! profile saved in user state (bcode's, or the workflow UI's own `[apps.workflows.theme]`
//! when one is saved), with the contrast saved per theme. The result is mapped to the shared
//! component theme by `bcode_tui_theme::components`, so the UI looks like the rest of bcode.
//! [`AppearanceWatcher`] re-resolves when any of those files, or the themes they can reach,
//! change.

use std::path::{Path, PathBuf};

use bcode_config_layers::user_state::{
    SavedAppAppearance, SavedTuiAppearance, default_tui_state_path_with_environment,
    load_saved_theme_overrides,
};
use bcode_config_layers::{ConfigEnvironment, ConfigLoadOverrides, ProcessConfigEnvironment};
use bcode_tui_theme::appearance::{
    AppearanceResolution, AppearanceSources, DEFAULT_THEME, SavedAppearance, ThemePreferences,
};
use bcode_tui_theme::components::component_styles;
use bcode_tui_theme::definition::{ResolvedThemeDefinition, ThemeSelection};
use bcode_workflow_ui::ComponentTheme;
use bmux_tui::style::Color;

pub use bcode_tui_theme::appearance::AppearanceWatcher;

/// Name of the workflow UI's own appearance choice in user state (`[apps.workflows.theme]`).
pub const APPEARANCE_APP: &str = "workflows";

/// Accent used when the theme defines no `accent` color.
const DEFAULT_ACCENT: Color = Color::Cyan;

/// The appearance inputs of bcode's configuration seen from `workspace`, which also holds
/// project themes, with any problems found while reading them.
#[must_use]
pub fn appearance_sources(workspace: &Path) -> (AppearanceSources, Vec<String>) {
    appearance_sources_in(workspace, &ProcessConfigEnvironment)
}

/// [`appearance_sources`] reading environment variables (including `$XDG_CONFIG_HOME` and
/// `$HOME`, which locate the user files) from `environment` instead of the process.
#[must_use]
pub fn appearance_sources_in(
    workspace: &Path,
    environment: &impl ConfigEnvironment,
) -> (AppearanceSources, Vec<String>) {
    let mut diagnostics = Vec::new();
    let candidates =
        bcode_config_layers::default_config_paths_from_with_environment(workspace, environment);
    let mut configured = ThemePreferences::default();
    let mut files = candidates.clone();
    match bcode_config_layers::load_layered_from_paths(
        &candidates,
        &ConfigLoadOverrides::from_config_environment_with_cli(environment, None, None),
        toml::Table::new(),
    ) {
        Ok(layered) => {
            if let Some(theme) = layered.value.get("tui").and_then(|tui| tui.get("theme")) {
                match ThemePreferences::from_toml(theme) {
                    Ok(theme) => configured = theme,
                    Err(error) => diagnostics.push(format!("tui.theme: {error}")),
                }
            }
            files.extend(layered.files);
        }
        Err(error) => diagnostics.push(format!("bcode.toml configuration not loaded: {error}")),
    }
    let state = default_tui_state_path_with_environment(environment);
    let (saved, app_saved) = match SavedAppAppearance::load(&state, APPEARANCE_APP) {
        Ok(saved) => (
            saved_appearance(saved.bcode),
            saved.app.map(saved_appearance),
        ),
        Err(error) => {
            diagnostics.push(format!("saved appearance not loaded: {error}"));
            (SavedAppearance::default(), None)
        }
    };
    match load_saved_theme_overrides(&state) {
        Ok(overrides) => configured.contrast.apply_saved(&overrides),
        Err(error) => diagnostics.push(format!("saved theme contrast not loaded: {error}")),
    }
    files.push(state);
    files.sort();
    files.dedup();
    let sources = AppearanceSources {
        configured,
        saved,
        app_saved,
        watched_files: files,
        user_config_dir: user_config_home(environment).join("bcode"),
        project_root: workspace.to_path_buf(),
        theme_pinned_by: None,
        profile_pinned_by: None,
    };
    (sources, diagnostics)
}

/// The component theme of a resolved appearance. A selection that does not resolve falls
/// back to bcode's default theme and then to terminal defaults.
#[must_use]
pub fn component_theme(resolution: &AppearanceResolution) -> ComponentTheme {
    resolution.resolved.as_ref().map_or_else(
        |_| {
            resolution
                .catalog
                .resolve(&ThemeSelection::new(DEFAULT_THEME).variant(resolution.variant))
                .map_or_else(|_| theme_of(None), |resolved| theme_of(Some(&resolved)))
        },
        |resolved| theme_of(Some(resolved)),
    )
}

fn theme_of(theme: Option<&ResolvedThemeDefinition>) -> ComponentTheme {
    let accent = theme
        .and_then(|theme| theme.color("accent"))
        .unwrap_or(DEFAULT_ACCENT);
    component_styles(theme, accent).component
}

/// A choice read from the state file, as the theme crate takes it.
fn saved_appearance(saved: SavedTuiAppearance) -> SavedAppearance {
    SavedAppearance {
        theme: saved.theme,
        profile: saved.profile,
    }
}

fn user_config_home(environment: &impl ConfigEnvironment) -> PathBuf {
    if let Some(home) = environment.non_empty_var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(home);
    }
    if let Some(home) = environment.non_empty_var_os("HOME") {
        return PathBuf::from(home).join(".config");
    }
    std::env::temp_dir()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bmux_tui::capabilities::TerminalBackground;

    use super::*;

    struct TestEnvironment(BTreeMap<String, String>);

    impl ConfigEnvironment for TestEnvironment {
        fn var(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }

        fn var_os(&self, name: &str) -> Option<std::ffi::OsString> {
            self.0.get(name).map(Into::into)
        }

        fn current_dir(&self) -> PathBuf {
            PathBuf::from("/")
        }
    }

    /// The theme a resolution of `name` alone presents.
    fn named(name: &str, dir: &Path) -> ComponentTheme {
        component_theme(
            &AppearanceSources {
                configured: ThemePreferences {
                    name: name.to_owned(),
                    ..ThemePreferences::default()
                },
                user_config_dir: dir.to_path_buf(),
                project_root: dir.to_path_buf(),
                ..AppearanceSources::default()
            }
            .resolve(TerminalBackground::Unknown),
        )
    }

    #[test]
    fn bcodes_configured_and_saved_appearance_is_presented() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let workspace = dir.path().join("project");
        let state = dir.path().join("state");
        std::fs::create_dir_all(home.join(".config/bcode")).expect("config dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&state).expect("state dir");
        std::fs::write(
            home.join(".config/bcode/bcode.toml"),
            "[tui.theme]\nname = \"nord\"\n",
        )
        .expect("user config");
        let environment = TestEnvironment(BTreeMap::from([
            ("HOME".to_owned(), home.to_string_lossy().into_owned()),
            (
                "BCODE_STATE_DIR".to_owned(),
                state.to_string_lossy().into_owned(),
            ),
        ]));

        let (sources, diagnostics) = appearance_sources_in(&workspace, &environment);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let configured = component_theme(&sources.resolve(TerminalBackground::Unknown));
        assert_eq!(configured, named("nord", dir.path()));
        assert_ne!(
            configured,
            ComponentTheme::default(),
            "a resolved palette, not the component defaults"
        );
        assert!(
            sources
                .watched_files
                .contains(&home.join(".config/bcode/bcode.toml"))
        );

        // The palette bcode's appearance picker saved replaces the configured one.
        std::fs::write(state.join("tui.toml"), "[theme]\nname = \"dracula\"\n")
            .expect("user state");
        let (sources, diagnostics) = appearance_sources_in(&workspace, &environment);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let saved = component_theme(&sources.resolve(TerminalBackground::Unknown));
        assert_eq!(saved, named("dracula", dir.path()));
        assert_ne!(saved, configured);
    }

    #[test]
    fn an_unknown_theme_falls_back_to_bcodes_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            named("no-such-theme", dir.path()),
            named(DEFAULT_THEME, dir.path())
        );
    }
}
