//! Launching Atlas: its command-line arguments and the session it opens.
//!
//! Atlas runs inside the `bcode` executable as `bcode atlas`. The host resolves state and
//! configuration selection and hands Atlas a client of its own daemon, which that client starts
//! when none runs, exactly as for every other Bcode command.

use std::path::PathBuf;

use bcode_client::BcodeClient;
use bcode_session_models::SessionId;

/// Atlas: Bcode on a zoomable plane.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct AtlasArgs {
    /// Session to open; without one, a new session starts in the current directory.
    #[arg(value_name = "SESSION")]
    pub session: Option<String>,
    /// Run as if started in this directory.
    #[arg(short = 'C', long = "path", value_name = "DIR")]
    pub path: Option<PathBuf>,
}

/// Why Atlas could not start.
#[derive(Debug)]
pub enum LaunchError {
    /// Arguments or configured keybindings are invalid.
    Usage(String),
    /// The daemon could not be reached or started.
    Daemon(String),
    /// A new session could not be created.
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

/// Start the daemon of `client` when none runs.
///
/// Does nothing, successfully, for a client that requires an already-running daemon or is bound
/// to an explicit daemon target or state location.
///
/// # Errors
/// * The daemon cannot be started or reached.
pub async fn connect(client: &BcodeClient) -> Result<(), LaunchError> {
    client
        .ensure_daemon_available()
        .await
        .map_err(|error| LaunchError::Daemon(error.to_string()))
}

/// The session to open: `requested` (parsed, not looked up), else a new one in the current
/// directory.
///
/// # Errors
/// * `requested` is not a session id, or creating a session fails.
/// * No session is requested and the current directory cannot be read.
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
    use clap::Parser as _;

    use super::*;

    #[derive(Debug, clap::Parser)]
    struct Command {
        #[command(flatten)]
        atlas: AtlasArgs,
    }

    #[test]
    fn arguments_name_a_session_and_a_directory() {
        let args = Command::try_parse_from(["atlas", "-C", "/tmp/work", "abc"])
            .expect("parses")
            .atlas;
        assert_eq!(args.session.as_deref(), Some("abc"));
        assert_eq!(args.path, Some(PathBuf::from("/tmp/work")));
        assert!(
            Command::try_parse_from(["atlas"])
                .expect("parses")
                .atlas
                .session
                .is_none(),
            "without a session, a new one starts"
        );
    }
}
