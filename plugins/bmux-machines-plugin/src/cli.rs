//! `bcode bmux-machines`, which `bcode machine` runs to reach a computer.
use crate::{bmux::Place, reach};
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
    /// Without a command, it is a shell there, which reads the standard input. `bcode machine` uses
    /// this.
    Reach {
        /// Give it a terminal there, which has the size of this one and what is typed here.
        #[arg(long)]
        terminal: bool,
        /// The key that the computer must have. Any other one gets nothing.
        #[arg(long)]
        key: Option<String>,
        /// What bmux calls the computer.
        host: String,
        /// A shell command line.
        #[arg(allow_hyphen_values = true)]
        command: Option<String>,
    },
}

/// The arguments that reach a computer, to which a command may be added.
pub fn reach(place: &Place, terminal: bool) -> Vec<String> {
    let mut words = vec!["bmux-machines", "reach"];
    words.extend(terminal.then_some("--terminal"));
    words.extend(place.words());
    // After it, nothing in the command is taken for an option.
    words.push("--");
    words.into_iter().map(str::to_owned).collect()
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
        let Operation::Reach {
            terminal,
            key,
            host: name,
            command,
        } = cli.command;
        let exit_code = reach::Reach::new("bmux", Place { name, key }, terminal)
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
        let texts = ["-la", "--help", "--terminal", "", "a b; c"].map(Some);
        for text in texts.into_iter().chain([None]) {
            for (with, wanted_key) in [(false, None), (true, Some("key-desk"))] {
                let place = Place {
                    name: "desk".to_owned(),
                    key: wanted_key.map(str::to_owned),
                };
                let mut words = reach(&place, with);
                words.extend(text.map(str::to_owned));
                let Operation::Reach {
                    terminal,
                    key,
                    host,
                    command,
                } = Cli::try_parse_from(words).expect("arguments").command;
                assert_eq!((terminal, key.as_deref()), (with, wanted_key));
                assert_eq!((&*host, command.as_deref()), ("desk", text));
            }
        }
    }
}
