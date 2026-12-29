//! Exact Bcode CLI identity offered to commands started by tools.
//!
//! A command that runs `bcode` must reach the daemon artifact and state location serving
//! the session that started it. A search-path lookup can resolve a different build, which
//! then talks to a different daemon or state location. The daemon therefore publishes a
//! per-artifact directory whose only `bcode` entry links to its own pinned executable and
//! describes it, the state root and the session in a typed host context entry.

use std::path::{Path, PathBuf};

use bcode_session_models::SessionId;

/// Name of the CLI entry published in [`ServerBcodeCli::cli_directory`].
const CLI_ENTRY_NAME: &str = if cfg!(windows) { "bcode.exe" } else { "bcode" };

/// Verified Bcode executable serving this daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerBcodeCli {
    executable: PathBuf,
    cli_directory: Option<PathBuf>,
}

impl ServerBcodeCli {
    /// Describe `executable` and publish its CLI directory beneath `state_root`.
    ///
    /// Publication is best-effort: when the directory cannot be prepared, commands still
    /// receive the exact executable path, but no search-path entry is offered.
    #[must_use]
    pub fn publish(executable: &Path, digest: &str, state_root: &Path) -> Self {
        let cli_directory = publish_cli_directory(executable, digest, state_root)
            .map_err(|error| {
                tracing::warn!(
                    %error,
                    executable = %executable.display(),
                    "could not publish the Bcode CLI directory for shell commands"
                );
            })
            .ok();
        Self {
            executable: executable.to_path_buf(),
            cli_directory,
        }
    }

    /// Directory whose `bcode` entry resolves to the pinned executable, when published.
    #[cfg(test)]
    #[must_use]
    pub fn cli_directory(&self) -> Option<&Path> {
        self.cli_directory.as_deref()
    }
}

/// The line of the default system prompt about running `bcode`, for a daemon that Bcode's own
/// executable serves. `cli` is `None` when that executable failed verification.
#[must_use]
pub fn prompt_guidance(cli: Option<&ServerBcodeCli>) -> String {
    let Some(cli) = cli else {
        return "* The canonical Bcode executable of this daemon is unavailable or failed verification, so do not run other operational Bcode CLI actions. Do not silently substitute PATH, install, or mutable build paths; report the problem rather than falling back.\n".to_owned();
    };
    let resolution = if cli.cli_directory.is_some() {
        "in shell commands a bare `bcode` already resolves to it, with"
    } else {
        "in shell commands its path is BCODE_EXECUTABLE, with"
    };
    format!(
        "* For other operational Bcode CLI actions, use the canonical executable from the latest Bcode runtime snapshot; {resolution} BCODE_STATE_DIR, BCODE_SESSION_ID and (when the session was started with one file) BCODE_CONFIG exported. Preserve the intended state root and configuration context. Do not silently substitute PATH, install, or mutable build paths; if the canonical executable is unavailable or fails verification, report the problem rather than falling back.\n"
    )
}

/// Typed host context entry for one invocation of `session_id`.
///
/// Without `cli`, commands still learn the state root and the session, so that a `bcode` they find
/// on `PATH` uses the state of this daemon.
#[must_use]
pub fn host_context_entry(
    cli: Option<&ServerBcodeCli>,
    state_root: &Path,
    session_store: Option<PathBuf>,
    launch: Option<&bcode_config::ConfigLaunchContext>,
    session_id: SessionId,
) -> bcode_tool::ToolHostContextEntry {
    let context = bcode_tool::ToolBcodeRuntimeContext {
        executable: cli.map(|cli| cli.executable.clone()),
        cli_directory: cli.and_then(|cli| cli.cli_directory.clone()),
        state_root: state_root.to_path_buf(),
        session_store,
        config_file: launch.and_then(session_config_file).map(Path::to_path_buf),
        session_id: session_id.to_string(),
    };
    bcode_tool::ToolHostContextEntry {
        schema: bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA.to_owned(),
        schema_version: bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA_VERSION,
        payload: serde_json::to_value(context).unwrap_or(serde_json::Value::Null),
    }
}

