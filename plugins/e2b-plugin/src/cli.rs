//! `bcode e2b`: what signs in for `bcode machine login`, and what reaches a machine. Both are run by
//! `bcode machine`, and need no background process.
use crate::{
    config, key, offers,
    place::Place,
    reach::{self, Run},
    renew,
    service::Failure,
    terminal::{self, Raw},
};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::{io::IsTerminal as _, path::PathBuf, time::Duration};
use tokio::sync::{oneshot, watch};

/// What `ssh` returns when it failed itself, rather than the command.
const OWN_FAILURE: u8 = 255;
/// How long a short command waits for a look at the machine's end.
const LAST_LOOK: Duration = Duration::from_secs(10);

#[derive(Debug, Parser)]
#[command(
    name = "e2b",
    about = "Sign in to services with E2B's sandbox API for `bcode machine`, and reach their machines"
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Save the key of a service.
    Login {
        /// The service, such as `minitap` or `e2b`.
        service: String,
        /// Read the key from standard input.
        #[arg(long)]
        key_stdin: bool,
    },
    /// Run a command on a machine, or a shell without one. `bcode machine run` and `shell` use this.
    Reach {
        /// Give it a terminal.
        #[arg(short, long)]
        terminal: bool,
        /// The service that has the machine.
        service: String,
        /// The machine's identifier there.
        machine: String,
        /// A shell command line.
        #[arg(allow_hyphen_values = true)]
        command: Option<String>,
    },
}

/// The arguments that sign in.
pub fn login(service: &str, key_stdin: bool) -> Vec<String> {
    let mut words = vec!["e2b".to_owned(), "login".to_owned()];
    if key_stdin {
        words.push("--key-stdin".to_owned());
    }
    words.push(service.to_owned());
    words
}

/// The arguments that reach a machine, to which a command may be added.
pub fn reach(service: &str, machine: &str, terminal: bool) -> Vec<String> {
    let terminal = terminal.then_some("--terminal");
    let words = ["e2b", "reach"].into_iter().chain(terminal);
    // After this, nothing in the command is taken for an option.
    let words = words.chain([service, machine, "--"]);
    words.map(str::to_owned).collect()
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
        let exit_code = match cli.command {
            Operation::Login { service, key_stdin } => {
                let place = place(&service)?;
                let told = sign_in(&place, || given(&place, key_stdin)).await?;
                eprintln!("{told}");
                0
            }
            Operation::Reach {
                terminal,
                service,
                machine,
                command,
            } => {
                let place = place(&service);
                let reached = match place {
                    Ok(place) => go(&place, &machine, terminal, command.as_deref()).await,
                    Err(error) => Err(error),
                };
                reached.unwrap_or_else(|error| {
                    // The command never says this, so both failures are told apart.
                    eprintln!("bcode: {error}");
                    OWN_FAILURE
                })
            }
        };
        Ok(StaticCliOutcome {
            exit_code,
            ..StaticCliOutcome::default()
        })
    })
}

fn place(id: &str) -> Result<Place, String> {
    let entries = config::load()?;
    let known: Vec<_> = entries.iter().map(|entry| entry.id.clone()).collect();
    let entry = entries.into_iter().find(|entry| entry.id == id);
    entry
        .map(Place::new)
        .ok_or_else(|| format!("no service is called {id}; there are {}", known.join(", ")))
}

fn given(place: &Place, from_input: bool) -> Result<String, String> {
    if from_input {
        return std::io::read_to_string(std::io::stdin()).map_err(|error| error.to_string());
    }
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "use `bcode machine login {}` in a terminal, or give the key as its standard input",
            place.entry.id
        ));
    }
    if let Some(page) = &place.entry.key_page {
        eprintln!(
            "Create a key for {} at {page} and paste it here.",
            place.entry.name
        );
    }
    rpassword::prompt_password("Key (input hidden): ").map_err(|error| error.to_string())
}

