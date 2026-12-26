#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bcode-git`: the bcode git client as a standalone binary.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;

/// Interactive terminal git client.
#[derive(Debug, Parser)]
#[command(name = "bcode-git", version, about)]
// Each flag is an independent command-line switch.
#[allow(clippy::struct_excessive_bools)]
struct Args {
    /// Run as if started in this directory. Relative --config and --import-lazygit paths still
    /// resolve against the current directory.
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
    /// Print the effective git UI settings as a bcode-git config file and exit. Keybindings and
    /// theme from the `[tui]` sections of bcode.toml are not included.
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

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    if let Some(socket) = args.git_daemon {
        let idle = args
            .git_daemon_idle_ms
            .map(std::time::Duration::from_millis);
        return match bcode_git_ui::serve_daemon(socket, idle) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("bcode-git: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.stop_daemon {
        let (lines, all) = bcode_git_ui::stop_daemons(None);
        if lines.is_empty() {
            println!("no bcode-git daemon is running");
        }
        for line in lines {
            println!("{line}");
        }
        return if all {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let path = args
        .path
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let path = std::path::absolute(&path).unwrap_or(path);
    let config_options = bcode_git_ui::config::ConfigOptions {
        file: args.config,
        toml: args.config_toml,
    };
    let command = if let Some(source) = args.import_lazygit {
        Some(bcode_git_ui::config::ConfigCommand::ImportLazygit {
            source,
            nested: args.nested,
        })
    } else if args.print_config {
        Some(bcode_git_ui::config::ConfigCommand::Print {
            nested: args.nested,
        })
    } else if args.print_config_paths {
        Some(bcode_git_ui::config::ConfigCommand::PrintPaths)
    } else {
        None
    };
    if let Some(command) = command {
        return match bcode_git_ui::config::run_command(&path, &config_options, command) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("bcode-git: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let config = bcode_git_ui::config::load_with(&path, &config_options);
    let pull_requests = Some(github(&config, &path));
    let options = bcode_git_ui::RunOptions {
        path,
        config,
        host: Arc::new(bcode_git_ui::host::StandaloneHost),
        commit_message: bcode_git_ui::commit_message_from_env(),
        state_dir: None,
        pull_requests,
        daemon: bcode_git_ui::daemon_launch(&[]),
    };
    match bcode_git_ui::run(options).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bcode-git: {error}");
            ExitCode::FAILURE
        }
    }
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
