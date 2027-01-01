//! The library's side of the command line contracts: parse the words of a launch with the
//! author's own commands, and run one.
//!
//! A command's code expects what it has in the program: a Tokio runtime around it, and the state
//! of the program's process. Neither is there in a library. This module is the one place that
//! supplies them, and only while a command runs: [`invoke`] installs the carried process state,
//! runs the command on a runtime of the library ([`LibraryRuntime`]), and shuts the runtime down
//! before it answers.
//! Nothing starts when the library is loaded or parses.

use std::ffi::OsString;
use std::io::Write as _;
use std::panic::AssertUnwindSafe;

use bmux_plugin_sdk::PluginCommandError;
use clap::builder::{PossibleValuesParser, TypedValueParser as _};
use clap::{Arg, ArgAction, ArgMatches, Command};

use super::classify_contract::{Classification, CommandLine, GlobalOption};
use super::invoke_contract::{Invocation, Outcome};
use crate::definition::PluginResult;
use crate::library_runtime::LibraryRuntime;
use crate::{StaticCliExecution, StaticCliFuture, StaticCliRegistration};

/// Stack of each thread of a command's runtime: what the program's own runtime gives a command.
const THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn option(option: &GlobalOption) -> Arg {
    let mut argument = Arg::new(option.id.clone())
        .long(option.long.clone())
        .global(true)
        .hide(option.hidden)
        .display_order(usize::try_from(option.display_order).unwrap_or(usize::MAX))
        .conflicts_with_all(option.conflicts.clone())
        .action(if option.takes_value {
            ArgAction::Set
        } else {
            ArgAction::SetTrue
        });
    if option.takes_value {
        // The program reads the value: it parses the words again.
        argument = if option.values.is_empty() {
            argument.value_parser(clap::value_parser!(OsString))
        } else {
            argument
                .value_parser(PossibleValuesParser::new(option.values.clone()).map(OsString::from))
        };
        if !option.value_names.is_empty() {
            argument = argument.value_names(option.value_names.clone());
        }
    }
    if let Some(short) = option.short {
        argument = argument.short(short);
    }
    for alias in &option.aliases {
        argument = if option.visible_aliases.contains(alias) {
            argument.visible_alias(alias.clone())
        } else {
            argument.alias(alias.clone())
        };
    }
    if let Some(help) = &option.help {
        argument = argument.help(help.clone());
    }
    if let Some(help) = &option.long_help {
        argument = argument.long_help(help.clone());
    }
    if let Some(heading) = &option.help_heading {
        argument = argument.help_heading(heading.clone());
    }
    argument
}

/// Global options that carry a launch's execution mode.
const EXECUTION_MODE_OPTION_IDS: &[&str] =
    &["dangerously_bypass_all_permissions", "disable_all_tools"];

/// Hide execution-mode options from the help of a command that does not admit turns.
///
/// The options stay parseable so a launch can still be diagnosed, but commands that reject them
/// do not advertise them in help. Hidden definitions with the same ids keep clap from propagating
/// the visible root definitions into the command and its subcommands.
fn hide_execution_mode_help(mut command: Command, options: &[GlobalOption]) -> Command {
    for global in options
        .iter()
        .filter(|option| EXECUTION_MODE_OPTION_IDS.contains(&option.id.as_str()))
    {
        if command
            .get_arguments()
            .any(|argument| argument.get_id().as_str() == global.id)
        {
            continue;
        }
        command = command.arg(option(global).hide(true));
    }
    command
}

/// Parse `line` as the program's own parser does for a command that is built in.
pub(super) fn parse(
    line: CommandLine,
    registrations: &[StaticCliRegistration],
) -> Result<ArgMatches, clap::Error> {
    let mut root = Command::new("bcode").args(line.global_options.iter().map(option));
    for registration in registrations {
        let mut command = (registration.command)();
        if registration.invoke_with_execution.is_none() {
            command = hide_execution_mode_help(command, &line.global_options);
        }
        root = root.subcommand(command);
    }
    let words = std::iter::once(line.program).chain(line.arguments);
    root.try_get_matches_from(words.map(OsString::from))
}

/// The command that `matches` chose, with its own matches.
fn chosen<'a>(
    matches: &ArgMatches,
    registrations: &'a [StaticCliRegistration],
) -> Option<(&'a StaticCliRegistration, ArgMatches)> {
    let (name, matches) = matches.subcommand()?;
    let registration = registrations
        .iter()
        .find(|registration| (registration.command)().get_name() == name)?;
    Some((registration, matches.clone()))
}

