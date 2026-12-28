//! Local-only CLI adapters; none needs the daemon or a model.
use crate::{
    connect,
    device::{Device, Registration, Usage},
    git,
};
use bcode_command::cli::{CliCommandPolicy, CliInvocation, CliOutcome};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use bmux_plugin_sdk::{
    CommandExecutionKind, PluginCommand, PluginCommandArgument, PluginCommandArgumentKind,
};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::{fmt::Write as _, io::Read as _, path::PathBuf};

const QUESTION_LIMIT: u64 = 65_536;

#[derive(Parser)]
#[command(
    name = "auth-broker",
    about = "Use the owner's auth broker from this device"
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}
#[derive(Subcommand)]
enum Operation {
    /// Exchange OIDC once; write private lease and typed trusted configuration.
    Prepare {
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        broker_url: String,
        #[arg(long)]
        audience: String,
        #[arg(long)]
        timeout_secs: u64,
    },
    /// Give this device its own identity and print the public key for the owner to register.
    Init {
        /// New private file for the identity.
        #[arg(long)]
        device: PathBuf,
        #[arg(long)]
        broker_url: String,
        /// Name to register this device under.
        #[arg(long)]
        name: String,
    },
    /// Print a short-lived broker token, for tools that take a credential command.
    Token {
        /// Private identity file made by `init`.
        #[arg(long)]
        device: PathBuf,
    },
    /// Print a short-lived token of a service, such as GitHub, for tools that need a real one.
    ServiceToken {
        /// Private identity file made by `init`.
        #[arg(long)]
        device: PathBuf,
        /// The broker's name for the service.
        #[arg(long)]
        credential: String,
    },
    /// Ask the owner to let this device use another credential.
    Request {
        /// Private identity file made by `init`.
        #[arg(long)]
        device: PathBuf,
        /// The broker's name for it.
        credential: String,
    },
    /// Show what each machine used, by UTC day. Needs an owner's device.
    Usage {
        /// Private identity file of the owner's device.
        #[arg(long)]
        device: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Answer Git's credential questions about GitHub. `connect --github` sets Git up to run this.
    #[command(hide = true)]
    GitCredential {
        #[arg(long)]
        device: PathBuf,
        #[arg(long)]
        credential: String,
        operation: String,
    },
    /// Set up Claude Code, Codex and Git on this device to use the broker.
    Connect {
        /// Private identity file made by `init`.
        #[arg(long)]
        device: PathBuf,
        /// Credential Claude Code uses.
        #[arg(long, required_unless_present_any = ["codex", "github"])]
        claude: Option<String>,
        /// Credential Codex uses.
        #[arg(long)]
        codex: Option<String>,
        /// Credential Git uses for GitHub.
        #[arg(long)]
        github: Option<String>,
        /// Claude Code's settings directory [default: `$CLAUDE_CONFIG_DIR`, else ~/.claude].
        #[arg(long, env = "CLAUDE_CONFIG_DIR", hide_env = true)]
        claude_home: Option<PathBuf>,
        /// Codex's settings directory [default: `$CODEX_HOME`, else ~/.codex].
        #[arg(long, env = "CODEX_HOME", hide_env = true)]
        codex_home: Option<PathBuf>,
    },
    /// Manage the machines that may use the broker. Needs an owner's device.
    Machines {
        /// Private identity file of the owner's device.
        #[arg(long)]
        device: PathBuf,
        #[command(subcommand)]
        command: Machines,
    },
}
#[derive(Subcommand)]
enum Machines {
    /// Print the registered machines and what each may use.
    List,
    /// Let a registered machine use one more credential, such as one it asked for.
    Allow { name: String, credential: String },
    /// Let a machine use the named credentials, replacing any earlier registration.
    Add {
        name: String,
        /// Public key printed by `init` on that machine.
        #[arg(long)]
        public_key: String,
        /// Credential it may use. Repeat for several.
        #[arg(long = "allow", required = true)]
        credentials: Vec<String>,
        /// End its access after this many seconds.
        #[arg(long)]
        expires_in_secs: Option<u64>,
        /// Most input and output tokens per UTC day, not counting cached input.
        #[arg(long)]
        daily_tokens: Option<u64>,
    },
    /// End a machine's access at once.
    Remove { name: String },
}

/// The whole `auth-broker` command, whose grammar also serves [`invoke_structured`].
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
        let cli = Cli::from_arg_matches(&matches)
            .map_err(|_| "invalid_broker_setup_arguments".to_owned())?;
        let output = run(cli).await?;
        if !output.is_empty() {
            use std::io::Write as _;
            std::io::stdout()
                .write_all(output.as_bytes())
                .map_err(|_| "output_failed".to_owned())?;
        }
        Ok(StaticCliOutcome::default())
    })
}

