//! Local-only CLI adapters; none needs the daemon or a model.
use crate::{
    connect,
    device::{Device, Registration, Usage},
    git,
};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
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

/// The whole `auth-broker` command.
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
