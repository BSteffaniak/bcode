//! Only command-line clients opt into progress. Terminal shells own their wait screens.

use super::{BcodeClient, CliError};
use bcode_client::ManagedSessionClient;
use std::io::Write as _;

fn report_startup() {
    let _ = writeln!(std::io::stderr(), "bcode: daemon is still starting…");
}

fn progress_enabled(mut args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    // Match the executable's error routing even for plugin commands.
    !args.any(|arg| arg == "--json-errors")
}

fn command_client(client: BcodeClient) -> BcodeClient {
    if progress_enabled(std::env::args_os()) {
        client.with_startup_notice(report_startup)
    } else {
        client
    }
}

/// A command client with the caller's configuration and provider context.
pub fn client() -> BcodeClient {
    command_client(BcodeClient::default_endpoint())
}

/// A command client that can read sessions without resolving provider credentials.
pub fn read_client() -> BcodeClient {
    command_client(BcodeClient::default_endpoint_without_runtime_context())
}

/// A command client that defers model credentials for managed sessions.
pub fn managed_client() -> ManagedSessionClient {
    let client = ManagedSessionClient::default_endpoint();
    if progress_enabled(std::env::args_os()) {
        client.with_startup_notice(report_startup)
    } else {
        client
    }
}

/// Wait for the command's daemon, reserving stderr for structured errors when requested.
pub async fn ensure_server_running() -> Result<(), CliError> {
    client().ensure_daemon_available().await?;
    Ok(())
}

/// Let the terminal shell present its own wait screen.
pub async fn ensure_server_running_in_shell() -> Result<(), CliError> {
    BcodeClient::default_endpoint()
        .ensure_daemon_available()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_stderr_for_json_errors_in_any_argument_position() {
        for args in [
            vec!["bcode", "--json-errors", "session", "list"],
            vec!["bcode", "session", "list", "--json-errors"],
        ] {
            assert!(!progress_enabled(args.into_iter().map(Into::into)));
        }
        assert!(progress_enabled(
            ["bcode", "session", "list", "--json"]
                .into_iter()
                .map(Into::into)
        ));
    }
}