/// The configuration file that commands of a session started with `launch` use, if any.
///
/// That is the single explicit file, also when the client made a choice by name beside it:
/// without the file a command would fall back to the default configuration and its rules for
/// tools. Several files or other inline settings are left to the command to resolve explicitly.
fn session_config_file(launch: &bcode_config::ConfigLaunchContext) -> Option<&Path> {
    // A launch that was recovered has only the sources, which also tell a choice by name from
    // other inline settings.
    let (files, inline) = launch.recovery_sources.as_ref().map_or_else(
        || {
            (
                launch.config_files.iter().collect(),
                launch.inline_overrides,
            )
        },
        |sources| (explicit_files(sources), sources.inline_overrides),
    );
    match files.as_slice() {
        [file] if !inline && file.is_absolute() => Some(file.as_path()),
        _ => None,
    }
}

/// The files that the client named and that count: an exclusive one replaces all others.
fn explicit_files(sources: &bcode_config::recovery::ConfigRecoverySources) -> Vec<&PathBuf> {
    sources.exclusive_config_path.as_ref().map_or_else(
        || {
            [
                &sources.base_config_path,
                &sources.env_config_path,
                &sources.cli_config_path,
            ]
            .into_iter()
            .flatten()
            .collect()
        },
        |exclusive| vec![exclusive],
    )
}

fn cli_directory_path(state_root: &Path, digest: &str) -> PathBuf {
    let label: String = digest
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect();
    state_root.join("runtime").join("cli").join(label)
}

#[cfg(unix)]
fn publish_cli_directory(
    executable: &Path,
    digest: &str,
    state_root: &Path,
) -> std::io::Result<PathBuf> {
    if !executable.is_absolute() || digest.is_empty() {
        return Err(std::io::Error::other(
            "the pinned executable path must be absolute and have a digest",
        ));
    }
    let directory = cli_directory_path(state_root, digest);
    bcode_confined_fs::create_private_dir_all(&directory)?;
    let entry = directory.join(CLI_ENTRY_NAME);
    if std::fs::read_link(&entry).is_ok_and(|target| target == executable) {
        return Ok(directory);
    }
    // Publish atomically so concurrent daemons of the same artifact never observe a
    // missing or partially written entry.
    let staged = directory.join(format!(".{CLI_ENTRY_NAME}.{}", std::process::id()));
    let _ = std::fs::remove_file(&staged);
    std::os::unix::fs::symlink(executable, &staged)?;
    std::fs::rename(&staged, &entry).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    Ok(directory)
}

