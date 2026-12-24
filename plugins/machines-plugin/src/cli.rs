//! The `bcode machine` commands.
use crate::{
    claude::{self, ClaudeSignIn, SignIn},
    config::MachinesConfig,
    layers,
    providers::{self, Provider},
    setup,
};
use bcode_client::BcodeClient;
use bcode_machine_models::{Machine, MachineCreateRequest, MachineState};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use bcode_session_models::{SessionId, SessionSummary};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use std::{
    fmt::Write as _,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DEFAULT_HOURS: f64 = 2.0;
const POLL: Duration = Duration::from_secs(3);
/// Copying a large disk takes minutes.
const START_LIMIT: Duration = Duration::from_mins(20);
/// Listing starts a machine's daemon when it is not running yet.
const SESSIONS_LIMIT: Duration = Duration::from_mins(1);

#[derive(Debug, Parser)]
#[command(name = "machine", about = "Run Bcode on remote machines")]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Create a machine, wait for it and set it up.
    Create(Create),
    /// Use a computer you already have, reached over SSH, as a machine.
    ///
    /// Installs Bcode there when it is missing and leaves everything else as it is.
    Add(Add),
    /// Show the machines of every provider.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Open Bcode on a machine, in this terminal.
    Open {
        name: String,
        /// Directory on the machine.
        directory: Option<String>,
        /// Continue this session, as shown by `sessions`.
        #[arg(long, conflicts_with = "directory")]
        session: Option<SessionId>,
    },
    /// Show the sessions on running machines, newest first.
    Sessions {
        /// Only this machine.
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Open a shell on a machine.
    Shell { name: String },
    /// Run a command on a machine. One argument is a shell command line.
    Run {
        name: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Start a stopped machine and wait for it.
    Start {
        name: String,
        /// Hours until it stops by itself.
        #[arg(long)]
        hours: Option<f64>,
    },
    /// Set how long a machine stays on from now.
    Extend {
        name: String,
        #[arg(long)]
        hours: f64,
    },
    /// Stop a machine. Its disk is kept.
    Stop { name: String },
    /// Set a machine up again, giving it a new identity at the broker.
    Setup {
        name: String,
        /// What Claude Code signs in with there.
        #[arg(long, value_name = "SIGN_IN")]
        claude: Option<ClaudeSignIn>,
    },
    /// Add layers from the configuration to a machine. Those it already has are skipped.
    Apply(Apply),
    /// Save a token for your Claude subscription, which new machines then sign in with.
    ///
    /// Runs `claude setup-token`, or reads a token from standard input when it is piped in.
    ClaudeToken {
        /// Delete the saved token. Machines that have it keep it.
        #[arg(long)]
        forget: bool,
    },
    /// End a machine's access and delete it with its disk.
    ///
    /// A computer added with `add` is only taken off the list.
    Delete { name: String },
}

#[derive(Debug, Args)]
struct Apply {
    name: String,
    /// Add the layers of this profile.
    #[arg(long, value_name = "NAME", required_unless_present = "with")]
    profile: Option<String>,
    /// Add this layer and what it needs. May be repeated.
    #[arg(long, value_name = "LAYER")]
    with: Vec<String>,
}

#[derive(Debug, Args)]
struct Create {
    name: String,
    /// Kind of machine, from the configuration.
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,
    /// Add this layer and what it needs. May be repeated.
    #[arg(long, value_name = "LAYER", conflicts_with = "no_setup")]
    with: Vec<String>,
    /// Machine whose disk to copy.
    #[arg(long, value_name = "NAME")]
    copy_of: Option<String>,
    /// Start from the provider's plain system, whatever the configuration says.
    #[arg(long, conflicts_with = "copy_of")]
    plain: bool,
    /// Provider to create it with.
    #[arg(long)]
    provider: Option<String>,
    /// The provider's name for a size.
    #[arg(long)]
    size: Option<String>,
    /// Hours until it stops by itself [default: 2].
    #[arg(long)]
    hours: Option<f64>,
    /// What Claude Code signs in with there [default: a saved token, else the broker].
    #[arg(long, value_name = "SIGN_IN", conflicts_with = "no_setup")]
    claude: Option<ClaudeSignIn>,
    /// Leave the machine as the provider made it.
    #[arg(long)]
    no_setup: bool,
}

#[derive(Debug, Args)]
struct Add {
    /// Where it is, such as `user@host` or a name from `~/.ssh/config`.
    address: String,
    /// What to call it [default: its host name].
    #[arg(long)]
    name: Option<String>,
    /// Provider that reaches it.
    #[arg(long)]
    provider: Option<String>,
    /// Sign Claude Code in there, in place of the sign-in it has.
    #[arg(long, value_name = "SIGN_IN")]
    claude: Option<ClaudeSignIn>,
}

/// The command contribution for statically linked hosts.
#[must_use]
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |matches| matches.subcommand_name() != Some("claude-token"),
        command: Cli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        run(cli.command).await?;
        Ok(StaticCliOutcome::default())
    })
}

