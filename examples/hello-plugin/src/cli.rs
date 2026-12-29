//! `bcode hello`: the example's command line. `[[cli_commands]]` in the manifest names it.
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};

use bcode_plugin_sdk::{
    StaticCliFuture, StaticCliHostAction, StaticCliOutcome, StaticCliRegistration,
};
use clap::{CommandFactory as _, FromArgMatches as _, Parser, Subcommand};

/// Greet from the terminal
#[derive(Debug, Parser)]
#[command(name = "hello")]
struct Hello {
    #[command(subcommand)]
    command: HelloCommand,
}

#[derive(Debug, Subcommand)]
enum HelloCommand {
    /// Greet someone.
    Greet {
        /// Who it is, or `-` to read the name from standard input.
        name: String,
        /// Greet again and again, as fast as someone listens.
        #[arg(long)]
        forever: bool,
    },
    /// Show the state directory and the model profile that Bcode uses.
    Settings,
    /// Show the running daemon.
    Daemon,
    /// Open the form that asks for a name.
    Form,
    /// End with this status.
    End { status: u8 },
}

pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        command: Hello::command,
        requires_daemon: |_| false,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let hello = Hello::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        if matches!(hello.command, HelloCommand::Daemon) {
            let answer = crate::daemon::ask().await?;
            writeln!(std::io::stdout(), "{answer}").map_err(|error| error.to_string())?;
            return Ok(StaticCliOutcome::default());
        }
        run(hello.command).map_err(|error| error.to_string())
    })
}

fn run(command: HelloCommand) -> Result<StaticCliOutcome, Box<dyn std::error::Error>> {
    let mut output = std::io::stdout();
    match command {
        HelloCommand::Greet { mut name, forever } => {
            if name == "-" {
                name.clear();
                std::io::stdin().read_to_string(&mut name)?;
            }
            if name.trim().is_empty() {
                return Err("nobody to greet".into());
            }
            loop {
                writeln!(output, "Hello, {}!", name.trim())?;
                if !forever {
                    break;
                }
            }
        }
        HelloCommand::Settings => {
            let config = bcode_config::load_config()?;
            writeln!(output, "{}", bcode_config::default_state_dir().display())?;
            writeln!(
                output,
                "{}",
                config.model.profile.as_deref().unwrap_or("no profile")
            )?;
        }
        HelloCommand::Daemon => return Err("asked before".into()),
        HelloCommand::Form => {
            return Ok(StaticCliOutcome {
                host_action: Some(StaticCliHostAction::OpenTuiSurface {
                    surface_kind: "hello-name".to_owned(),
                    repo_path: Some(bcode_config::default_state_dir()),
                    options: BTreeMap::new(),
                }),
                exit_code: 0,
            });
        }
        HelloCommand::End { status } => {
            return Ok(StaticCliOutcome {
                exit_code: status,
                ..StaticCliOutcome::default()
            });
        }
    }
    Ok(StaticCliOutcome::default())
}
