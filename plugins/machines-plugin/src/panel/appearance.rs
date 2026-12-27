//! Bcode's theme for the panel when it draws on a terminal of its own.
//!
//! Inside Bcode the panel is given the theme that is shown there. Alone it resolves the same one:
//! `[tui.theme]` of the configuration under what the user chose in Bcode, with custom themes and
//! saved contrast. It has no choice of its own.
use bcode_config_layers::{
    ConfigEnvironment as _, ConfigLoadOverrides, ProcessConfigEnvironment,
    default_config_paths_from_with_environment, load_layered_from_paths,
    user_state::{
        SavedAppAppearance, default_tui_state_path_with_environment, load_saved_theme_overrides,
    },
};
use bcode_machines_ui::ComponentTheme;
use bcode_tui_theme::{
    appearance::{
        AppearanceResolution, AppearanceSources, AppearanceWatcher, DEFAULT_THEME, SavedAppearance,
        ThemePreferences,
    },
    components::component_styles,
    definition::{ResolvedThemeDefinition, ThemeSelection},
};
use bmux_tui::{capabilities::TerminalCapabilities, style::Color};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// How often the files that decide about it are looked at.
const POLL: Duration = Duration::from_secs(1);

/// The theme now, and what calls `apply` with each later one until it is dropped.
pub fn follow(
    apply: impl Fn(ComponentTheme) + Send + 'static,
) -> (ComponentTheme, AppearanceWatcher) {
    let workspace = std::env::current_dir().unwrap_or_default();
    let sources = sources(&workspace);
    let background = TerminalCapabilities::detect().background;
    let theme = component_theme(&sources.resolve(background));
    let watcher = AppearanceWatcher::spawn(
        sources,
        background,
        POLL,
        move || self::sources(&workspace),
        move |resolution| apply(component_theme(&resolution)),
    );
    (theme, watcher)
}

/// What decides about Bcode's theme. What cannot be read is left out, as Bcode itself tells of it.
fn sources(workspace: &Path) -> AppearanceSources {
    let environment = &ProcessConfigEnvironment;
    let candidates = default_config_paths_from_with_environment(workspace, environment);
    let mut watched_files = candidates.clone();
    let overrides = ConfigLoadOverrides::from_config_environment_with_cli(environment, None, None);
    let layered = load_layered_from_paths(&candidates, &overrides, toml::Table::new()).ok();
    let mut configured = layered
        .as_ref()
        .and_then(|layered| layered.value.get("tui")?.get("theme"))
        .and_then(|theme| ThemePreferences::from_toml(theme).ok())
        .unwrap_or_default();
    watched_files.extend(layered.into_iter().flat_map(|layered| layered.files));
    let state = default_tui_state_path_with_environment(environment);
    let saved = SavedAppAppearance::load(&state, "machines").map_or_else(
        |_| SavedAppearance::default(),
        |saved| SavedAppearance {
            theme: saved.bcode.theme,
            profile: saved.bcode.profile,
        },
    );
    if let Ok(overrides) = load_saved_theme_overrides(&state) {
        configured.contrast.apply_saved(&overrides);
    }
    watched_files.push(state);
    watched_files.sort();
    watched_files.dedup();
    let config_home = environment
        .non_empty_var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(environment.non_empty_var_os("HOME")?).join(".config")))
        .unwrap_or_default();
    AppearanceSources {
        configured,
        saved,
        app_saved: None,
        watched_files,
        user_config_dir: config_home.join("bcode"),
        project_root: workspace.to_path_buf(),
        theme_pinned_by: None,
        profile_pinned_by: None,
    }
}

/// The look of components in a theme. One that cannot be resolved gives way to Bcode's usual one.
fn component_theme(resolution: &AppearanceResolution) -> ComponentTheme {
    let usual = || {
        let usual = ThemeSelection::new(DEFAULT_THEME).variant(resolution.variant);
        resolution.catalog.resolve(&usual).ok()
    };
    let theme = resolution.resolved.as_ref().ok().cloned().or_else(usual);
    component_styles(theme.as_ref(), accent(theme.as_ref())).component
}

/// As Bcode itself chooses it.
fn accent(theme: Option<&ResolvedThemeDefinition>) -> Color {
    theme
        .and_then(|theme| {
            let focused = theme.style("border.focused").and_then(|style| style.fg);
            focused.or_else(|| theme.color("accent"))
        })
        .unwrap_or(Color::Default)
}
