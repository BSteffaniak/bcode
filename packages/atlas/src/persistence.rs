//! Persistence of [`AtlasViewState`] to interactive user state.
//!
//! View state is an interactive presentation choice, so it lives in the user's interactive
//! state file (`tui.toml` in the state directory, or `$BCODE_TUI_STATE`) under
//! `[apps.atlas.view_state]`, beside the appearance choices other frontends save there. It is
//! never written to declarative configuration.
//!
//! # Compatibility
//!
//! * A stored version this build does not know is reported as
//!   [`LoadedViewState::Unsupported`]; [`save_view_state`] then refuses to write, so a newer
//!   build's state is preserved rather than overwritten.
//! * Keys this build does not know (fields added by a newer build of the same version) are
//!   kept when saving, at the state, view and settings levels.

use std::path::{Path, PathBuf};

use bcode_atlas_models::{AtlasViewState, ViewStateCompatibility};
use bcode_config_layers::{ConfigEnvironment, LayersError, user_state};

/// App name of Atlas's section in the interactive state file.
pub const ATLAS_STATE_APP: &str = "atlas";
/// Section holding the view state.
pub const VIEW_STATE_SECTION: &str = "view_state";

const STATE_KEYS: &[&str] = &["version", "active_view", "views"];
const VIEW_KEYS: &[&str] = &["name", "settings", "pins", "sizes"];
const SETTINGS_KEYS: &[&str] = &[
    "grouping",
    "child_placement",
    "filters",
    "bands",
    "children_band",
    "snap",
    "chrome",
    "theme",
];

/// Why view state could not be loaded or saved.
#[derive(Debug, thiserror::Error)]
pub enum PersistenceError {
    /// The state file could not be read, parsed or written.
    #[error(transparent)]
    State(#[from] LayersError),
    /// The stored state, or the state to save, has a version this build does not know; nothing
    /// is written.
    #[error("stored Atlas view state has unsupported version {found}")]
    Unsupported {
        /// The unknown version.
        found: u32,
    },
    /// The view state could not be represented in the state file.
    #[error("Atlas view state could not be serialized: {0}")]
    Serialize(String),
}

/// The outcome of loading view state.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadedViewState {
    /// Nothing is saved yet.
    Missing,
    /// State of the current version.
    Current(AtlasViewState),
    /// State of a version this build does not know. Surface it; do not overwrite it.
    Unsupported {
        /// The stored version.
        found: u32,
    },
}

/// The interactive state file the environment selects.
#[must_use]
pub fn view_state_path(environment: &impl ConfigEnvironment) -> PathBuf {
    user_state::default_tui_state_path_with_environment(environment)
}

fn stored_version(table: &toml::Table) -> u32 {
    table
        .get("version")
        .and_then(toml::Value::as_integer)
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or(0)
}

/// Load view state from the state file at `path`.
///
/// # Errors
///
/// * [`PersistenceError::State`] when the file cannot be read, is not TOML, or the current
///   version's section is malformed.
pub fn load_view_state(path: &Path) -> Result<LoadedViewState, PersistenceError> {
    let Some(table) =
        user_state::load_app_state::<toml::Table>(path, ATLAS_STATE_APP, VIEW_STATE_SECTION)?
    else {
        return Ok(LoadedViewState::Missing);
    };
    match ViewStateCompatibility::of(stored_version(&table)) {
        ViewStateCompatibility::Unsupported { found } => Ok(LoadedViewState::Unsupported { found }),
        ViewStateCompatibility::Current => toml::Value::Table(table)
            .try_into::<AtlasViewState>()
            .map(LoadedViewState::Current)
            .map_err(|error| {
                PersistenceError::State(LayersError::Composition {
                    message: format!(
                        "{}: [apps.{ATLAS_STATE_APP}.{VIEW_STATE_SECTION}]: {}",
                        path.display(),
                        error.message().trim()
                    ),
                })
            }),
    }
}

/// Keep `prior`'s keys that `known` does not name.
fn keep_unknown(prior: &toml::Table, next: &mut toml::Table, known: &[&str]) {
    for (key, value) in prior {
        if !known.contains(&key.as_str()) && !next.contains_key(key) {
            next.insert(key.clone(), value.clone());
        }
    }
}

fn merge_unknown(prior: &toml::Table, next: &mut toml::Table) {
    keep_unknown(prior, next, STATE_KEYS);
    let (Some(prior_views), Some(next_views)) = (
        prior.get("views").and_then(toml::Value::as_table),
        next.get_mut("views").and_then(toml::Value::as_table_mut),
    ) else {
        return;
    };
    for (key, next_view) in next_views.iter_mut() {
        let (Some(prior_view), Some(next_view)) = (
            prior_views.get(key).and_then(toml::Value::as_table),
            next_view.as_table_mut(),
        ) else {
            continue;
        };
        keep_unknown(prior_view, next_view, VIEW_KEYS);
        if let (Some(prior_settings), Some(next_settings)) = (
            prior_view.get("settings").and_then(toml::Value::as_table),
            next_view
                .get_mut("settings")
                .and_then(toml::Value::as_table_mut),
        ) {
            keep_unknown(prior_settings, next_settings, SETTINGS_KEYS);
        }
    }
}

