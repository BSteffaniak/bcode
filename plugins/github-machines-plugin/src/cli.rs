//! `bcode github-machines`: choosing the repository that lends its runners.
use crate::github::{Github, WORKFLOW};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "github-machines",
    about = "Set up GitHub Actions runners for `bcode machine`"
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Use a repository's runners as machines.
    ///
    /// Commits the machine workflow to its default branch, unless it has one.
    Init {
        /// The repository, as OWNER/REPOSITORY.
        repository: String,
    },
    /// Print the workflow that `init` adds.
    Workflow,
}

/// The command contribution for statically linked hosts.
#[must_use]
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| false,
        command: Cli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        match cli.command {
            Operation::Workflow => print!("{WORKFLOW}"),
            Operation::Init { repository } => {
                let added = Github::default()
                    .init(&repository)
                    .map_err(|failure| failure.message)?;
                if added {
                    println!("Added .github/workflows/machine.yml to {repository}.");
                } else {
                    println!("{repository} already has a machine workflow, which stays as it is.");
                }
                println!("Create a machine with `bcode machine create NAME --provider github`.");
            }
        }
        Ok(StaticCliOutcome::default())
    })
}
