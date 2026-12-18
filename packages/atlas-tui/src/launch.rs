//! Launching Atlas: its command line, the daemon it attaches to, and the session it opens.
//!
//! `bcode-atlas` is its own executable, so its artifact identity names no daemon. It attaches to
//! the daemon of the installed Bcode executable (`--bcode`, else `BCODE_BIN`, else the `bcode`
//! beside `bcode-atlas`, else `bcode` on `PATH`), verified for this process's resolved state location and configuration directory
//! through the client's installed-Bcode targeting. A missing daemon is started with that
//! executable's own lifecycle command, given the same explicit state location, so both
//! processes resolve the same state and the client connects only to a daemon serving it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bcode_client::{BcodeClient, InstalledBcodeError, InstalledDaemonStart};
use bcode_config::{StateLocationGuard, StateLocationSelection};
use bcode_session_models::SessionId;
use clap::Parser;

/// Longest wait for a started daemon to answer.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Pause between attempts to reach a starting daemon.
const START_POLL: Duration = Duration::from_millis(150);

/// Atlas: Bcode on a zoomable plane.
#[derive(Debug, Clone, Parser)]
#[command(name = "bcode-atlas", version, about)]
pub struct AtlasArgs {
    /// Session to open; without one, a new session starts in the current directory.
    #[arg(value_name = "SESSION")]
    pub session: Option<String>,
    /// Run as if started in this directory.
    #[arg(short = 'C', long = "path", value_name = "DIR")]
    pub path: Option<PathBuf>,
    /// The Bcode executable whose daemon Atlas attaches to. Takes precedence over `BCODE_BIN`.
    #[arg(long, value_name = "PATH")]
    pub bcode: Option<PathBuf>,
    /// Use an explicit absolute durable state root.
    #[arg(
        long = "state-root",
        value_name = "DIR",
        conflicts_with = "state_profile"
    )]
    pub state_root: Option<PathBuf>,
    /// Select a named `[state.profile.<name>]` durable state location.
    #[arg(long = "state-profile", value_name = "PROFILE")]
    pub state_profile: Option<String>,
}

/// Why Atlas could not start.
#[derive(Debug)]
pub enum LaunchError {
    /// Arguments are invalid.
    Usage(String),
    /// The daemon could not be reached or started.
    Daemon(String),
    /// The session could not be opened or created.
    Session(String),
    /// Terminal or runtime I/O failed.
    Io(std::io::Error),
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(message) | Self::Daemon(message) | Self::Session(message) => {
                formatter.write_str(message)
            }
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for LaunchError {}

impl From<std::io::Error> for LaunchError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// The resolved state location this process uses, kept for its lifetime.
pub struct StateSelection {
    /// The explicit root passed on to a daemon Atlas starts, when one was selected.
    pub root: Option<PathBuf>,
    _guard: Option<StateLocationGuard>,
}

/// Resolve `--state-root` / `--state-profile` as Bcode does and make it this process's state
/// location.
///
/// # Errors
/// * The selected location is relative, undeclared, missing or unwritable.
pub fn select_state(args: &AtlasArgs) -> Result<StateSelection, LaunchError> {
    let selection = StateLocationSelection {
        root: args.state_root.clone(),
        profile: args.state_profile.clone(),
    };
    if selection.is_empty() {
        return Ok(StateSelection {
            root: None,
            _guard: None,
        });
    }
    let config =
        bcode_config::load_config().map_err(|error| LaunchError::Usage(error.to_string()))?;
    let resolved = bcode_config::resolve_state_location_set(&config.state, &selection)
        .map_err(|error| LaunchError::Usage(error.to_string()))?;
    let root = resolved.primary().root().to_path_buf();
    let guard = bcode_config::push_process_state_location(resolved.primary());
    Ok(StateSelection {
        root: Some(root),
        _guard: Some(guard),
    })
}

/// The Bcode executable Atlas attaches through: `--bcode`, else `BCODE_BIN`, else the `bcode`
/// installed beside this executable, else the first `bcode` on `PATH`.
///
/// The sibling comes before `PATH` because a build or install puts both executables in one
/// directory, and that `bcode` speaks this Atlas's protocol, where an older one on `PATH` may not.
///
/// # Errors
/// * No executable is named, none is installed beside Atlas, and none is on `PATH`.
pub fn bcode_executable(args: &AtlasArgs) -> Result<PathBuf, LaunchError> {
    let own = std::env::current_exe().ok();
    resolve_bcode(
        args.bcode.as_deref(),
        std::env::var_os(bcode_daemon_lifecycle::BCODE_BIN_ENV).as_deref(),
        own.as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
    .ok_or_else(|| {
        LaunchError::Daemon(
            "no Bcode executable: install bcode beside bcode-atlas or on PATH, set BCODE_BIN, or pass --bcode"
                .to_owned(),
        )
    })
}

/// [`bcode_executable`] over explicit inputs. A set `BCODE_BIN` that names no executable selects
/// nothing rather than falling back, as for every Bcode client.
fn resolve_bcode(
    explicit: Option<&Path>,
    bcode_bin: Option<&std::ffi::OsStr>,
    own_executable: Option<&Path>,
    path: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit {
        return Some(explicit.to_path_buf());
    }
    if bcode_bin.is_some_and(|value| !value.is_empty()) {
        return bcode_daemon_lifecycle::installed_bcode_executable_from(bcode_bin, None);
    }
    own_executable
        .and_then(|own| own.canonicalize().ok())
        .and_then(|own| own.parent().map(Path::to_path_buf))
        .and_then(|directory| {
            bcode_daemon_lifecycle::installed_bcode_executable_from(
                None,
                Some(directory.as_os_str()),
            )
        })
        .or_else(|| bcode_daemon_lifecycle::installed_bcode_executable_from(None, path))
}

/// A client of the daemon `executable` serves for this process's state, starting it with
/// `state_root` when none runs.
///
/// # Errors
/// * The executable or its daemon cannot be verified, or the daemon does not start.
pub async fn connect(
    executable: &Path,
    state_root: Option<&Path>,
) -> Result<BcodeClient, LaunchError> {
    match verified(executable).await {
        Ok(installed) => return Ok(installed.into_client()),
        Err(InstalledBcodeError::NotRunning) => {}
        Err(error) => return Err(daemon_error(&error)),
    }
    start_daemon(executable, state_root).await?;
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        match verified(executable).await {
            Ok(installed) => return Ok(installed.into_client()),
            Err(InstalledBcodeError::NotRunning) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(START_POLL).await;
            }
            Err(error) => return Err(daemon_error(&error)),
        }
    }
}

