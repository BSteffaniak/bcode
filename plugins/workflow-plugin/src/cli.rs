//! `bcode workflows`: the shared workflow command line over the daemon's workflow service.

use std::sync::Arc;

use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use bcode_workflow_ui_cli::{Outcome, WorkflowCliHost, WorkflowsArgs, WorkflowsCommand};
use bcode_workflow_ui_client::person::DaemonPersonRequests;
use bcode_workflow_ui_client::{LaunchSelection, ServiceHost, ServiceHostOptions, WorkflowClient};
use clap::{CommandFactory, FromArgMatches};

/// The command's name under `bcode`.
pub const COMMAND: &str = "workflows";

pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        command: || WorkflowsArgs::command().name(COMMAND),
        requires_daemon: |matches| {
            // `validate` and the UI still need the daemon: the catalog and every run live
            // there. Only argument errors are answered without it.
            WorkflowsArgs::from_arg_matches(matches).is_ok()
        },
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let args = WorkflowsArgs::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        // The full-screen UI owns the terminal, so only a plain `run` may ask on it.
        let launch_selection = if matches!(args.command, Some(WorkflowsCommand::Run { .. })) {
            LaunchSelection::ClientOnTerminal
        } else {
            LaunchSelection::Client
        };
        let mut host = ServiceHost::new(
            WorkflowClient::daemon(),
            ServiceHostOptions {
                launch_selection,
                keymap_overrides: crate::config::ui_keymap_overrides(),
                person_requests: Some(Arc::new(DaemonPersonRequests::default_endpoint())),
                ..ServiceHostOptions::current_directory()
            },
            tokio::runtime::Handle::current(),
        );
        if let Ok(bcode) = std::env::current_exe() {
            host = host.on_terminal(bcode);
        }
        let host = host.with_bcode_appearance();
        let host: Arc<dyn WorkflowCliHost> = Arc::new(host);
        let mut out = std::io::stdout();
        let mut err = std::io::stderr();
        let outcome = Box::pin(bcode_workflow_ui_cli::execute(
            args.command.or(Some(WorkflowsCommand::Ui { target: None })),
            host,
            &mut out,
            &mut err,
        ))
        .await;
        if outcome == Outcome::Completed {
            Ok(StaticCliOutcome::default())
        } else {
            // The command line reports its own errors; the exit code carries the outcome,
            // which scripts and CI rely on.
            use std::io::Write as _;
            let _ = out.flush();
            let _ = err.flush();
            std::process::exit(i32::from(outcome.code()));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_parses_as_workflows() {
        let registration = registration();
        for args in [
            vec!["workflows"],
            vec!["workflows", "list", "--json"],
            vec!["workflows", "signal", "deploy", "--json", "{}"],
            vec![
                "workflows",
                "signal",
                "run-1",
                "approve",
                "approval",
                "--json",
                "{}",
            ],
            vec!["workflows", "triggers"],
        ] {
            let matches = (registration.command)()
                .try_get_matches_from(&args)
                .unwrap_or_else(|error| panic!("{args:?}: {error}"));
            assert!((registration.requires_daemon)(&matches), "{args:?}");
        }
    }
}
