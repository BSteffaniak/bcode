#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bcode-workflows`: bcode's workflows as a standalone binary.
//!
//! It takes the same subcommands as `bcode workflows` and runs them against the installed
//! bcode's daemon, which hosts the workflow engine: `--bcode`, else `BCODE_BIN`, else `bcode`
//! on `PATH`, verified for this process's state and configuration scope and started when no
//! daemon runs. Without a subcommand it opens the workflow UI full screen; an agent step's
//! session opens in that bcode's terminal UI and returns to the workflows when it exits.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use bcode_client::{BcodeClient, InstalledDaemonStart};
use bcode_workflow_ui_cli::{Outcome, WorkflowCliHost, WorkflowsArgs};
use bcode_workflow_ui_client::person::DaemonPersonRequests;
use bcode_workflow_ui_client::{
    DaemonService, LaunchSelection, ServiceHost, ServiceHostOptions, WorkflowClient,
};
use clap::Parser;

/// Durable workflows: discover, start, watch and edit them.
#[derive(Debug, Parser)]
#[command(name = "bcode-workflows", version, about)]
struct Args {
    /// Run as if started in this directory.
    #[arg(short = 'C', long = "path", value_name = "DIR", global = true)]
    path: Option<PathBuf>,
    /// Use this installed bcode executable and its daemon. Takes precedence over `BCODE_BIN`.
    #[arg(long, value_name = "PATH", global = true)]
    bcode: Option<PathBuf>,
    /// What to do.
    #[command(flatten)]
    workflows: WorkflowsArgs,
}

/// The keymap scope prefix of the workflow UI.
const SCOPE_PREFIX: &str = "workflows.";

/// `[tui.keybindings.scopes."workflows.*"]` from bcode's configuration.
fn keymap_overrides() -> BTreeMap<String, BTreeMap<String, String>> {
    bcode_config::load_config()
        .map(|config| {
            config
                .tui
                .keybindings
                .scopes
                .into_iter()
                .filter(|(scope, _)| scope.starts_with(SCOPE_PREFIX))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) => {
            let _ = error.print();
            return if error.use_stderr() {
                Outcome::Usage.into()
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    if let Some(path) = &args.path
        && let Err(error) = std::env::set_current_dir(path)
    {
        eprintln!("bcode-workflows: {}: {error}", path.display());
        return Outcome::Usage.into();
    }
    let installed = match &args.bcode {
        Some(executable) => {
            BcodeClient::for_bcode_executable(executable, InstalledDaemonStart::IfNeeded).await
        }
        None => BcodeClient::for_installed_bcode(InstalledDaemonStart::IfNeeded).await,
    };
    let installed = match installed {
        Ok(installed) => installed,
        Err(error) => {
            eprintln!("bcode-workflows: {error}");
            return Outcome::Infrastructure.into();
        }
    };
    let executable = installed.executable().to_path_buf();
    let client = installed.into_client();
    let host = ServiceHost::new(
        WorkflowClient::new(Arc::new(DaemonService::new(client.clone()))),
        ServiceHostOptions {
            launch_selection: LaunchSelection::Client,
            keymap_overrides: keymap_overrides(),
            person_requests: Some(Arc::new(DaemonPersonRequests::new(client))),
            ..ServiceHostOptions::current_directory()
        },
        tokio::runtime::Handle::current(),
    )
    .on_terminal(executable)
    .with_bcode_appearance();
    let host: Arc<dyn WorkflowCliHost> = Arc::new(host);
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    Box::pin(bcode_workflow_ui_cli::execute(
        args.workflows.command,
        host,
        &mut out,
        &mut err,
    ))
    .await
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_subcommands_parse_beside_the_binary_options() {
        let args = Args::try_parse_from([
            "bcode-workflows",
            "--bcode",
            "/opt/bcode",
            "run",
            "review",
            "--wait",
            "--json",
        ])
        .expect("parses");
        assert_eq!(args.bcode, Some(PathBuf::from("/opt/bcode")));
        assert!(matches!(
            args.workflows.command,
            Some(bcode_workflow_ui_cli::WorkflowsCommand::Run { wait: true, .. })
        ));
        let args = Args::try_parse_from(["bcode-workflows", "list", "-C", "/src/app"])
            .expect("global options follow subcommands");
        assert_eq!(args.path, Some(PathBuf::from("/src/app")));
        assert!(
            Args::try_parse_from(["bcode-workflows"])
                .expect("parses")
                .workflows
                .command
                .is_none(),
            "no subcommand opens the UI"
        );
    }
}