/// The launch error for a daemon that cannot be reached: a Bcode of another IPC protocol is
/// named as such, with how to pick a matching one.
fn daemon_error(error: &InstalledBcodeError) -> LaunchError {
    match error {
        InstalledBcodeError::ProtocolMismatch {
            executable,
            daemon,
            client,
        } => LaunchError::Daemon(format!(
            "the Bcode at {} speaks IPC v{daemon}; this Atlas needs v{client}. Update Bcode, or pass --bcode <path> (or set BCODE_BIN) to a matching build",
            executable.display()
        )),
        error => LaunchError::Daemon(error.to_string()),
    }
}

/// Attempts at verifying the executable's identity, which a bounded probe of the executable
/// answers; a large unoptimized build on a busy machine can miss one probe's deadline.
const IDENTITY_ATTEMPTS: usize = 3;

/// The verified installed Bcode at `executable`, attaching only to a running daemon.
async fn verified(executable: &Path) -> Result<bcode_client::InstalledBcode, InstalledBcodeError> {
    let mut attempt = 1;
    loop {
        match BcodeClient::for_bcode_executable(executable, InstalledDaemonStart::Never).await {
            Err(InstalledBcodeError::Unverified {
                error: bcode_daemon_lifecycle::DaemonTargetError::IdentityUnavailable,
                ..
            }) if attempt < IDENTITY_ATTEMPTS => attempt += 1,
            result => return result,
        }
    }
}