/// Save view state to the state file at `path`, atomically and without touching other
/// sections.
///
/// The file is not locked: one of two concurrent changes to it, in any section, can be lost.
///
/// # Errors
///
/// * [`PersistenceError::Unsupported`] when `state` or the file holds a version this build
///   does not know (nothing is written).
/// * [`PersistenceError::Serialize`] when `state` cannot be represented.
/// * [`PersistenceError::State`] when the file cannot be read, parsed or written.
pub fn save_view_state(path: &Path, state: &AtlasViewState) -> Result<(), PersistenceError> {
    if let ViewStateCompatibility::Unsupported { found } = state.compatibility() {
        return Err(PersistenceError::Unsupported { found });
    }
    let next = match toml::Value::try_from(state) {
        Ok(toml::Value::Table(table)) => table,
        Ok(_) => return Err(PersistenceError::Serialize("not a table".to_owned())),
        Err(error) => return Err(PersistenceError::Serialize(error.to_string())),
    };
    let mut refused = None;
    let result = user_state::update_app_state::<toml::Table>(
        path,
        ATLAS_STATE_APP,
        VIEW_STATE_SECTION,
        |prior| {
            let mut next = next;
            if let Some(prior) = prior {
                if let ViewStateCompatibility::Unsupported { found } =
                    ViewStateCompatibility::of(stored_version(&prior))
                {
                    refused = Some(found);
                    return Err(format!("unsupported view state version {found}"));
                }
                merge_unknown(&prior, &mut next);
            }
            Ok(Some(next))
        },
    );
    match (refused, result) {
        (Some(found), _) => Err(PersistenceError::Unsupported { found }),
        (None, result) => result.map_err(PersistenceError::State),
    }
}

#[cfg(test)]
mod tests {
    use bcode_atlas_models::{
        ChildPlacementPolicy, FrameId, NamedView, NodeId, PinnedPlacement, Point, Size,
    };
    use bcode_session_models::SessionId;

    use super::*;

    fn sample() -> AtlasViewState {
        let mut state = AtlasViewState::default();
        let node = NodeId::Session(SessionId::new());
        let view = state.view_mut("all");
        view.settings.theme = Some("nord".to_owned());
        view.set_pin(PinnedPlacement {
            node: node.clone(),
            policy: ChildPlacementPolicy::InlineAtSpawn,
            frame: FrameId::Root,
            position: Point::new(3.5, -2.0),
        });
        view.set_size(
            node,
            ChildPlacementPolicy::SideGallery,
            Some(Size::new(80.0, 30.0)),
        );
        state.active_view = Some("all".to_owned());
        state
            .views
            .insert("failures".to_owned(), NamedView::new("Failures"));
        state
    }

    #[test]
    fn round_trips_beside_other_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tui.toml");
        std::fs::write(&path, "[theme]\nname = \"dracula\"\n").unwrap();
        assert_eq!(load_view_state(&path).unwrap(), LoadedViewState::Missing);
        let state = sample();
        save_view_state(&path, &state).unwrap();
        assert_eq!(
            load_view_state(&path).unwrap(),
            LoadedViewState::Current(state)
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("dracula"), "other sections are kept: {text}");
    }

    #[test]
    fn newer_versions_are_surfaced_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tui.toml");
        let newer = "[apps.atlas.view_state]\nversion = 99\nfuture = \"x\"\n";
        std::fs::write(&path, newer).unwrap();
        assert_eq!(
            load_view_state(&path).unwrap(),
            LoadedViewState::Unsupported { found: 99 }
        );
        assert!(matches!(
            save_view_state(&path, &sample()),
            Err(PersistenceError::Unsupported { found: 99 })
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
    }

    #[test]
    fn unknown_keys_of_the_current_version_survive_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tui.toml");
        std::fs::write(
            &path,
            "[apps.atlas.view_state]\nversion = 1\nfuture_top = 1\n\
             [apps.atlas.view_state.views.all]\nname = \"all\"\nfuture_view = true\n\
             [apps.atlas.view_state.views.all.settings]\nfuture_setting = \"keep\"\n\
             [apps.atlas.view_state.views.gone]\nname = \"gone\"\n",
        )
        .unwrap();
        let LoadedViewState::Current(mut state) = load_view_state(&path).unwrap() else {
            panic!("current state expected");
        };
        state.views.remove("gone");
        save_view_state(&path, &state).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for kept in ["future_top", "future_view", "future_setting"] {
            assert!(text.contains(kept), "{kept} kept: {text}");
        }
        assert!(!text.contains("gone"), "removed views stay removed: {text}");
    }
}