/// Save a key that works, and return what to know before the first machine is made.
pub async fn sign_in(
    place: &Place,
    key: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    let given = key()?;
    let given = given.trim();
    if !key::is_key(given) {
        return Err("that is no key".to_owned());
    }
    // It is tried from where nobody else looks, so that one of no use replaces nothing.
    let trial = tempfile::tempdir().map_err(|error| error.to_string())?;
    let mut entry = place.entry.clone();
    let variable = entry.key_env.take();
    let tried = Place {
        entry,
        keys: PathBuf::from(trial.path()),
        ..place.clone()
    };
    key::save(&tried.keys, &tried.entry, given)?;
    tried.list().await.map_err(|failure: Failure| {
        format!(
            "nothing was saved, as the key does not work: {}",
            failure.message
        )
    })?;
    let cost = offers::cost(&place.entry, &tried.sizes().await);
    key::save(&place.keys, &place.entry, given)?;
    let name = &place.entry.name;
    let mut lines = vec![
        format!("Signed in to {name}. Bcode buys nothing there."),
        cost,
        format!("When a machine is made, {}.", offers::network(&place.entry)),
    ];
    if let Some(concern) = &place.entry.against_credentials {
        let link = concern.link.iter().map(|link| format!(" {link}"));
        lines.push(format!(
            "Your credentials are not copied to its machines, unless your settings for it name them: {}{}",
            concern.why,
            link.collect::<String>()
        ));
    }
    if place.entry.keys_apart {
        lines.push(format!(
            "A key only sees the machines that were made with it. Those of an earlier key go on and cost \
             money, but are not shown here: look for them at {}.",
            place.page()
        ));
    }
    if let (Some(_), Some(variable)) = (key::in_environment(&place.entry), variable) {
        lines.push(format!(
            "{variable} is set here, and is used instead of this key."
        ));
    }
    Ok(lines.join("\n"))
}

/// Run a command on a machine, with this program's input, output and terminal.
async fn go(
    place: &Place,
    machine: &str,
    terminal: bool,
    command: Option<&str>,
) -> Result<u8, String> {
    let connected = place.connect(machine).await;
    let (envd, ends, renewal) = connected.map_err(|failure| failure.message)?;
    // Without renewal there is only something to say, for which somebody has to read it.
    let speaks = std::io::stderr().is_terminal();
    let renewal = renewal.filter(|_| speaks || place.entry.renew_hours > 0.0);
    let is_due = renewal.is_some() && ends.is_some_and(renew::is_near);
    let (looked, first_look) = oneshot::channel();
    let (says, said) = watch::channel(None);
    if let Some(renewal) = renewal {
        tokio::spawn(renewal.keep(looked, says));
    }
    // As with `ssh`, a shell has a terminal where there is one here.
    let terminal = terminal || (command.is_none() && std::io::stdin().is_terminal());
    let kind = std::env::var("TERM").ok().filter(|_| terminal);
    let raw = if terminal { Raw::new() } else { None };
    let run = Run {
        command,
        window: terminal.then(terminal::window),
        environment: kind
            .map(|kind| ("TERM".to_owned(), kind))
            .into_iter()
            .collect(),
        input: terminal::input(),
        here: terminal::happenings(),
    };
    let done = reach::run(&envd, run, &mut std::io::stdout(), &mut std::io::stderr()).await;
    drop(raw);
    if is_due {
        // It began beside the command, and may need a moment longer.
        let _ = tokio::time::timeout(LAST_LOOK, first_look).await;
    }
    // Not meanwhile, as a program may have the whole terminal.
    let what = said.borrow().clone();
    if let Some(what) = what.filter(|_| speaks) {
        eprintln!("bcode: {what}");
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(words: Vec<String>) -> Operation {
        Cli::try_parse_from(words).expect("arguments").command
    }

    #[test]
    fn the_program_understands_its_own_arguments() {
        for stdin in [false, true] {
            let Operation::Login { service, key_stdin } = parsed(login("minitap", stdin)) else {
                panic!("another command");
            };
            assert_eq!((&*service, key_stdin), ("minitap", stdin));
        }
        for wanted in [false, true] {
            for line in [None, Some("-n; echo '--terminal'"), Some("--"), Some("")] {
                let mut words = reach("e2b", "m1", wanted);
                words.extend(line.map(str::to_owned));
                let Operation::Reach {
                    terminal,
                    service,
                    machine,
                    command,
                } = parsed(words)
                else {
                    panic!("another command");
                };
                assert_eq!((terminal, &*service, &*machine), (wanted, "e2b", "m1"));
                assert_eq!(command.as_deref(), line);
            }
        }
    }
}
