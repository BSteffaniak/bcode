//! `bcode git`: the interactive git client, contributed by the git plugin.

use std::path::PathBuf;
use std::sync::Arc;

use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser};

#[derive(Debug, Parser)]
#[command(name = "git", about = "Interactive git client (lazygit-style)")]
#[allow(clippy::struct_excessive_bools)] // Independent flags.
struct GitCli {
    /// Run as if started in this directory, except that relative --config and --import-lazygit
    /// paths still resolve against the current directory.
    #[arg(short = 'C', long = "path", value_name = "DIR")]
    path: Option<PathBuf>,
    /// Extra configuration file, layered above every other bcode-git file.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Inline configuration TOML, the topmost layer.
    #[arg(long, value_name = "TOML")]
    config_toml: Option<String>,
    /// Print which configuration files are read, in order, and exit.
    #[arg(long)]
    print_config_paths: bool,
    /// Print the effective configuration, without keybindings and theme from the tui sections of
    /// bcode.toml, as a bcode-git config file and exit.
    #[arg(long)]
    print_config: bool,
    /// Print settings converted from a lazygit config.yml (found automatically when no path
    /// is given) and exit.
    #[arg(long, value_name = "CONFIG_YML")]
    #[allow(clippy::option_option)]
    import_lazygit: Option<Option<PathBuf>>,
    /// With --print-config or --import-lazygit, emit the bcode.toml form instead.
    #[arg(long)]
    nested: bool,
    /// Stop the shared bcode-git daemons (of every build) and exit. Running clients keep
    /// working on their own.
    #[arg(long)]
    stop_daemon: bool,
    /// Serve live repository state for every client on this socket (started automatically
    /// by clients).
    #[arg(long = "git-daemon", hide = true, value_name = "SOCKET")]
    git_daemon: Option<PathBuf>,
    /// With --git-daemon, exit after this many milliseconds without clients.
    #[arg(long, hide = true, value_name = "MS")]
    git_daemon_idle_ms: Option<u64>,
}

pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| false,
        command: GitCli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = GitCli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        if let Some(socket) = cli.git_daemon {
            let idle = cli.git_daemon_idle_ms.map(std::time::Duration::from_millis);
            bcode_git_ui::serve_daemon(socket, idle).map_err(|error| error.to_string())?;
            return Ok(StaticCliOutcome::default());
        }
        if cli.stop_daemon {
            let (lines, all) = bcode_git_ui::stop_daemons(None);
            if lines.is_empty() {
                println!("no bcode-git daemon is running");
            }
            for line in &lines {
                println!("{line}");
            }
            return if all {
                Ok(StaticCliOutcome::default())
            } else {
                Err("not every bcode-git daemon could be stopped".into())
            };
        }
        let path = match cli.path {
            Some(path) => std::path::absolute(&path).unwrap_or(path),
            None => std::env::current_dir().map_err(|error| error.to_string())?,
        };
        let options = bcode_git_ui::config::ConfigOptions {
            file: cli.config,
            toml: cli.config_toml,
        };
        let command = if let Some(source) = cli.import_lazygit {
            Some(bcode_git_ui::config::ConfigCommand::ImportLazygit {
                source,
                nested: cli.nested,
            })
        } else if cli.print_config {
            Some(bcode_git_ui::config::ConfigCommand::Print { nested: cli.nested })
        } else if cli.print_config_paths {
            Some(bcode_git_ui::config::ConfigCommand::PrintPaths)
        } else {
            None
        };
        if let Some(command) = command {
            print!(
                "{}",
                bcode_git_ui::config::run_command(&path, &options, command)?
            );
            return Ok(StaticCliOutcome::default());
        }
        let config = bcode_git_ui::config::load_with(&path, &options);
        if !config.ui_enabled() {
            return Err(
                "bcode git is disabled by configuration ([plugins] disabled or \
                 [plugins.config.\"bcode.git\".ui] enabled = false)"
                    .to_owned(),
            );
        }
        let pull_requests = Some(github(&config, &path));
        bcode_git_ui::run(bcode_git_ui::RunOptions {
            path,
            config,
            host: Arc::new(bcode_git_ui::host::StandaloneHost),
            commit_message: bcode_git_ui::commit_message_from_env(),
            state_dir: None,
            pull_requests,
            daemon: bcode_git_ui::daemon_launch(&["git"]),
        })
        .await
        .map_err(|error| error.to_string())?;
        Ok(StaticCliOutcome::default())
    })
}

/// GitHub as the source of pull requests, configured by `[pull_requests]`.
fn github(
    config: &bcode_git_ui::config::LoadedConfig,
    path: &std::path::Path,
) -> Arc<dyn bcode_forge::models::PullRequestSource> {
    let settings = &config.ui.pull_requests;
    let github = bcode_forge::GitHub::new(path)
        .transport(settings.transport)
        .enterprise_hosts(settings.enterprise_hosts.clone())
        // Loading the configuration reported a refused setting.
        .token_variables(settings.token_variables().unwrap_or_default());
    Arc::new(github)
}