async fn run(command: Operation) -> Result<(), String> {
    match command {
        Operation::ClaudeToken { forget: true } => return claude::forget_token(),
        Operation::ClaudeToken { forget: false } => return claude::save_token().await,
        _ => {}
    }
    let config = MachinesConfig::load()?;
    // Nothing here submits model work, so the caller's account selection is irrelevant.
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let providers = providers::all(&client).await?;
    match command {
        Operation::Create(arguments) => create(&providers, config, arguments).await,
        Operation::Apply(arguments) => apply(&providers, config, arguments).await,
        Operation::Add(arguments) => add(&providers, &config, arguments).await,
        Operation::List { json } => list(&providers, json).await,
        Operation::Sessions { name, json } => sessions(&providers, name.as_deref(), json).await,
        Operation::Open {
            name,
            directory,
            session,
        } => {
            // Bcode resumes a session only from the session's own directory.
            let directory = match session {
                Some(session) => Some(session_directory(&providers, &name, session).await?),
                None => directory,
            };
            let command = setup::login(&open_command(directory.as_deref(), session));
            attach(&providers, &name, true, Some(&command)).await
        }
        Operation::Shell { name } => attach(&providers, &name, true, None).await,
        Operation::Run { name, command } => {
            let command = setup::login_shell(&command_line(&command));
            attach(&providers, &name, false, Some(&command)).await
        }
        Operation::Start { name, hours } => {
            let (provider, machine) = find(&providers, &name).await?;
            let lifetime = lifetime(hours.or(config.hours))?;
            let machine = provider.start(&machine.id, lifetime).await?;
            wait(provider, machine).await.map(drop)
        }
        Operation::Extend { name, hours } => {
            let (provider, machine) = find(&providers, &name).await?;
            provider
                .extend(&machine.id, lifetime(Some(hours))?)
                .await
                .map(drop)
        }
        Operation::Stop { name } => {
            let (provider, machine) = find(&providers, &name).await?;
            provider.stop(&machine.id).await.map(drop)
        }
        Operation::Setup { name, claude } => {
            let (provider, machine) = find(&providers, &name).await?;
            let sign_in = claude_sign_in(claude, &config, provider.info.existing)?;
            setup::prepare(provider, &machine, &config, sign_in.as_ref()).await
        }
        // Handled above: it needs neither providers nor a daemon.
        Operation::ClaudeToken { .. } => Ok(()),
        Operation::Delete { name } => {
            let (provider, machine) = find(&providers, &name).await?;
            // Access ends first, so that a failed deletion cannot leave a machine signed in.
            setup::disconnect(&machine, &config).await?;
            provider.delete(&machine.id).await
        }
    }
}