fn no_command() -> PluginCommandError {
    PluginCommandError::unavailable("the plugin does not have this command")
}

fn flush() {
    // A closed pipe is the reader's choice; the command itself reports what it could not write.
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

/// The options of the root that `matches` has, as words for the program's own parser.
fn given_options(matches: &ArgMatches, options: &[GlobalOption]) -> Vec<OsString> {
    let mut words = Vec::new();
    for option in options {
        if matches.value_source(&option.id) != Some(clap::parser::ValueSource::CommandLine) {
            continue;
        }
        let mut word = OsString::from(format!("--{}", option.long));
        if option.takes_value {
            let Some(value) = matches.get_one::<OsString>(&option.id) else {
                continue;
            };
            word.push("=");
            word.push(value);
        }
        words.push(word);
    }
    words
}

/// Parse `line`. Help and argument errors are written here, as the program's own parser does.
pub fn classify(
    line: CommandLine,
    registrations: &[StaticCliRegistration],
) -> PluginResult<Classification> {
    let options = line.global_options.clone();
    let matches = match parse(line, registrations) {
        Ok(matches) => matches,
        Err(answer) => {
            // As `clap::Error::exit` does: writing is best effort, the status is the answer.
            let _ = answer.print();
            flush();
            return Ok(Classification::Answered {
                exit_code: u8::try_from(answer.exit_code()).unwrap_or(1),
            });
        }
    };
    let (registration, command) = chosen(&matches, registrations).ok_or_else(no_command)?;
    Ok(Classification::Runs {
        requires_daemon: (registration.requires_daemon)(&command),
        admits_execution: registration.invoke_with_execution.is_some(),
        global_options: given_options(&matches, &options)
            .iter()
            .map(|word| word.as_os_str().into())
            .collect(),
    })
}

/// Run the command that `invocation` names, once.
pub async fn invoke(
    invocation: Invocation,
    registrations: &[StaticCliRegistration],
) -> PluginResult<Outcome> {
    let matches = parse(invocation.line, registrations).map_err(|_| {
        PluginCommandError::invalid_arguments("the command line was not classified")
    })?;
    let (registration, matches) = chosen(&matches, registrations).ok_or_else(no_command)?;
    let registration = *registration;
    let execution = invocation.execution.map(StaticCliExecution::from);
    let state = bcode_process_state::ProcessState::try_from(invocation.state)
        .map_err(|_| PluginCommandError::invalid_arguments("invalid process state"))?;
    let start = move || match (execution, registration.invoke_with_execution) {
        (Some(execution), Some(invoke)) => invoke(matches, execution),
        _ => (registration.invoke)(matches),
    };
    // The host must not wait on one of its own workers, and a command may block, as on the next
    // key of the terminal.
    bmux_plugin_runtime::rt::spawn_blocking_for_operation("command line", move || {
        let _state = bcode_process_state::install(state);
        run(start)
    })
    .await
    .map_err(|_| PluginCommandError::failed("the command did not end normally"))?
}

/// Run a command to its end on a runtime that lives only for it.
///
/// The runtime ends like the program's own does: a command that worked is waited for with the
/// blocking work it left behind, and any other end leaves such work alone.
fn run(start: impl FnOnce() -> StaticCliFuture) -> PluginResult<Outcome> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.thread_stack_size(THREAD_STACK_BYTES);
    let runtime = LibraryRuntime::start(builder)
        .map_err(|_| PluginCommandError::failed("the command's runtime could not start"))?;
    let ended = std::panic::catch_unwind(AssertUnwindSafe(|| {
        runtime.block_on(async move { start().await })
    }));
    flush();
    let outcome = match ended {
        Ok(Ok(outcome)) => Outcome::Completed {
            exit_code: outcome.exit_code,
            host_action: outcome.host_action.map(Into::into),
        },
        Ok(Err(message)) => Outcome::Failed { message },
        // The panic hook wrote why.
        Err(_) => Outcome::Panicked,
    };
    if matches!(
        outcome,
        Outcome::Completed {
            exit_code: 0,
            host_action: None
        }
    ) {
        drop(runtime);
        flush();
    } else {
        runtime.shutdown_background();
    }
    Ok(outcome)
}