/// Structured local handler used by the shared `cli-invoke/v1` adapter.
/// Parsing stays caller-local; output crosses the extension as a value.
///
/// # Errors
/// The future fails when `matches` do not parse as an `auth-broker` command. A failed operation
/// is instead an outcome with exit code 1.
pub fn invoke_structured(
    matches: clap::ArgMatches,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CliOutcome, String>> + Send + 'static>>
{
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches)
            .map_err(|_| "invalid_broker_setup_arguments".to_owned())?;
        Ok(match run(cli).await {
            Ok(output) => CliOutcome {
                stdout: output.into_bytes(),
                ..CliOutcome::default()
            },
            Err(error) => failure(&error),
        })
    })
}

/// Run one operation and return what it prints.
async fn run(cli: Cli) -> Result<String, String> {
    match cli.command {
        Operation::Prepare {
            directory,
            broker_url,
            audience,
            timeout_secs,
        } => prepare(directory, broker_url, audience, timeout_secs)
            .await
            .map(|()| String::new()),
        Operation::Init {
            device,
            broker_url,
            name,
        } => Device::create(&device, &broker_url, &name)
            .and_then(|device| device.public_key())
            .map(line)
            .map_err(str::to_owned),
        Operation::Token { device } => {
            let device = Device::open(&device)?.waiting();
            Ok(line(device.token().await?))
        }
        Operation::ServiceToken { device, credential } => {
            let device = Device::open(&device)?.waiting();
            Ok(line(device.service_token(&credential).await?))
        }
        Operation::Request { device, credential } => {
            Device::open(&device)?.request(&credential).await?;
            Ok(String::new())
        }
        Operation::Usage { device, json } => {
            let usage = Device::open(&device)?.usage().await?;
            if json {
                return serde_json::to_string_pretty(&usage)
                    .map(line)
                    .map_err(|error| error.to_string());
            }
            Ok(usage_table(&usage))
        }
        Operation::GitCredential {
            device,
            credential,
            operation,
        } => {
            let question = std::io::read_to_string(std::io::stdin().take(QUESTION_LIMIT))
                .map_err(|_| "git_question_unreadable")?;
            let device = Device::open(&device)?.waiting();
            Ok(git::answer(&device, &credential, &operation, &question).await?)
        }
        Operation::Connect {
            device,
            claude,
            codex,
            github,
            claude_home,
            codex_home,
        } => {
            // The tools run the token command from other directories.
            let file = std::fs::canonicalize(&device).map_err(|_| "device_file_unavailable")?;
            let device = Device::open(&file)?;
            let program = connect::program()?;
            let home = |chosen: Option<PathBuf>, name: &str| {
                chosen
                    .or_else(|| std::env::home_dir().map(|home| home.join(name)))
                    .ok_or("home_directory_unknown")
            };
            let mut settings = Vec::new();
            if let Some(credential) = claude {
                let home = home(claude_home, ".claude")?;
                settings.push(connect::claude(
                    &home,
                    &device,
                    &file,
                    &program,
                    &credential,
                )?);
            }
            if let Some(credential) = codex {
                let home = home(codex_home, ".codex")?;
                settings.push(connect::codex(
                    &home,
                    &device,
                    &file,
                    &program,
                    &credential,
                )?);
            }
            connect::apply(&settings)?;
            if let Some(credential) = github {
                git::connect(&file, &program, &credential, None)?;
            }
            Ok(String::new())
        }
        Operation::Machines { device, command } => {
            let owner = Device::open(&device)?;
            Ok(machines(&owner, command).await?)
        }
    }
}

fn line(mut value: String) -> String {
    value.push('\n');
    value
}

/// Tab-separated, one line for each day, machine, credential and model.
fn usage_table(usage: &Usage) -> String {
    let mut table =
        "day\tmachine\tcredential\tmodel\trequests\tinput\tcached input\toutput\n".to_owned();
    for (day, machines) in usage {
        for (machine, credentials) in machines {
            for (credential, models) in credentials {
                for (model, used) in models {
                    let _ = writeln!(
                        table,
                        "{day}\t{machine}\t{credential}\t{model}\t{}\t{}\t{}\t{}",
                        used.requests, used.input, used.cached_input, used.output
                    );
                }
            }
        }
    }
    table
}

async fn machines(owner: &Device, command: Machines) -> Result<String, crate::Failure> {
    match command {
        Machines::List => owner.machines().await.map(line),
        Machines::Add {
            name,
            public_key,
            credentials,
            expires_in_secs,
            daily_tokens,
        } => {
            let registration = Registration {
                public_key,
                credentials: credentials.into_iter().collect(),
                expires_at: expires_in_secs.map(|seconds| crate::now().saturating_add(seconds)),
                daily_tokens,
            };
            owner.register(&name, &registration).await?;
            Ok(String::new())
        }
        Machines::Allow { name, credential } => {
            owner.allow(&name, &credential).await?;
            Ok(String::new())
        }
        Machines::Remove { name } => owner.remove(&name).await.map(|()| String::new()),
    }
}

