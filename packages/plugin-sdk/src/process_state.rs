//! The state of the program's process in a plugin's library (`process-state/v1`, declared in
//! `bpdl/cli-extension.bpdl`).
//!
//! A library has its own copy of every static, so what the program set for its whole process
//! ([`bcode_process_state`]) is carried there: with each command that the library runs, and into a
//! terminal frontend before its first operation and after each change. A frontend that is built
//! into the program shares the program's state and gets none.

use crate::cli_extension::{path, path_text};

pub use crate::cli_extension::state_contract as contract;

/// Extension contract id of the state for a terminal frontend.
pub const PROCESS_STATE: &str = contract::INTERFACE_ID_STR;
/// Version of the contract.
pub const VERSION: u32 = 1;

impl contract::State {
    /// The state `state` of the program `host`, as it goes to a library.
    ///
    /// # Errors
    ///
    /// Returns an error when a declaration of an authentication provider cannot be encoded.
    pub fn of(
        state: bcode_process_state::ProcessState,
        host: bcode_process_state::HostProgram,
    ) -> Result<Self, serde_json::Error> {
        let enabled_auth_providers = state
            .enabled_auth_providers
            .map(|providers| {
                providers
                    .into_values()
                    .map(|provider| {
                        Ok(contract::AuthProvider {
                            plugin_id: provider.plugin_id,
                            contribution: serde_json::to_string(&provider.contribution)?,
                        })
                    })
                    .collect::<Result<Vec<_>, serde_json::Error>>()
            })
            .transpose()?;
        Ok(Self {
            config_overrides: state
                .config_overrides
                .map(|overrides| contract::ConfigOverrides {
                    exclusive_config_path: overrides
                        .exclusive_config_path
                        .as_deref()
                        .map(path_text),
                    base_config_path: overrides.base_config_path.as_deref().map(path_text),
                    env_config_path: overrides.env_config_path.as_deref().map(path_text),
                    env_config_toml: overrides.env_config_toml,
                    cli_config_path: overrides.cli_config_path.as_deref().map(path_text),
                    cli_config_toml: overrides.cli_config_toml,
                }),
            state_location: state
                .state_location
                .map(|location| contract::StateLocation {
                    root: path_text(&location.root),
                    sessions_root: path_text(&location.sessions_root),
                }),
            host_private_env: state.host_private_env.into_iter().collect(),
            enabled_auth_providers,
            host: contract::HostProgram {
                artifact_id: host.artifact_id,
                artifact_id_embedded: host.artifact_id_embedded,
                build_fingerprint: host.build_fingerprint,
                protocol: host.formats.protocol,
                session_events: host.formats.session_events,
                storage_writer: host.formats.storage_writer,
            },
            pins_executable: state.pins_executable,
            pinned_executable: state
                .pinned_executable
                .map(|pinned| contract::PinnedExecutable {
                    path: path_text(&pinned.path),
                    digest: pinned.digest,
                }),
        })
    }
}

impl TryFrom<contract::State> for bcode_process_state::ProcessState {
    type Error = serde_json::Error;

    fn try_from(state: contract::State) -> Result<Self, Self::Error> {
        let enabled_auth_providers = state
            .enabled_auth_providers
            .map(|providers| {
                providers
                    .into_iter()
                    .map(|provider| {
                        let contribution: bcode_provider_auth_models::AuthProviderContribution =
                            serde_json::from_str(&provider.contribution)?;
                        Ok((
                            contribution.provider_id.clone(),
                            bcode_process_state::EnabledAuthProvider {
                                plugin_id: provider.plugin_id,
                                contribution,
                            },
                        ))
                    })
                    .collect::<Result<_, serde_json::Error>>()
            })
            .transpose()?;
        Ok(Self {
            config_overrides: state.config_overrides.map(|overrides| {
                bcode_process_state::ConfigLoadOverrides {
                    exclusive_config_path: overrides.exclusive_config_path.map(path),
                    base_config_path: overrides.base_config_path.map(path),
                    env_config_path: overrides.env_config_path.map(path),
                    env_config_toml: overrides.env_config_toml,
                    cli_config_path: overrides.cli_config_path.map(path),
                    cli_config_toml: overrides.cli_config_toml,
                }
            }),
            state_location: state
                .state_location
                .map(|location| bcode_process_state::StateRoots {
                    root: path(location.root),
                    sessions_root: path(location.sessions_root),
                }),
            host_private_env: state.host_private_env.into_iter().collect(),
            enabled_auth_providers,
            host: Some(bcode_process_state::HostProgram {
                artifact_id: state.host.artifact_id,
                artifact_id_embedded: state.host.artifact_id_embedded,
                build_fingerprint: state.host.build_fingerprint,
                formats: bcode_process_state::DaemonFormats {
                    protocol: state.host.protocol,
                    session_events: state.host.session_events,
                    storage_writer: state.host.storage_writer,
                },
            }),
            pins_executable: state.pins_executable,
            pinned_executable: state.pinned_executable.map(|pinned| {
                bcode_process_state::PinnedExecutable {
                    path: path(pinned.path),
                    digest: pinned.digest,
                }
            }),
        })
    }
}

/// The state that a terminal frontend got from the program, until the component ends.
#[derive(Default)]
pub(crate) struct FrontendState(std::sync::Mutex<Option<bcode_process_state::InstalledState>>);

impl FrontendState {
    pub(crate) fn install(&self, state: contract::State) -> Result<(), serde_json::Error> {
        let state = state.try_into()?;
        let mut installed = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(installed) = &*installed {
            installed.replace(state);
        } else {
            *installed = Some(bcode_process_state::install(state));
        }
        drop(installed);
        Ok(())
    }
}
