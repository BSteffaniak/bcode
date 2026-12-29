#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! State that belongs to the whole Bcode process, in one place.
//!
//! A plugin installed as a dynamic library links its own copy of every crate, so it has its own
//! copy of every `static`: what the program set, such as the configuration that `--config-only`
//! selects, is not there. A command line that runs in such a library must see the state of the
//! program that runs it. So what a command reads of the process is kept here and not in the crates
//! it concerns: the program takes a [`snapshot`], the plugin SDK carries it into the library, and
//! [`install`] puts it in place there while the command runs.
//!
//! The architecture check (`cargo xtask architecture`) lists the other statics of the crates that a
//! command links, each with the reason why the library may have its own.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{PoisonError, RwLock};

pub use bcode_config_layers::ConfigLoadOverrides;
use bcode_provider_auth_models::AuthProviderContribution;

static STATE: RwLock<ProcessState> = RwLock::new(ProcessState::new());

/// What a Bcode process set for itself.
///
/// `Debug` never shows configuration contents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessState {
    /// The configuration layers that the command line selected.
    pub config_overrides: Option<ConfigLoadOverrides>,
    /// The durable state location that the command line selected.
    pub state_location: Option<StateRoots>,
    /// Names, never values, of environment variables that commands must not inherit.
    pub host_private_env: BTreeSet<String>,
    /// The enabled authentication providers by provider ID, once the plugin host declared them.
    pub enabled_auth_providers: Option<BTreeMap<String, EnabledAuthProvider>>,
    /// The program that runs this library; `None` in the program itself.
    pub host: Option<HostProgram>,
    /// Whether a verified daemon connection pins the program's executable image.
    pub pins_executable: bool,
    /// The program's executable image, once it is pinned. Whoever pinned it holds it.
    pub pinned_executable: Option<PinnedExecutable>,
}

impl ProcessState {
    const fn new() -> Self {
        Self {
            config_overrides: None,
            state_location: None,
            host_private_env: BTreeSet::new(),
            enabled_auth_providers: None,
            host: None,
            pins_executable: false,
            pinned_executable: None,
        }
    }
}

/// An explicitly selected state location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateRoots {
    /// Primary durable state root.
    pub root: PathBuf,
    /// Root of the canonical session store.
    pub sessions_root: PathBuf,
}

/// An authentication provider and the enabled plugin that declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnabledAuthProvider {
    /// The declaring plugin.
    pub plugin_id: String,
    /// Its declaration.
    pub contribution: AuthProviderContribution,
}

/// The identity of the program that runs a library, which is not that of the library's own build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProgram {
    /// Produced-artifact identity, which routes to the program's daemon.
    pub artifact_id: String,
    /// Whether release automation embedded that identity, rather than it being the digest of the
    /// executable.
    pub artifact_id_embedded: bool,
    /// Build fingerprint.
    pub build_fingerprint: String,
    /// The formats the program shares with its daemon.
    pub formats: DaemonFormats,
}

/// Versions of the formats that a program and its daemon share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonFormats {
    /// IPC protocol.
    pub protocol: u16,
    /// Session event schema.
    pub session_events: u32,
    /// Session storage writer epoch.
    pub storage_writer: u32,
}

/// The pinned image of the running executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedExecutable {
    /// Immutable launch path.
    pub path: PathBuf,
    /// SHA-256 of its bytes, lowercase hexadecimal.
    pub digest: String,
}

/// Read the process state.
pub fn read<R>(read: impl FnOnce(&ProcessState) -> R) -> R {
    read(&STATE.read().unwrap_or_else(PoisonError::into_inner))
}

/// Change the process state.
pub fn update<R>(update: impl FnOnce(&mut ProcessState) -> R) -> R {
    update(&mut STATE.write().unwrap_or_else(PoisonError::into_inner))
}

/// The whole process state, to carry it into a library.
#[must_use]
pub fn snapshot() -> ProcessState {
    read(Clone::clone)
}

/// Restores the previous process state when dropped.
#[derive(Debug)]
#[must_use = "the state is in place only while the guard lives"]
pub struct InstalledState {
    previous: Option<ProcessState>,
}

/// Replace the process state while the returned guard lives.
pub fn install(state: ProcessState) -> InstalledState {
    InstalledState {
        previous: Some(update(|current| std::mem::replace(current, state))),
    }
}

impl Drop for InstalledState {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            update(|current| *current = previous);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installed_state_ends_with_its_guard_and_hides_configuration() {
        let state = ProcessState {
            config_overrides: Some(ConfigLoadOverrides {
                cli_config_toml: Some("token = 'hidden-value'".to_owned()),
                ..ConfigLoadOverrides::default()
            }),
            pins_executable: true,
            ..ProcessState::default()
        };
        assert!(!format!("{state:?}").contains("hidden-value"));
        let installed = install(state.clone());
        assert_eq!(snapshot(), state);
        drop(installed);
        assert_eq!(snapshot(), ProcessState::default());
    }
}
