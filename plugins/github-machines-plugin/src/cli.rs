//! `bcode github-machines`: choosing the repository that lends its runners.
use crate::github::{Github, Saved, WORKFLOW};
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
    /// Commits the machine workflow to its default branch, unless it has one. Repositories chosen
    /// before stay in use; this one becomes the usual one, for machines that name none and are not
    /// created from a checkout of another one in use.
    Init {
        /// The repository, as OWNER/REPOSITORY.
        repository: String,
        /// Account to use for it, of those that `gh` is signed in to [default: the one given for it
        /// before, else the active one].
        #[arg(long)]
        account: Option<String>,
    },
    /// Show the repositories in use, the usual one first.
    List,
    /// Stop using a repository.
    ///
    /// Its workflow stays and its machines run on, but `bcode machine` no longer lists them and may
    /// not find them. Delete those you are done with first.
    Forget {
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

/// Tell which saved entries were not understood.
fn report(saved: &Saved) {
    for problem in saved.problems() {
        eprintln!("{problem}");
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        match cli.command {
            Operation::Workflow => print!("{WORKFLOW}"),
            Operation::List => {
                let saved = Github::default().saved();
                let saved = saved.map_err(|failure| failure.message)?;
                report(&saved);
                for repository in saved.usable().map_err(|failure| failure.message)? {
                    println!("{repository}");
                }
            }
            Operation::Forget { repository } => {
                let github = Github::default();
                let usual = github
                    .forget(&repository)
                    .map_err(|failure| failure.message)?;
                report(&github.saved().map_err(|failure| failure.message)?);
                if let Some(usual) = usual {
                    println!("New machines use {usual}, unless they name another.");
                }
            }
            Operation::Init {
                repository,
                account,
            } => {
                let github = Github::default();
                let added = github
                    .init(&repository, account.as_deref())
                    .map_err(|failure| failure.message)?;
                report(&github.saved().map_err(|failure| failure.message)?);
                if added {
                    println!("Added .github/workflows/machine.yml to {repository}.");
                } else {
                    println!("{repository} already has a machine workflow, which stays as it is.");
                }
                println!(
                    "Create a machine with `bcode machine create NAME --provider github --project {repository}`.\n\
                     Without --project, new machines use this repository too."
                );
            }
        }
        Ok(StaticCliOutcome::default())
    })
}