/// Read the token only for machines that may use it. A computer the user already had keeps its own
/// sign-in unless they choose one for it.
fn claude_sign_in(
    choice: Option<ClaudeSignIn>,
    config: &MachinesConfig,
    existing: bool,
) -> Result<Option<SignIn>, String> {
    if existing && choice.is_none() {
        return Ok(None);
    }
    let choice = choice.or(config.claude);
    let token = match choice {
        None | Some(ClaudeSignIn::Subscription) => claude::saved_token()?,
        Some(ClaudeSignIn::Broker | ClaudeSignIn::None) => None,
    };
    let broker = config
        .broker
        .as_ref()
        .is_some_and(|broker| broker.claude.is_some());
    claude::choose(choice, token, broker)
}

async fn apply(
    providers: &[Provider<'_>],
    config: MachinesConfig,
    arguments: Apply,
) -> Result<(), String> {
    let Apply {
        name,
        profile,
        with,
    } = arguments;
    let (config, mut wanted) = match profile {
        Some(profile) => config.with_profile(Some(&profile))?,
        None => (config, Vec::new()),
    };
    wanted.extend(with);
    let layers = layers::resolve(&config, &wanted)?;
    let (provider, machine) = find(providers, &name).await?;
    if machine.state != MachineState::Running {
        return Err(format!("{name} is {}", status(&machine)));
    }
    layers::apply(provider, &machine, &layers).await
}

/// The command that adds the layers.
fn apply_command(name: &str, layers: &[String]) -> String {
    let mut command = format!("bcode machine apply {name}");
    for layer in layers {
        let _ = write!(command, " --with {layer}");
    }
    command
}

async fn create(
    providers: &[Provider<'_>],
    config: MachinesConfig,
    arguments: Create,
) -> Result<(), String> {
    let Create {
        name,
        profile,
        with,
        copy_of,
        plain,
        provider,
        size,
        hours,
        claude,
        no_setup,
    } = arguments;
    check_name(&name)?;
    let (config, mut wanted) = config.with_profile(profile.as_deref())?;
    let config = &config;
    wanted.extend(with);
    // A missing credential or layer shows before there is a machine.
    let (sign_in, layers) = if no_setup {
        (None, Vec::new())
    } else {
        (
            claude_sign_in(claude, config, false)?,
            layers::resolve(config, &wanted)?,
        )
    };
    let lifetime_seconds = lifetime(hours.or(config.hours))?;
    let named = provider.as_deref().or(config.provider.as_deref());
    let source = match (copy_of, &config.copy_of) {
        (Some(source), _) => Some(source),
        (None, Some(source)) if !plain => usual_source(providers, source, named).await?,
        _ => None,
    };
    // Sizes are named by their provider, so the usual one is not for another.
    let usual_size = config
        .size
        .clone()
        .filter(|_| provider.is_none() || provider == config.provider);
    // A copy has to be made where the original is.
    let (provider, copy_of) = match source {
        Some(source) => {
            let (owner, machine) = find(providers, &source).await?;
            if named.is_some_and(|named| named != owner.info.provider_id) {
                return Err(format!(
                    "{source} is on {}, and copies stay with their provider",
                    owner.info.display_name
                ));
            }
            // Until it has stopped, a copy would have its disk as it was some time before.
            let machine = stopped(owner, machine).await?;
            (owner, Some(machine.id))
        }
        None => (providers::choose(providers, named, false)?, None),
    };
    unused(provider, &name).await?;
    let request = MachineCreateRequest {
        name: name.clone(),
        copy_of,
        address: None,
        size: size.or(usual_size),
        lifetime_seconds,
    };
    let machine = provider.create(request).await?;
    let machine = wait(provider, machine).await?;
    if !no_setup {
        setup::prepare(provider, &machine, config, sign_in.as_ref())
            .await
            .map_err(|error| {
                format!(
                    "{name} was created but not set up: {error}\n\
                     Try again with `bcode machine setup {name}`{}.",
                    if layers.is_empty() {
                        String::new()
                    } else {
                        format!(", then `{}`", apply_command(&name, &wanted))
                    }
                )
            })?;
        // After signing in, so that they can reach what the user can.
        layers::apply(provider, &machine, &layers)
            .await
            .map_err(|error| {
                format!(
                    "{name} was created, but {error}\n\
                     Continue with `{}`.",
                    apply_command(&name, &wanted)
                )
            })?;
    }
    println!("{name}");
    Ok(())
}

async fn add(
    providers: &[Provider<'_>],
    config: &MachinesConfig,
    arguments: Add,
) -> Result<(), String> {
    let Add {
        address,
        name,
        provider,
        claude,
    } = arguments;
    let name = name.unwrap_or_else(|| host_name(&address).to_owned());
    check_name(&name).map_err(|error| format!("{error}; choose one with --name"))?;
    let sign_in = claude_sign_in(claude, config, true)?;
    let provider = providers::choose(providers, provider.as_deref(), true)?;
    unused(provider, &name).await?;
    let machine = provider
        .create(MachineCreateRequest {
            name: name.clone(),
            copy_of: None,
            address: Some(address),
            size: None,
            lifetime_seconds: 0,
        })
        .await?;
    setup::prepare(provider, &machine, config, sign_in.as_ref())
        .await
        .map_err(|error| {
            format!(
                "{name} was added but not set up: {error}\n\
                 Try again with `bcode machine setup {name}`."
            )
        })?;
    println!("{name}");
    Ok(())
}

/// The host in an address such as `user@host` or `ssh://user@host:22`.
fn host_name(address: &str) -> &str {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    host.split([':', '/']).next().unwrap_or(host)
}

async fn unused(provider: &Provider<'_>, name: &str) -> Result<(), String> {
    let machines = provider.machines().await?;
    if machines.iter().any(|old| old.name == name) {
        return Err(format!("there is already a machine called {name}"));
    }
    Ok(())
}

/// The machine new ones usually copy, unless it is gone: providers delete those that stay off for
/// long. It also does not serve machines of another provider. While a provider cannot be asked,
/// the name is kept and looking it up explains why.
async fn usual_source(
    providers: &[Provider<'_>],
    source: &str,
    named: Option<&str>,
) -> Result<Option<String>, String> {
    let known = all_machines(providers).await?;
    let owner = known
        .iter()
        .find(|(_, machine)| machine.name == source)
        .map(|(owner, _)| &*owner.info.provider_id);
    if owner.is_some() && named.is_some() && owner != named {
        return Ok(None);
    }
    let gone = owner.is_none()
        && providers
            .iter()
            .all(|provider| provider.info.problem.is_none() || provider.info.not_set_up);
    if gone {
        eprintln!("{source}, which new machines copy, no longer exists; starting without it");
    }
    Ok((!gone).then(|| source.to_owned()))
}

/// Wait for a machine that is stopping. Any other is returned as it is.
async fn stopped(provider: &Provider<'_>, mut machine: Machine) -> Result<Machine, String> {
    let started = Instant::now();
    if machine.state == MachineState::Stopping {
        eprintln!("{}: {}", machine.name, status(&machine));
    }
    while machine.state == MachineState::Stopping {
        if started.elapsed() > START_LIMIT {
            return Err(format!("{} is still {}", machine.name, status(&machine)));
        }
        tokio::time::sleep(POLL).await;
        machine = provider.get(&machine.id).await?;
    }
    Ok(machine)
}

/// Wait until the machine is ready to use.
async fn wait(provider: &Provider<'_>, mut machine: Machine) -> Result<Machine, String> {
    let started = Instant::now();
    let mut shown = None;
    loop {
        match machine.state {
            MachineState::Running => return Ok(machine),
            MachineState::Starting => {}
            // A start that was only just accepted may still show the state it began in.
            MachineState::Stopped | MachineState::Stopping
                if started.elapsed() < Duration::from_secs(60) => {}
            _ => return Err(format!("{} is {}", machine.name, status(&machine))),
        }
        if started.elapsed() > START_LIMIT {
            return Err(format!("{} is still {}", machine.name, status(&machine)));
        }
        let status = status(&machine);
        if shown.as_ref() != Some(&status) {
            eprintln!("{}: {status}", machine.name);
            shown = Some(status);
        }
        tokio::time::sleep(POLL).await;
        machine = provider.get(&machine.id).await?;
    }
}

/// The machines of every ready provider. The others' problems are shown, unless they were never
/// set up and there are machines without them.
async fn all_machines<'a, 'b>(
    providers: &'b [Provider<'a>],
) -> Result<Vec<(&'b Provider<'a>, Machine)>, String> {
    let mut machines = Vec::new();
    for provider in providers {
        if provider.info.problem.is_none() {
            for machine in provider.machines().await? {
                machines.push((provider, machine));
            }
        }
    }
    for Provider { info, .. } in providers {
        if let Some(problem) = &info.problem
            && (!info.not_set_up || machines.is_empty())
        {
            eprintln!("{}: {problem}", info.display_name);
        }
    }
    Ok(machines)
}

async fn list(providers: &[Provider<'_>], json: bool) -> Result<(), String> {
    let machines = all_machines(providers).await?;
    if json {
        let machines: Vec<_> = machines
            .iter()
            .map(|(provider, machine)| {
                serde_json::json!({"provider": provider.info.provider_id, "machine": machine})
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&machines).map_err(|error| error.to_string())?
        );
    } else {
        for (provider, machine) in machines {
            println!(
                "{}\t{}\t{}",
                machine.name,
                provider.info.provider_id,
                status(&machine)
            );
        }
    }
    Ok(())
}

/// The named machine. Every ready provider is asked, so that a name is never taken for another's.
async fn find<'a, 'b>(
    providers: &'b [Provider<'a>],
    name: &str,
) -> Result<(&'b Provider<'a>, Machine), String> {
    let mut found = Vec::new();
    for provider in providers {
        if provider.info.problem.is_none() {
            let machines = provider.machines().await?;
            found.extend(
                machines
                    .into_iter()
                    .filter(|machine| machine.name == name)
                    .map(|machine| (provider, machine)),
            );
        }
    }
    if found.len() > 1 {
        return Err(format!("several machines are called {name}"));
    }
    found.pop().ok_or_else(|| {
        let problems: String = providers
            .iter()
            .filter(|provider| !provider.info.not_set_up)
            .filter_map(|provider| {
                let problem = provider.info.problem.as_ref()?;
                Some(format!("\n{}: {problem}", provider.info.display_name))
            })
            .collect();
        format!("no machine is called {name}{problems}")
    })
}

/// Connect this process's input and output to a command on the machine.
async fn attach(
    providers: &[Provider<'_>],
    name: &str,
    terminal: bool,
    command: Option<&str>,
) -> Result<(), String> {
    let (provider, machine) = find(providers, name).await?;
    if machine.state != MachineState::Running {
        return Err(format!("{name} is {}", status(&machine)));
    }
    let reach = provider.reach(&machine.id, terminal).await?;
    let status = tokio::process::Command::new(&reach.program)
        .args(&reach.args)
        .args(command)
        .status()
        .await
        .map_err(|error| format!("could not run {}: {error}", reach.program))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("the command failed on {name}"))
    }
}

fn open_command(directory: Option<&str>, session: Option<SessionId>) -> String {
    let directory = directory.map_or_else(String::new, |directory| {
        format!("cd {} && ", setup::quote(directory))
    });
    let session = session.map_or_else(String::new, |session| format!(" tui {session}"));
    format!("{directory}exec bcode{session}")
}

const LIST_SESSIONS: &str = "bcode session list --all-directories --json";

/// Where a session on the machine works.
async fn session_directory(
    providers: &[Provider<'_>],
    name: &str,
    session: SessionId,
) -> Result<String, String> {
    let (provider, machine) = find(providers, name).await?;
    if machine.state != MachineState::Running {
        return Err(format!("{name} is {}", status(&machine)));
    }
    let command = setup::login(LIST_SESSIONS);
    let answer = setup::remote(provider, &machine, &command, &[]);
    let output = tokio::time::timeout(SESSIONS_LIMIT, answer)
        .await
        .unwrap_or_else(|_| Err(format!("{name} did not answer")))?;
    summaries(&output)
        .find(|found| found.id == session)
        .map(|found| found.working_directory.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{name} has no session {session}; see `bcode machine sessions`"))
}

/// Ask every running machine at once. One that does not answer hides none of the others.
async fn sessions(
    providers: &[Provider<'_>],
    name: Option<&str>,
    json: bool,
) -> Result<(), String> {
    let machines = match name {
        Some(name) => vec![find(providers, name).await?],
        None => all_machines(providers).await?,
    };
    if let (Some(name), [(_, machine)]) = (name, &machines[..])
        && machine.state != MachineState::Running
    {
        return Err(format!("{name} is {}", status(machine)));
    }
    let command = setup::login(LIST_SESSIONS);
    let asked = machines
        .iter()
        .filter(|(_, machine)| machine.state == MachineState::Running)
        .map(async |(provider, machine)| {
            let answer = setup::remote(provider, machine, &command, &[]);
            let answer = tokio::time::timeout(SESSIONS_LIMIT, answer)
                .await
                .unwrap_or_else(|_| Err("did not answer".to_owned()));
            (&*machine.name, answer)
        });
    let mut found = Vec::new();
    for (machine, answer) in futures_util::future::join_all(asked).await {
        match answer {
            Ok(output) => found.extend(summaries(&output).map(|session| (machine, session))),
            Err(error) if name.is_some() => return Err(error),
            Err(error) => eprintln!("{machine}: {error}"),
        }
    }
    found.sort_by_key(|(_, session)| std::cmp::Reverse(session.updated_at_ms));
    if json {
        let found: Vec<_> = found
            .iter()
            .map(|(machine, session)| serde_json::json!({"machine": machine, "session": session}))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&found).map_err(|error| error.to_string())?
        );
    } else {
        for (machine, session) in found {
            println!(
                "{machine}\t{}\t{}\t{}",
                session.id,
                printable(&session.working_directory.to_string_lossy()),
                printable(session.display_title())
            );
        }
    }
    Ok(())
}

/// The sessions among a machine's output lines, without those its own pickers hide.
fn summaries(output: &str) -> impl Iterator<Item = SessionSummary> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<SessionSummary>(line).ok())
        .filter(SessionSummary::is_picker_visible)
}

/// Text from a machine must not control this terminal.
fn printable(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// One argument is a command line already; several are words, which keep their boundaries.
fn command_line(command: &[String]) -> String {
    match command {
        [line] => line.clone(),
        words => words
            .iter()
            .map(|word| setup::quote(word))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

pub(crate) fn check_name(name: &str) -> Result<(), String> {
    let valid = (1..=64).contains(&name.len())
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
    if valid {
        Ok(())
    } else {
        Err("a machine name has up to 64 letters, digits, dots, dashes and underscores".to_owned())
    }
}

fn lifetime(hours: Option<f64>) -> Result<u64, String> {
    let seconds = hours.unwrap_or(DEFAULT_HOURS) * 3600.0;
    if (60.0..=31_536_000.0).contains(&seconds) {
        Ok(Duration::from_secs_f64(seconds).as_secs())
    } else {
        Err("hours must be between a minute and a year".to_owned())
    }
}

fn status(machine: &Machine) -> String {
    let mut status = match machine.state {
        MachineState::Starting => "starting",
        MachineState::Running => "running",
        MachineState::Stopping => "stopping",
        MachineState::Stopped => "stopped",
        MachineState::Failed => "failed",
    }
    .to_owned();
    if let Some(detail) = &machine.detail {
        let _ = write!(status, " ({detail})");
    }
    if let (MachineState::Running, Some(stops_at)) = (machine.state, machine.stops_at) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let minutes = stops_at.saturating_sub(now) / 60;
        let _ = write!(status, ", stops in {}h{:02}m", minutes / 60, minutes % 60);
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Operation, clap::Error> {
        let arguments = std::iter::once("machine").chain(arguments.iter().copied());
        Cli::try_parse_from(arguments).map(|cli| cli.command)
    }

    #[test]
    fn remote_commands_keep_their_options_and_word_boundaries() {
        let Ok(Operation::Run { name, command }) =
            parse(&["run", "box", "cargo", "test", "--", "a b"])
        else {
            panic!("run");
        };
        assert_eq!(name, "box");
        assert_eq!(command_line(&command), "'cargo' 'test' '--' 'a b'");
        assert_eq!(command_line(&["ls | wc".into()]), "ls | wc");
        assert!(parse(&["run", "box"]).is_err());
        assert!(parse(&["create", "box", "--plain", "--copy-of", "base"]).is_err());
        assert!(matches!(
            parse(&["create", "box", "--claude", "subscription"]),
            Ok(Operation::Create(Create {
                claude: Some(ClaudeSignIn::Subscription),
                ..
            }))
        ));
        assert!(parse(&["create", "box", "--claude", "broker", "--no-setup"]).is_err());
        assert!(parse(&["create", "box", "--with", "web", "--no-setup"]).is_err());
    }

    #[test]
    fn layers_are_added_by_name_or_profile() {
        assert!(parse(&["apply", "box"]).is_err());
        assert!(parse(&["apply", "box", "--profile", "web"]).is_ok());
        let command = apply_command("box", &["web".into(), "api".into()]);
        let words: Vec<_> = command.split(' ').skip(2).collect();
        let Ok(Operation::Apply(apply)) = parse(&words) else {
            panic!("{command}");
        };
        assert_eq!(apply.name, "box");
        assert_eq!(apply.with, ["web", "api"]);
    }

    #[test]
    fn an_added_computer_is_named_after_its_host_and_keeps_its_sign_in() {
        for (address, name) in [
            ("box", "box"),
            ("me@studio.local", "studio.local"),
            ("ssh://me@10.0.0.2:2222", "10.0.0.2"),
        ] {
            assert_eq!(host_name(address), name);
        }
        let config = MachinesConfig {
            claude: Some(ClaudeSignIn::None),
            ..MachinesConfig::default()
        };
        assert_eq!(claude_sign_in(None, &config, true), Ok(None));
        assert_eq!(claude_sign_in(None, &config, false), Ok(Some(SignIn::None)));
        let chosen = claude_sign_in(Some(ClaudeSignIn::None), &config, true);
        assert_eq!(chosen, Ok(Some(SignIn::None)));
    }

    #[test]
    fn a_session_is_opened_by_its_identifier() {
        let id = SessionId::new();
        let parsed = parse(&["open", "box", "--session", &id.to_string()]);
        assert!(matches!(parsed, Ok(Operation::Open { session: Some(found), .. }) if found == id));
        assert_eq!(
            open_command(Some("/work/a b"), Some(id)),
            format!("cd '/work/a b' && exec bcode tui {id}")
        );
        assert!(parse(&["open", "box", "--session", "x; reboot"]).is_err());
    }

    #[test]
    fn sessions_are_found_between_other_output() {
        let id = SessionId::new();
        let session = serde_json::json!({
            "id": id, "name": "a\u{1b}[2Jb", "client_count": 0,
            "created_at_ms": 1, "updated_at_ms": 2, "added_later": true
        });
        let output = format!("Welcome!\n{session}\n{{}}\n");
        let found: Vec<_> = summaries(&output).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, id);
        assert_eq!(printable(found[0].display_title()), "a [2Jb");
    }

    #[test]
    fn names_are_plain_words() {
        for name in ["box", "bcode-2", "a.b_c"] {
            assert_eq!(check_name(name), Ok(()));
        }
        for name in ["", "-box", "a b", "a/b", "ü", &"a".repeat(65)] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn lifetimes_are_bounded() {
        assert_eq!(lifetime(None), Ok(7200));
        assert_eq!(lifetime(Some(0.5)), Ok(1800));
        for hours in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e9] {
            assert!(lifetime(Some(hours)).is_err());
        }
    }
}
