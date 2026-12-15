#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bcode-feedback`: the `bcode feedback` commands as a standalone executable, for
//! applications that collect feedback by running a process instead of linking Bcode.

use std::process::ExitCode;

use bcode_feedback_cli::FeedbackCli;
use clap::{CommandFactory as _, FromArgMatches as _};

#[tokio::main]
async fn main() -> ExitCode {
    let matches = FeedbackCli::command()
        .name("bcode-feedback")
        .version(env!("CARGO_PKG_VERSION"))
        .get_matches();
    let cli = match FeedbackCli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    };
    // Only commands that may start model work need the caller's provider authentication.
    let start = bcode_client::InstalledDaemonStart::IfNeeded;
    let installed = if cli.command.submits_model_work() {
        bcode_client::BcodeClient::for_installed_bcode(start).await
    } else {
        bcode_client::BcodeClient::for_installed_bcode_without_runtime_context(start).await
    };
    let installed = match installed {
        Ok(installed) => installed,
        Err(error) => {
            eprintln!("bcode-feedback: {error}");
            return ExitCode::FAILURE;
        }
    };
    match bcode_feedback_cli::run(cli, installed.client()).await {
        Ok(outcome) => {
            // This executable has no terminal interface; the session keeps running.
            if let Some(session) = outcome.open_session {
                println!("  Open it:  bcode tui {session}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("bcode-feedback: {error}");
            ExitCode::FAILURE
        }
    }
}
