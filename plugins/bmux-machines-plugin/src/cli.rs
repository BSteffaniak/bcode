//! `bcode bmux-machines`, which `bcode machine` runs to reach a computer.
use crate::reach;
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "bmux-machines",
    about = "Run commands on the computers that bmux is connected to, for `bcode machine`"
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Run a command on a computer, and find out how it ended when the connection is lost.
    ///
    /// Without a command, a shell there reads the standard input. `bcode machine run` uses this.
    Reach {
        /// What bmux calls the computer.
        host: String,
        /// A shell command line.
        #[arg(allow_hyphen_values = true)]
        command: Option<String>,
    },
}

/// The arguments that reach a computer, to which a command may be added.
pub fn reach(host: &str) -> Vec<String> {
    // After the last one, nothing in the command is taken for an option.
    let words = ["bmux-machines", "reach", host, "--"];
    words.map(str::to_owned).into()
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
        let Operation::Reach { host, command } = cli.command;
        let exit_code = reach::Reach::new("bmux", &host)
            .run(command.as_deref())
            .await;
        Ok(StaticCliOutcome {
            exit_code,
            ..StaticCliOutcome::default()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_taken_as_it_is() {
        for text in ["-la", "--help", "", "a b; c"] {
            let mut words = reach("desk");
            words.push(text.to_owned());
            let Operation::Reach { host, command } =
                Cli::try_parse_from(words).expect("arguments").command;
            assert_eq!((&*host, command.as_deref()), ("desk", Some(text)));
        }
        let Operation::Reach { command, .. } = Cli::try_parse_from(reach("desk"))
            .expect("arguments")
            .command;
        assert_eq!(command, None);
    }
}