async fn prepare(
    directory: PathBuf,
    broker_url: String,
    audience: String,
    timeout_secs: u64,
) -> Result<(), String> {
    let directory = directory
        .into_os_string()
        .into_string()
        .map_err(|_| "invalid_private_directory".to_owned())?;
    crate::setup::prepare(&crate::setup::PrepareRequest { directory, broker_url, audience, timeout_secs })
        .await.map_err(|code| {
            if code == "execution_budget_exceeds_lease" {
                "execution_budget_exceeds_lease: execution budget must fit actual remaining lease minus ten seconds; no model turn started".to_owned()
            } else { code.to_owned() }
        })?;
    Ok(())
}

/// Portable declaration of `auth-broker prepare`; it describes no other operation.
#[must_use]
pub fn command() -> PluginCommand {
    let mut command = PluginCommand::new(
        "auth-broker.prepare",
        "Prepare a private GitHub OIDC broker lease",
    );
    command.path = vec!["auth-broker".into(), "prepare".into()];
    command.execution = CommandExecutionKind::CallerProcess;
    command.expose_in_cli = true;
    command.arguments = [
        ("directory", PluginCommandArgumentKind::Path),
        ("broker-url", PluginCommandArgumentKind::String),
        ("audience", PluginCommandArgumentKind::String),
        ("timeout-secs", PluginCommandArgumentKind::Integer),
    ]
    .into_iter()
    .map(|(name, kind)| PluginCommandArgument {
        name: name.into(),
        kind,
        choice_values: Vec::new(),
        choice_aliases: std::collections::BTreeMap::new(),
        default_value: None,
        conflicts_with: Vec::new(),
        position: None,
        long: Some(name.into()),
        short: None,
        required: true,
        multiple: false,
        trailing_var_arg: false,
        allow_hyphen_values: false,
        summary: None,
        value_name: None,
    })
    .collect();
    command
}

/// Bootstrap never requests daemon startup, stdin or host actions.
#[must_use]
pub fn policy() -> CliCommandPolicy {
    CliCommandPolicy {
        command_name: "auth-broker.prepare".into(),
        requires_daemon: false,
        accepts_stdin: false,
        allows_host_action: false,
    }
}

/// Invoke the portable CLI contract without transporting clap values. Only `auth-broker prepare`
/// without stdin is accepted.
pub async fn invoke_portable(invocation: CliInvocation) -> CliOutcome {
    if invocation.command_name != "auth-broker.prepare"
        || invocation.command_path != ["auth-broker", "prepare"]
        || invocation.stdin.is_some()
    {
        return failure("invalid_broker_setup_invocation");
    }
    // The caller supplies only the selected leaf's original tokens. Revalidate
    // untrusted input locally, never deserialize clap or executable callbacks.
    let args = ["auth-broker".to_owned(), "prepare".to_owned()]
        .into_iter()
        .chain(invocation.arguments);
    let Ok(cli) = Cli::try_parse_from(args) else {
        return failure("invalid_broker_setup_arguments");
    };
    match run(cli).await {
        Ok(_) => CliOutcome::default(),
        Err(error) => failure(&error),
    }
}

fn failure(code: &str) -> CliOutcome {
    CliOutcome {
        exit_code: 1,
        stderr: format!("{code}\n").into_bytes(),
        ..CliOutcome::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_policy_is_local_and_has_no_input_or_host_action() {
        let declaration = command();
        assert_eq!(declaration.path, ["auth-broker", "prepare"]);
        assert_eq!(declaration.execution, CommandExecutionKind::CallerProcess);
        assert!(
            declaration
                .arguments
                .iter()
                .all(|argument| argument.required)
        );
        assert!(!policy().requires_daemon);
        assert!(!policy().accepts_stdin);
        assert!(!policy().allows_host_action);
    }

    #[test]
    fn structured_bootstrap_returns_failure_without_printing_or_network() {
        let matches = Cli::command()
            .try_get_matches_from([
                "auth-broker",
                "prepare",
                "--directory",
                "relative-invalid-directory",
                "--broker-url",
                "https://broker.example",
                "--audience",
                "bcode",
                "--timeout-secs",
                "600",
            ])
            .expect("valid CLI grammar");
        let runtime = bcode_model_provider_runtime::ProviderRuntime::new().expect("runtime");
        let outcome = runtime
            .block_on(invoke_structured(matches))
            .expect("runtime")
            .expect("structured outcome");
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.stderr, b"invalid_private_directory\n");
        assert_eq!(outcome.stdout, b"");
        assert!(outcome.host_action.is_none());
        runtime
            .shutdown(std::time::Duration::from_secs(5))
            .expect("shutdown");
    }

    #[test]
    fn portable_bootstrap_rejects_input_before_effects() {
        let runtime = bcode_model_provider_runtime::ProviderRuntime::new().expect("runtime");
        let outcome = runtime
            .block_on(invoke_portable(CliInvocation {
                command_name: "auth-broker.prepare".into(),
                command_path: vec!["auth-broker".into(), "prepare".into()],
                arguments: Vec::new(),
                stdin: Some(vec![1]),
            }))
            .expect("local invocation");
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.stdout, b"");
        assert!(outcome.host_action.is_none());
        runtime
            .shutdown(std::time::Duration::from_secs(5))
            .expect("shutdown");
    }
}