#[cfg(not(unix))]
fn publish_cli_directory(
    _executable: &Path,
    _digest: &str,
    _state_root: &Path,
) -> std::io::Result<PathBuf> {
    // Symbolic links require elevated privileges on Windows; commands receive the exact
    // executable path instead.
    Err(std::io::Error::other(
        "CLI directory publication is unavailable on this platform",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn published_entry_resolves_to_the_pinned_executable() {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("images").join("bcode-abc");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();

        let cli = ServerBcodeCli::publish(&executable, "abcdef0123", root.path());
        let directory = cli.cli_directory().expect("published directory");
        assert_eq!(
            std::fs::canonicalize(directory.join("bcode")).unwrap(),
            std::fs::canonicalize(&executable).unwrap()
        );

        // Republishing is idempotent and a different artifact gets its own directory.
        let again = ServerBcodeCli::publish(&executable, "abcdef0123", root.path());
        assert_eq!(again.cli_directory(), Some(directory));
        let other = ServerBcodeCli::publish(&executable, "999999", root.path());
        assert_ne!(other.cli_directory(), Some(directory));
    }

    #[test]
    fn relative_executable_is_not_published() {
        let root = tempfile::tempdir().unwrap();
        let cli = ServerBcodeCli::publish(Path::new("bcode"), "abc", root.path());
        assert!(cli.cli_directory().is_none());
        // Without the published directory, a bare `bcode` is whatever PATH holds.
        assert!(!prompt_guidance(Some(&cli)).contains("a bare `bcode`"));
        assert!(prompt_guidance(Some(&cli)).contains("BCODE_EXECUTABLE"));
    }

    #[test]
    fn host_context_round_trips_through_the_typed_contract() {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("bcode-image");
        std::fs::write(&executable, b"").unwrap();
        let cli = ServerBcodeCli::publish(&executable, "abc123", root.path());
        let session_id = SessionId::new();
        let config = root.path().join("bcode.toml");
        let mut launch = bcode_config::ConfigLaunchContext {
            config_files: vec![config.clone()],
            inline_overrides: true,
            provider_config_directory: PathBuf::from("/providers"),
            recovery_sources: Some(bcode_config::recovery::ConfigRecoverySources {
                active_context: Some("work".into()),
                model_profile: Some("fast".into()),
                env_config_path: Some(config.clone()),
                ..Default::default()
            }),
        };
        let entry = host_context_entry(
            Some(&cli),
            root.path(),
            Some(root.path().join("store")),
            Some(&launch),
            session_id,
        );
        assert_eq!(entry.schema, bcode_tool::TOOL_BCODE_RUNTIME_CONTEXT_SCHEMA);
        let decoded: bcode_tool::ToolBcodeRuntimeContext =
            serde_json::from_value(entry.payload).unwrap();
        assert_eq!(decoded.executable, Some(executable));
        assert_eq!(decoded.session_store, Some(root.path().join("store")));
        assert_eq!(decoded.config_file, Some(config));
        assert_eq!(decoded.session_id, session_id.to_string());

        // The file is not all that the client had.
        launch.recovery_sources.as_mut().unwrap().inline_overrides = true;
        let entry = host_context_entry(None, root.path(), None, Some(&launch), session_id);
        let decoded: bcode_tool::ToolBcodeRuntimeContext =
            serde_json::from_value(entry.payload).unwrap();
        assert_eq!(decoded.config_file, None);

        let entry = host_context_entry(None, root.path(), None, None, session_id);
        let decoded: bcode_tool::ToolBcodeRuntimeContext =
            serde_json::from_value(entry.payload).unwrap();
        assert_eq!(
            decoded,
            bcode_tool::ToolBcodeRuntimeContext {
                executable: None,
                cli_directory: None,
                state_root: root.path().to_path_buf(),
                session_store: None,
                config_file: None,
                session_id: session_id.to_string(),
            }
        );
    }

    #[test]
    fn commands_get_only_a_single_absolute_file() {
        let launch = |files: &[&str], inline_overrides| bcode_config::ConfigLaunchContext {
            config_files: files.iter().map(PathBuf::from).collect(),
            inline_overrides,
            provider_config_directory: PathBuf::from("/providers"),
            recovery_sources: None,
        };
        assert_eq!(
            session_config_file(&launch(&["/a.toml"], false)),
            Some(Path::new("/a.toml"))
        );
        assert_eq!(session_config_file(&launch(&["/a.toml"], true)), None);
        assert_eq!(
            session_config_file(&launch(&["/a.toml", "/b.toml"], false)),
            None
        );
        assert_eq!(session_config_file(&launch(&["a.toml"], false)), None);
    }

    #[test]
    fn a_recovered_launch_names_its_file_by_its_sources() {
        use bcode_config::recovery::ConfigRecoverySources;
        let file = |sources: ConfigRecoverySources| {
            session_config_file(&bcode_config::ConfigLaunchContext {
                recovery_sources: Some(sources),
                ..Default::default()
            })
            .map(Path::to_path_buf)
        };
        let (a, b) = (PathBuf::from("/a.toml"), PathBuf::from("/b.toml"));
        for sources in [
            ConfigRecoverySources {
                base_config_path: Some(a.clone()),
                ..Default::default()
            },
            ConfigRecoverySources {
                env_config_path: Some(a.clone()),
                ..Default::default()
            },
            ConfigRecoverySources {
                cli_config_path: Some(a.clone()),
                ..Default::default()
            },
            // Alone, whatever else is named.
            ConfigRecoverySources {
                exclusive_config_path: Some(a.clone()),
                env_config_path: Some(b.clone()),
                ..Default::default()
            },
        ] {
            assert_eq!(file(sources), Some(a.clone()));
        }
        let several = ConfigRecoverySources {
            env_config_path: Some(a),
            cli_config_path: Some(b),
            ..Default::default()
        };
        assert_eq!(file(several), None);
        assert_eq!(file(ConfigRecoverySources::default()), None);
    }
}