/// Start `executable`'s daemon for `state_root` with its own lifecycle command.
///
/// # Errors
/// * The command cannot run, fails, or does not finish in time.
pub async fn start_daemon(executable: &Path, state_root: Option<&Path>) -> Result<(), LaunchError> {
    let mut command = tokio::process::Command::new(executable);
    // Atlas run from a Bcode shell inherits that daemon's endpoint and log variables: they
    // would start a daemon at another endpoint and truncate the parent daemon's log.
    bcode_daemon_lifecycle::without_inherited_daemon_environment(&mut command);
    if let Some(root) = state_root {
        // The environment selects the same root for the executable's start-up, before it
        // reads its arguments, so it reuses the executable digest cached there.
        command
            .env(bcode_config::BCODE_STATE_DIR_ENV, root)
            .arg("--state-root")
            .arg(root);
    }
    let output = command
        .args(["server", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(START_TIMEOUT, output)
        .await
        .map_err(|_| LaunchError::Daemon("Bcode did not start in time".to_owned()))?
        .map_err(|error| {
            LaunchError::Daemon(format!("could not run {}: {error}", executable.display()))
        })?;
    if output.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    Err(LaunchError::Daemon(format!(
        "Bcode could not be started: {}",
        message.trim()
    )))
}

/// The session to open: `requested`, else a new one in the current directory.
///
/// # Errors
/// * `requested` is not a session id, or creating a session fails.
pub async fn session(
    client: &BcodeClient,
    requested: Option<&str>,
) -> Result<SessionId, LaunchError> {
    if let Some(requested) = requested {
        return requested
            .parse::<SessionId>()
            .map_err(|_| LaunchError::Usage(format!("not a session id: {requested}")));
    }
    let cwd = std::env::current_dir()?;
    client
        .create_session_in_working_directory(None, cwd)
        .await
        .map(|summary| summary.id)
        .map_err(|error| LaunchError::Session(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory holding an executable `bcode`, and the canonical path of that file.
    fn bcode_in(root: &Path, name: &str) -> (PathBuf, PathBuf) {
        let directory = root.join(name);
        std::fs::create_dir_all(&directory).expect("directory");
        let file = directory.join(if cfg!(windows) { "bcode.exe" } else { "bcode" });
        std::fs::write(&file, "").expect("file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("mode");
        }
        let canonical = file.canonicalize().expect("canonical");
        (directory, canonical)
    }

    #[test]
    fn the_bcode_beside_atlas_wins_over_path() {
        let root = tempfile::tempdir().expect("tempdir");
        let (build, sibling) = bcode_in(root.path(), "build");
        let (installed, on_path) = bcode_in(root.path(), "installed");
        let own = build.join("bcode-atlas");
        std::fs::write(&own, "").expect("atlas");
        let path = installed.into_os_string();

        assert_eq!(
            resolve_bcode(None, None, Some(&own), Some(&path)),
            Some(sibling.clone()),
            "the bcode built or installed with Atlas speaks its protocol"
        );
        let lone = root.path().join("lone");
        std::fs::create_dir_all(&lone).expect("lone");
        let own_alone = lone.join("bcode-atlas");
        std::fs::write(&own_alone, "").expect("atlas");
        assert_eq!(
            resolve_bcode(None, None, Some(&own_alone), Some(&path)),
            Some(on_path.clone()),
            "without a sibling, PATH is used"
        );
        assert_eq!(
            resolve_bcode(None, Some(on_path.as_os_str()), Some(&own), Some(&path)),
            Some(on_path),
            "BCODE_BIN overrides the sibling"
        );
        assert_eq!(
            resolve_bcode(
                None,
                Some(root.path().join("missing").as_os_str()),
                Some(&own),
                Some(&path)
            ),
            None,
            "a mistyped BCODE_BIN is never replaced by another Bcode"
        );
        assert_eq!(
            resolve_bcode(Some(Path::new("/opt/bcode")), None, Some(&own), Some(&path)),
            Some(PathBuf::from("/opt/bcode")),
            "--bcode overrides everything"
        );
        assert_eq!(
            resolve_bcode(None, None, Some(&own), None),
            Some(sibling),
            "the sibling needs no PATH"
        );
    }

    #[test]
    fn a_bcode_of_another_protocol_is_named_with_the_fix() {
        let error = daemon_error(&InstalledBcodeError::ProtocolMismatch {
            executable: PathBuf::from("/usr/bin/bcode"),
            daemon: 69,
            client: 72,
        });
        let message = error.to_string();
        assert!(
            message.contains("/usr/bin/bcode speaks IPC v69"),
            "{message}"
        );
        assert!(message.contains("needs v72"), "{message}");
        assert!(message.contains("--bcode"), "{message}");
    }

    #[test]
    fn arguments_match_bcodes_state_options() {
        let args = AtlasArgs::try_parse_from([
            "bcode-atlas",
            "--state-root",
            "/tmp/state",
            "--bcode",
            "/opt/bcode",
            "abc",
        ])
        .expect("parses");
        assert_eq!(args.state_root, Some(PathBuf::from("/tmp/state")));
        assert_eq!(args.session.as_deref(), Some("abc"));
        assert!(
            AtlasArgs::try_parse_from([
                "bcode-atlas",
                "--state-root",
                "/a",
                "--state-profile",
                "b"
            ])
            .is_err(),
            "a root and a profile conflict, as in bcode"
        );
        assert!(
            AtlasArgs::try_parse_from(["bcode-atlas"])
                .expect("parses")
                .session
                .is_none()
        );
    }
}
